//! Publicador → SFU falso → espectador em UDP local, de 3,2 a 8 Mbps e 60 fps com 2% de
//! perda no caminho. Não substitui o teste contra o Cloudflare Realtime.

#[path = "support/screen_sfu.rs"]
mod screen_sfu;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use disgracord_net::screen::{
    BitrateConfig, FrameSender, H264Profile, PublisherEvent, ScreenPublisher, ScreenViewer,
    VideoFrame, ViewerEvent,
};
use disgracord_net::sfu_client::{Secret, SfuClient};
use screen_sfu::ScreenSfu;
use tokio::time::timeout;

const FRAME: Duration = Duration::from_nanos(16_666_667);
const LIMIT: Duration = Duration::from_secs(10);

/// Unidade de acesso determinística; o índice vai logo após o tipo do NAL. Os
/// bytes nunca são zero, para não imitar um start code.
fn synthetic_frame(index: u32, keyframe: bool, size: usize) -> Vec<u8> {
    let mut data = Vec::new();
    if keyframe {
        data.extend([0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9]);
        data.extend([0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb]);
    }
    data.extend([0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }]);
    data.extend((0..4).map(|i| (index >> (7 * i)) as u8 & 0x7f | 0x80));
    let mut state = index.wrapping_mul(2_654_435_761) | 1;
    data.resize_with(size, || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8 | 1
    });
    data
}

fn frame_index(data: &[u8]) -> u32 {
    let start = data
        .windows(5)
        .position(|w| w[..4] == [0, 0, 0, 1] && matches!(w[4], 0x65 | 0x41))
        .unwrap();
    (0..4)
        .map(|i| u32::from(data[start + 5 + i] & 0x7f) << (7 * i))
        .sum()
}

/// Encoder em uma thread própria, como no aplicativo.
fn encode(sender: &FrameSender, keyframe: &AtomicBool, bitrate: &AtomicU32, stop: &AtomicBool) {
    let start = Instant::now();
    for index in 0.. {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let due = start + index * FRAME;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let is_key = keyframe.swap(false, Ordering::Relaxed);
        let size = bitrate.load(Ordering::Relaxed) as usize / 8 / 60 * if is_key { 5 } else { 1 };
        sender.send(VideoFrame {
            data: synthetic_frame(index, is_key, size),
            captured_at: Instant::now(),
            keyframe: is_key,
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_survive_loss_and_keyframe_requests_reach_the_encoder() {
    // Falha em vez de travar se algum evento esperado nunca vier.
    timeout(3 * LIMIT, share_and_watch())
        .await
        .expect("o teste passou do prazo total");
}

async fn share_and_watch() {
    let (sfu, url) = ScreenSfu::start().await;
    let client = |name: &str| SfuClient::new(&url, Some(Secret::new(name))).unwrap();

    let mut publisher = ScreenPublisher::start(client("ana"), BitrateConfig::default());
    let keyframe = Arc::new(AtomicBool::new(false));
    let bitrate = Arc::new(AtomicU32::new(3_200_000));
    let stop = Arc::new(AtomicBool::new(false));
    let encoder = {
        let sender = publisher.frame_sender();
        let (keyframe, bitrate, stop) = (keyframe.clone(), bitrate.clone(), stop.clone());
        std::thread::spawn(move || encode(&sender, &keyframe, &bitrate, &stop))
    };
    match timeout(LIMIT, publisher.next_event()).await.unwrap() {
        Some(PublisherEvent::Connected) => {}
        other => panic!("esperava Connected, veio {other:?}"),
    }

    let mut viewer = ScreenViewer::start(client("bia"), "ana");
    let requests = Arc::new(AtomicU32::new(0));
    let events = {
        let (requests, stop) = (requests.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                match timeout(Duration::from_millis(50), publisher.next_event()).await {
                    Ok(Some(PublisherEvent::KeyframeRequested)) => {
                        requests.fetch_add(1, Ordering::Relaxed);
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    Ok(Some(PublisherEvent::TargetBitrate(target))) => {
                        let before = bitrate.swap(target, Ordering::Relaxed);
                        assert!(target >= before, "2% de perda não é congestionamento");
                    }
                    Ok(other) => panic!("evento inesperado: {other:?}"),
                    Err(_) => {}
                }
            }
            // Devolvidos para serem encerrados no fim.
            (publisher, encoder)
        })
    };

    // A primeira inscrição é recusada (track inativa) e a seguinte funciona.
    match timeout(LIMIT, viewer.next_event()).await.unwrap() {
        Some(ViewerEvent::Disconnected(reason)) => {
            assert!(reason.contains("sfu_track_rejected"), "{reason}");
        }
        other => panic!("esperava a recusa, veio {other:?}"),
    }
    match timeout(LIMIT, viewer.next_event()).await.unwrap() {
        Some(ViewerEvent::Connected) => {}
        other => panic!("esperava Connected, veio {other:?}"),
    }

    let mut indexes: Vec<u32> = Vec::new();
    let mut last_time = 0;
    let mut decoder_asked_at = None;
    let mut answered = false;
    while indexes.len() < 180 {
        let event = timeout(LIMIT, viewer.next_event()).await.unwrap();
        let Some(ViewerEvent::Frame(frame)) = event else {
            panic!("evento inesperado: {event:?}");
        };
        let index = frame_index(&frame.data);
        assert_eq!(
            frame.data,
            synthetic_frame(index, frame.keyframe, frame.data.len()),
            "íntegro"
        );
        match indexes.last() {
            None => assert!(frame.keyframe, "começa por um quadro-chave"),
            Some(last) => {
                assert!(index > *last && frame.rtp_time > last_time, "em ordem");
                assert!(
                    index == last + 1 || frame.keyframe,
                    "sem referência perdida"
                );
                assert_eq!(frame.contiguous, index == last + 1);
            }
        }
        last_time = frame.rtp_time;
        indexes.push(index);
        // O PLI do decoder atravessa o SFU e volta como quadro-chave.
        if indexes.len() == 60 {
            decoder_asked_at = Some(requests.load(Ordering::Relaxed));
            viewer.request_keyframe();
        }
        answered |= frame.keyframe
            && decoder_asked_at.is_some_and(|before| requests.load(Ordering::Relaxed) > before);
    }
    assert!(answered, "o pedido do decoder não virou quadro-chave");
    let span = indexes.last().unwrap() - indexes[0] + 1;
    // Um pacote perdido duas vezes custa uma pausa até o próximo quadro-chave.
    assert!(span <= 225, "faltaram {} de {span} quadros", span - 180);

    let received = viewer.stats();
    assert!(received.kbps > 2_500, "{received:?}");
    viewer.stop().await;
    // Para o encoder e a task de eventos.
    stop.store(true, Ordering::Relaxed);
    let (publisher, encoder) = events.await.unwrap();
    let sent = publisher.stats();
    assert_eq!(sent.profile, Some(H264Profile::High));
    publisher.stop().await;
    encoder.join().unwrap();
    let state = sfu.state.lock().unwrap();
    assert!(state.lost_packets > 15, "{}", state.lost_packets);
    assert_eq!(state.stopped.len(), 2, "{:?}", state.stopped);
}
