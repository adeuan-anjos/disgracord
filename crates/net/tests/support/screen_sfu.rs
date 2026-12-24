//! Rotas `/api/screen/*` + SFU falso de vídeo, com HTTP e UDP de verdade e perda
//! de pacotes RTP nos dois sentidos. Separado do SFU de voz, que é só de áudio.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use disgracord_net::discover_local_ip;
use disgracord_protocol::*;
use serde_json::{Value, json};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RtpPacket, RtpWrite};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc};

/// Perde 1% dos pacotes RTP em cada trecho: 2% de quem publica a quem assiste.
const LOSE_EVERY: u32 = 100;

#[derive(Clone)]
enum Bus {
    Packet(Arc<RtpPacket>, u32),
    KeyframeWanted,
}

#[derive(Default)]
pub struct State {
    next_id: u32,
    publisher: Option<String>,
    answers: HashMap<String, mpsc::UnboundedSender<String>>,
    /// A primeira inscrição falha, como quando a track ainda não está ativa.
    rejected_once: bool,
    pub stopped: Vec<String>,
    pub lost_packets: u32,
}

#[derive(Clone)]
pub struct ScreenSfu {
    pub state: Arc<Mutex<State>>,
    bus: broadcast::Sender<Bus>,
}

impl ScreenSfu {
    pub async fn start() -> (Self, String) {
        let sfu = Self {
            state: Arc::default(),
            bus: broadcast::channel(4096).0,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = sfu.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        (sfu, url)
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut data = Vec::new();
        let (path, body) = loop {
            let mut chunk = [0; 4096];
            match stream.read(&mut chunk).await {
                Ok(n) if n > 0 => data.extend_from_slice(&chunk[..n]),
                _ => return,
            }
            let text = String::from_utf8_lossy(&data);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length: usize = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.trim().parse().unwrap());
            if body.len() >= length {
                break (head.split(' ').nth(1).unwrap().to_owned(), body.to_owned());
            }
        };
        let (status, reply) = self.route(&path, &body).await;
        let reply = reply.to_string();
        let response = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }

    async fn route(&self, path: &str, body: &str) -> (u16, Value) {
        match path {
            "/api/screen/publish" => {
                let req: ScreenPublishRequest = serde_json::from_str(body).unwrap();
                let id = self.new_id("pub");
                let (mut rtc, socket) = new_rtc().await;
                let offer = SdpOffer::from_sdp_string(&req.offer.sdp).unwrap();
                let answer = rtc.sdp_api().accept_offer(offer).unwrap().to_sdp_string();
                tokio::spawn(
                    self.peer(rtc, socket, Role::Publisher, Mid::from(&*req.mid))
                        .run(None),
                );
                self.state.lock().unwrap().publisher = Some(id.clone());
                (
                    200,
                    json!({"session_id": id, "track_name": SCREEN_TRACK_NAME,
                        "answer": {"type": "answer", "sdp": answer}}),
                )
            }
            "/api/screen/watch" => {
                let publisher = {
                    let mut state = self.state.lock().unwrap();
                    let Some(publisher) = state.publisher.clone() else {
                        return (404, json!({"error": "not_sharing"}));
                    };
                    if !std::mem::replace(&mut state.rejected_once, true) {
                        return (502, json!({"error": "sfu_track_rejected"}));
                    }
                    publisher
                };
                let id = self.new_id("view");
                let (mut rtc, socket) = new_rtc().await;
                let mut api = rtc.sdp_api();
                let mid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
                let (offer, pending) = api.apply().unwrap();
                let (tx, rx) = mpsc::unbounded_channel();
                self.state.lock().unwrap().answers.insert(id.clone(), tx);
                tokio::spawn(
                    self.peer(rtc, socket, Role::Viewer, mid)
                        .run(Some((pending, rx))),
                );
                (
                    200,
                    json!({"session_id": id, "publisher_session_id": publisher,
                        "offer": {"type": "offer", "sdp": offer.to_sdp_string()}}),
                )
            }
            "/api/screen/renegotiate" => {
                let req: RenegotiateRequest = serde_json::from_str(body).unwrap();
                let state = self.state.lock().unwrap();
                state.answers[&req.session_id].send(req.answer.sdp).unwrap();
                (200, json!({"ok": true}))
            }
            "/api/screen/stop" => {
                let req: ScreenStopRequest = serde_json::from_str(body).unwrap();
                let mut state = self.state.lock().unwrap();
                if state.publisher.as_ref() == Some(&req.session_id) {
                    state.publisher = None;
                }
                state.stopped.push(req.session_id);
                (200, json!({"ok": true}))
            }
            _ => (404, json!({"error": "not_found"})),
        }
    }

    fn new_id(&self, prefix: &str) -> String {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        format!("{prefix}{}", state.next_id)
    }

    fn peer(&self, rtc: Rtc, socket: UdpSocket, role: Role, mid: Mid) -> Peer {
        Peer {
            local: socket.local_addr().unwrap(),
            rtc,
            socket,
            role,
            mid,
            sfu: self.clone(),
            media_packets: 0,
        }
    }
}

async fn new_rtc() -> (Rtc, UdpSocket) {
    let ip = discover_local_ip().unwrap();
    let socket = UdpSocket::bind((ip, 0)).await.unwrap();
    // Perfis padrão (nível 3.1): a negociação precisa tolerar outro nível.
    let mut rtc = Rtc::builder()
        .set_rtp_mode(true)
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());
    let candidate = Candidate::host(socket.local_addr().unwrap(), "udp").unwrap();
    rtc.add_local_candidate(candidate);
    (rtc, socket)
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Publisher,
    Viewer,
}

struct Peer {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    role: Role,
    mid: Mid,
    sfu: ScreenSfu,
    media_packets: u32,
}

type Negotiation = (SdpPendingOffer, mpsc::UnboundedReceiver<String>);

impl Peer {
    async fn run(mut self, negotiation: Option<Negotiation>) {
        if let Some((pending, mut answers)) = negotiation {
            let Some(sdp) = answers.recv().await else {
                return;
            };
            let answer = SdpAnswer::from_sdp_string(&sdp).unwrap();
            self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
        }
        let mut bus = self.sfu.bus.subscribe();
        let mut buffer = vec![0; 2048];
        loop {
            let timeout = loop {
                match self.rtc.poll_output().unwrap() {
                    Output::Timeout(at) => break at,
                    Output::Transmit(t) => {
                        if !self.loses(&t.contents) {
                            let _ = self.socket.send_to(&t.contents, t.destination).await;
                        }
                    }
                    Output::Event(event) => self.handle_event(event),
                }
            };
            if !self.rtc.is_alive() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep_until(timeout.into()) => {}
                received = self.socket.recv_from(&mut buffer) => {
                    if let Ok((n, source)) = received
                        && !self.loses(&buffer[..n])
                        && let Ok(r) = Receive::new(Protocol::Udp, source, self.local, &buffer[..n])
                    {
                        self.rtc.handle_input(Input::Receive(Instant::now(), r)).unwrap();
                        continue;
                    }
                }
                Ok(message) = bus.recv() => self.forward(message),
            }
            self.rtc
                .handle_input(Input::Timeout(Instant::now()))
                .unwrap();
        }
    }

    /// Descarta parte dos pacotes RTP (nunca RTCP, STUN ou DTLS).
    fn loses(&mut self, datagram: &[u8]) -> bool {
        let is_rtp = datagram.len() > 100
            && (128..192).contains(&datagram[0])
            && !(64..96).contains(&(datagram[1] & 0x7f));
        self.media_packets += u32::from(is_rtp);
        let lost = is_rtp && self.media_packets.is_multiple_of(LOSE_EVERY);
        self.sfu.state.lock().unwrap().lost_packets += u32::from(lost);
        lost
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::RtpPacket(packet) if self.role == Role::Publisher => {
                let profile = self
                    .rtc
                    .codec_config()
                    .find(|p| p.pt() == packet.header.payload_type)
                    .and_then(|p| p.spec().format.profile_level_id)
                    .unwrap();
                let _ = self
                    .sfu
                    .bus
                    .send(Bus::Packet(Arc::new(packet), profile >> 8));
            }
            Event::KeyframeRequest(_) => {
                let _ = self.sfu.bus.send(Bus::KeyframeWanted);
            }
            _ => {}
        }
    }

    fn forward(&mut self, message: Bus) {
        match (message, self.role) {
            (Bus::Packet(packet, profile), Role::Viewer) => {
                let pt = self
                    .rtc
                    .codec_config()
                    .find(|p| {
                        let spec = p.spec();
                        spec.codec == Codec::H264
                            && spec.format.packetization_mode == Some(1)
                            && spec.format.profile_level_id.map(|id| id >> 8) == Some(profile)
                    })
                    .unwrap()
                    .pt();
                let mut api = self.rtc.direct_api();
                let stream = api.stream_tx_by_mid(self.mid, None).unwrap();
                stream.write_rtp(
                    RtpWrite::new(
                        pt,
                        packet.seq_no,
                        packet.header.timestamp,
                        Instant::now(),
                        packet.payload.clone(),
                    )
                    .marker(packet.header.marker)
                    .nackable(true),
                );
            }
            (Bus::KeyframeWanted, Role::Publisher) => {
                let mut api = self.rtc.direct_api();
                if let Some(stream) = api.stream_rx_by_mid(self.mid, None) {
                    stream.request_keyframe(KeyframeRequestKind::Pli);
                }
            }
            _ => {}
        }
    }
}
