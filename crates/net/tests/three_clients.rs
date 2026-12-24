//! Três clientes reais contra um Worker + SFU falso, com HTTP, WebSocket e UDP
//! de verdade. O SFU falso é ICE-lite, encaminha RTP e acusa renegociações
//! sobrepostas. Não substitui o teste contra o Cloudflare Realtime.

mod support;

use std::sync::Arc;
use std::time::Duration;

use disgracord_net::sfu_client::{Secret, SfuClient};
use disgracord_net::voice_client::{
    self, AudioPorts, ClientOptions, VOICE_REPLACED, VoiceCommand, VoiceError, VoiceStatus, WsState,
};
use disgracord_net::{EncodedAudioFrame, IncomingRtp};
use disgracord_protocol::ServerWsMessage;
use support::Mock;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

struct Client {
    commands: mpsc::Sender<VoiceCommand>,
    status: watch::Receiver<VoiceStatus>,
    task: JoinHandle<Result<(), VoiceError>>,
}

impl Client {
    fn join(url: &str, name: &str, muted: bool) -> Self {
        let client = SfuClient::new(url, Some(Secret::new(name))).unwrap();
        let (commands, command_rx) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(VoiceStatus::default());
        let task = tokio::spawn(voice_client::run(client, muted, command_rx, status_tx));
        Self {
            commands,
            status,
            task,
        }
    }

    /// Fica online sem entrar na voz e devolve as duas pontas do áudio.
    fn online(
        url: &str,
        name: &str,
    ) -> (
        Self,
        mpsc::Sender<EncodedAudioFrame>,
        mpsc::UnboundedReceiver<IncomingRtp>,
        mpsc::UnboundedReceiver<ServerWsMessage>,
    ) {
        let client = SfuClient::new(url, Some(Secret::new(name))).unwrap();
        let (commands, command_rx) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(VoiceStatus::default());
        let (audio_tx, outgoing) = mpsc::channel(64);
        let (incoming_tx, incoming) = mpsc::unbounded_channel();
        let (message_tx, messages) = mpsc::unbounded_channel();
        let options = ClientOptions {
            audio: Some(AudioPorts {
                outgoing,
                incoming: Arc::new(move |packet| {
                    let _ = incoming_tx.send(packet);
                }),
            }),
            messages: Some(message_tx),
            ..ClientOptions::default()
        };
        let task = tokio::spawn(voice_client::run_with(
            client, options, command_rx, status_tx,
        ));
        let client = Self {
            commands,
            status,
            task,
        };
        (client, audio_tx, incoming, messages)
    }

    async fn until(&mut self, what: &str, condition: impl Fn(&VoiceStatus) -> bool) -> VoiceStatus {
        self.until_within(15, what, condition).await
    }

    async fn until_within(
        &mut self,
        seconds: u64,
        what: &str,
        condition: impl Fn(&VoiceStatus) -> bool,
    ) -> VoiceStatus {
        let last = self.status.clone();
        let wait = self.status.wait_for(|s| condition(s));
        match tokio::time::timeout(Duration::from_secs(seconds), wait).await {
            Ok(status) => status.unwrap().clone(),
            Err(_) => panic!("não ocorreu: {what}; último: {:?}", last.borrow()),
        }
    }

    async fn send(&self, command: VoiceCommand) {
        self.commands.send(command).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_clients_survive_ws_drop_and_sfu_reconnect() {
    let (mock, url) = Mock::start().await;
    let mut a = Client::join(&url, "ana", false);
    let mut b = Client::join(&url, "bia", true);
    let mut c = Client::join(&url, "caio", false);

    for client in [&mut a, &mut b, &mut c] {
        let status = client.until("ouvir 2 peers", |s| s.rx_peers == 2).await;
        assert!(status.stats.ice_connected);
        assert!(status.stats.renegotiations >= 1);
    }

    // Quem entrou mudo só envia DTX, e os outros o reconhecem como silêncio.
    let status = b
        .until("DTX no mute", |s| s.stats.tx_dtx_packets >= 3)
        .await;
    assert_eq!(status.stats.tx_packets, status.stats.tx_dtx_packets);
    a.until("detectar DTX", |s| s.stats.dtx_jumps >= 2).await;

    // Queda do WebSocket: o áudio continua e a sessão SFU é a mesma.
    let before = a.status.borrow().stats.clone();
    a.send(VoiceCommand::DropWebSocket).await;
    let offline = a
        .until("WS cair", |s| s.ws_state == WsState::Reconnecting)
        .await;
    a.until("RTP seguir sem WS", |s| {
        s.ws_state == WsState::Reconnecting && s.stats.rx_packets > offline.stats.rx_packets
    })
    .await;
    let after = a.until("WS voltar", |s| s.stats.ws_reconnects == 1).await;
    assert!(after.stats.tx_packets > before.tx_packets);
    assert_eq!(after.stats.sfu_reconnects, 0);

    // Reconexão SFU: republica, reinscreve e os outros seguem a nova sessão.
    a.send(VoiceCommand::ReconnectSfu).await;
    a.until("nova sessão ouvir 2 peers", |s| {
        s.stats.sfu_reconnects == 1 && s.rx_peers == 2
    })
    .await;
    // Passa a janela de atividade para a stream antiga não contar.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    b.until("voltar a ouvir A", |s| s.rx_peers == 2).await;

    // Saída limpa reduz os peers dos demais.
    c.send(VoiceCommand::Leave).await;
    c.task.await.unwrap().unwrap();
    a.until("C sair", |s| s.rx_peers == 1).await;

    for client in [a, b] {
        client.send(VoiceCommand::Leave).await;
        client.task.await.unwrap().unwrap();
    }
    assert_eq!(mock.state.lock().unwrap().overlaps, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn real_audio_is_delivered_with_its_author_and_voice_is_optional() {
    let (mock, url) = Mock::start().await;
    let (mut ana, ana_audio, _ana_rx, _m) = Client::online(&url, "ana");
    let (mut bia, _bia_audio, mut bia_rx, mut bia_messages) = Client::online(&url, "bia");
    for client in [&mut ana, &mut bia] {
        let status = client
            .until("ficar online", |s| s.ws_state == WsState::Connected)
            .await;
        assert!(!status.in_voice && !status.stats.ice_connected);
    }
    assert!(mock.state.lock().unwrap().voices.is_empty());

    ana.send(VoiceCommand::JoinVoice).await;
    bia.send(VoiceCommand::JoinVoice).await;
    // Sem áudio da engine, o keepalive mantém as tracks vivas.
    for client in [&mut ana, &mut bia] {
        client.until("ouvir 1 peer", |s| s.rx_peers == 1).await;
    }

    while bia_rx.try_recv().is_ok() {}
    for i in 0..50u32 {
        let frame = EncodedAudioFrame {
            payload: vec![0x78, i as u8, 1, 2, 3],
            timestamp: 5_000 + i * 960,
            is_dtx: false,
        };
        ana_audio.send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut speech: Vec<IncomingRtp> = Vec::new();
    while let Ok(packet) = bia_rx.try_recv() {
        assert_eq!(packet.user_id, "ana");
        if packet.payload.len() == 5 {
            speech.push(packet);
        }
    }
    assert!(speech.len() >= 45, "{}", speech.len());
    for w in speech.windows(2) {
        let frames = u32::from(w[1].payload[1] - w[0].payload[1]);
        assert_eq!(w[1].timestamp.wrapping_sub(w[0].timestamp), frames * 960);
        assert_eq!(u32::from(w[1].seq.wrapping_sub(w[0].seq)), frames);
    }

    // Sair da voz mantém a presença, e dá para voltar.
    ana.send(VoiceCommand::LeaveVoice).await;
    let status = ana
        .until("sair da voz", |s| !s.in_voice && !s.stats.ice_connected)
        .await;
    assert_eq!(status.ws_state, WsState::Connected);
    bia.until("A sair", |s| s.rx_peers == 0).await;
    assert!(!mock.state.lock().unwrap().voices.contains_key("ana"));
    ana.send(VoiceCommand::JoinVoice).await;
    bia.until("A voltar", |s| s.rx_peers == 1).await;

    let mut welcomed = false;
    while let Ok(message) = bia_messages.try_recv() {
        welcomed |= matches!(message, ServerWsMessage::Welcome { .. });
    }
    assert!(welcomed, "mensagens do servidor são repassadas");
    for client in [ana, bia] {
        client.send(VoiceCommand::Leave).await;
        client.task.await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_taken_by_another_login_is_not_taken_back() {
    let (mock, url) = Mock::start().await;
    let (mut first, _audio, _rx, mut messages) = Client::online(&url, "ana");
    first.send(VoiceCommand::JoinVoice).await;
    first.until("entrar", |s| s.stats.ice_connected).await;
    let mut second = Client::join(&url, "ana+2", false);
    second.until("assumir", |s| s.stats.ice_connected).await;
    first.until("sair", |s| !s.in_voice).await;
    let told = async {
        while let Some(message) = messages.recv().await {
            if matches!(message, ServerWsMessage::Error { code, .. } if code == VOICE_REPLACED) {
                return;
            }
        }
        panic!("sem aviso");
    };
    tokio::time::timeout(Duration::from_secs(5), told)
        .await
        .unwrap();
    // A nova sessão gera presença; nada disso pode virar `voice_leave`.
    second.send(VoiceCommand::ReconnectSfu).await;
    second
        .until("nova sessão", |s| s.stats.sfu_reconnects == 1)
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let mut state = mock.state.lock().unwrap();
        assert_eq!(state.publishes, ["ana", "ana+2", "ana+2"]);
        assert!(state.leaves.is_empty(), "{:?}", state.leaves);
        state.lose_replaced = true;
    }

    // A volta, agora sem o aviso: só `session_not_owned` depois de reconectar.
    first.send(VoiceCommand::JoinVoice).await;
    first.until("retomar", |s| s.stats.ice_connected).await;
    second.send(VoiceCommand::DropWebSocket).await;
    second.until("sair sem o aviso", |s| !s.in_voice).await;
    let state = mock.state.lock().unwrap();
    assert_eq!(state.publishes.last().unwrap(), "ana");
    assert_eq!(state.publishes.len(), 4);
    assert!(state.voices.contains_key("ana"));
    assert!(first.status.borrow().in_voice);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_left_by_a_crash_is_cleaned_up_on_restart() {
    let (mock, url) = Mock::start().await;
    let mut crashed = Client::join(&url, "ana", false);
    crashed.until("entrar", |s| s.stats.ice_connected).await;
    crashed.task.abort();
    let (mut restarted, ..) = Client::online(&url, "ana");
    restarted
        .until("ficar online", |s| s.ws_state == WsState::Connected)
        .await;
    let cleaned = async {
        while mock.state.lock().unwrap().voices.contains_key("ana") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), cleaned)
        .await
        .expect("ficou em chamada");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_outage_does_not_take_the_voice_back() {
    let (mock, url) = Mock::start().await;
    let mut first = Client::join(&url, "ana", false);
    first.until("entrar", |s| s.stats.ice_connected).await;
    let offline = |on| {
        let mut state = mock.state.lock().unwrap();
        if on {
            state.offline.insert("ana".into());
        } else {
            state.offline.clear();
        }
    };
    offline(true);
    let mut second = Client::join(&url, "ana+2", false);
    second.until("assumir", |s| s.stats.ice_connected).await;
    first
        .until_within(60, "notar a queda", |s| !s.stats.ice_connected)
        .await;
    offline(false);
    first.until("sair", |s| !s.in_voice).await;
    assert_eq!(mock.state.lock().unwrap().publishes, ["ana", "ana+2"]);
    assert!(second.status.borrow().in_voice);
}

#[tokio::test]
async fn invalid_token_ends_the_call() {
    let (_mock, url) = Mock::start().await;
    let client = Client::join(&url, "intruso", false);
    let result = tokio::time::timeout(Duration::from_secs(5), client.task).await;
    assert!(matches!(
        result.unwrap().unwrap(),
        Err(VoiceError::Unauthorized)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_binary_joins_and_reports_without_leaking_the_token() {
    let (_mock, url) = Mock::start().await;
    let mut peer = Client::join(&url, "ana", false);
    let token = "token-da-bia";
    let probe = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_disgracord-probe"))
            .args(["join", "--server", &url, "--start-muted", "--duration", "5"])
            .args(["--unmute-at", "2", "--drop-ws-at", "3"])
            .env("DISGRACORD_TOKEN", token)
            .env("RUST_LOG", "trace")
            .output()
            .unwrap()
    });
    peer.until("ouvir o probe", |s| s.rx_peers == 1).await;
    let output = probe.await.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}");
    assert!(
        stdout.contains("ice=up") && stdout.contains("rx_peers=1"),
        "{stdout}"
    );
    assert!(stdout.contains("ws_reconn=1"), "{stdout}");
    for text in [&stdout, &stderr] {
        assert!(!text.contains(token), "token vazou");
    }
    for marker in ["a=ice-pwd", "a=fingerprint"] {
        assert!(!stderr.contains(marker), "SDP vazou em log: {marker}");
    }
}
