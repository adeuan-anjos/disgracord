//! Recepção da tela: SFU → quadros H.264 completos, em ordem e decodificáveis.

use std::sync::Arc;
use std::time::{Duration, Instant};

use disgracord_protocol::{RenegotiateRequest, ScreenWatchRequest, SessionDescription};
use str0m::change::SdpOffer;
use str0m::media::{KeyframeRequestKind, Mid};
use str0m::rtp::{RawPacket, RtpHeader};
use str0m::{Event, Rtc};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::assembler::{Assembler, Frame, Packet};
use super::keyframe::KeyframeRequester;
use super::publisher::round_trip;
use super::transport::{Transport, add_h264, negotiated_h264, open};
use super::{
    End, H264Profile, Handle, OpenedSession, RateMeter, ReceivedFrame, Role, ScreenError,
    ScreenStats, ViewerEvent, supervise,
};
use crate::rtc_session::normalize_candidates;
use crate::sfu_client::SfuClient;

/// Quadros à espera do decoder (cerca de 250 ms). Cobre a rajada que uma
/// retransmissão libera; passando disso, descarta em vez de atrasar.
const FRAME_CHANNEL: usize = 16;
/// Sem vídeo por este tempo, o publicador provavelmente trocou de sessão.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// O PLI precisa do SSRC, que pode só ser conhecido no primeiro pacote.
const PLI_RETRY: Duration = Duration::from_millis(50);
/// Pedidos seguidos (cerca de 8 s) sem o vídeo se firmar.
const STRUGGLING_AFTER: u32 = 5;
const STRUGGLING_LOSS: f32 = 0.01;
/// O SFU repassa o perfil de quem publica; aqui aceitamos todos os comuns.
const PROFILES: [H264Profile; 5] = [
    H264Profile::High,
    H264Profile::ConstrainedHigh,
    H264Profile::Main,
    H264Profile::ConstrainedBaseline,
    H264Profile::Baseline,
];

/// Assiste à tela de um participante até [`Self::stop`] ou ser solto.
pub struct ScreenViewer {
    /// Conexão e queda; os quadros têm fila própria, limitada.
    control: mpsc::UnboundedReceiver<ViewerEvent>,
    frames: mpsc::Receiver<ReceivedFrame>,
    keyframe_wanted: Arc<Notify>,
    handle: Handle,
}

impl ScreenViewer {
    /// Precisa ser chamado dentro de um runtime Tokio.
    pub fn start(client: SfuClient, user_id: impl Into<String>) -> Self {
        let (control_tx, control) = mpsc::unbounded_channel();
        let (frame_tx, frames) = mpsc::channel(FRAME_CHANNEL);
        let (stats_tx, stats) = watch::channel(ScreenStats::default());
        let (stop, stop_rx) = oneshot::channel();
        let keyframe_wanted = Arc::new(Notify::new());
        let role = Viewer {
            user_id: user_id.into(),
            control: control_tx,
            frames: frame_tx,
            keyframe_wanted: keyframe_wanted.clone(),
            stats: stats_tx,
        };
        Self {
            control,
            frames,
            keyframe_wanted,
            handle: Handle {
                stop,
                task: tokio::spawn(supervise(role, client, stop_rx)),
                stats,
            },
        }
    }

    /// Próximo evento; `None` depois do encerramento definitivo, por exemplo
    /// quando a pessoa parou de compartilhar. Cancel-safe.
    pub async fn next_event(&mut self) -> Option<ViewerEvent> {
        tokio::select! {
            biased;
            Some(event) = self.control.recv() => Some(event),
            Some(frame) = self.frames.recv() => Some(ViewerEvent::Frame(frame)),
            else => None,
        }
    }

    /// O decoder perdeu o estado e precisa de um quadro-chave. Pedidos próximos
    /// são agrupados.
    pub fn request_keyframe(&self) {
        self.keyframe_wanted.notify_one();
    }

    pub fn stats(&self) -> ScreenStats {
        *self.handle.stats.borrow()
    }

    /// Encerra a sessão e avisa o servidor.
    pub async fn stop(self) {
        self.handle.stop().await;
    }
}

struct Viewer {
    user_id: String,
    control: mpsc::UnboundedSender<ViewerEvent>,
    frames: mpsc::Sender<ReceivedFrame>,
    keyframe_wanted: Arc<Notify>,
    stats: watch::Sender<ScreenStats>,
}

impl Role for Viewer {
    const STOP_LOST_SESSION: bool = true;

    async fn connect(
        &self,
        client: &SfuClient,
        opened: &OpenedSession,
    ) -> Result<Transport, ScreenError> {
        let mut config = Rtc::builder()
            .set_rtp_mode(true)
            // Para ver as retransmissões que o `str0m` descarta: ver `repaired`.
            .enable_raw_packets(true)
            .clear_codecs();
        add_h264(config.codec_config(), &PROFILES);
        let (rtc, socket) = open(config)?;

        let response = client
            .screen_watch(&ScreenWatchRequest {
                user_id: self.user_id.clone(),
            })
            .await?;
        let session_id = response.session_id;
        opened.set(&session_id);
        let (rtc, mid, answer) = answer_offer(rtc, &response.offer.sdp)?;
        client
            .screen_renegotiate(&RenegotiateRequest {
                session_id: session_id.clone(),
                answer: SessionDescription {
                    sdp_type: "answer".to_owned(),
                    sdp: answer,
                },
            })
            .await?;
        Ok(Transport::new(rtc, socket, mid)?)
    }

    async fn run(&mut self, transport: &mut Transport, stop: &mut oneshot::Receiver<()>) -> End {
        let mut session = Session {
            connected: false,
            waiting: true,
            assembler: Assembler::default(),
            interrupted: false,
            newest: None,
            struggling: false,
            gate: KeyframeRequester::default(),
            meter: RateMeter::default(),
            last_media: Instant::now(),
        };
        let keyframe_wanted = self.keyframe_wanted.clone();
        loop {
            let now = Instant::now();
            let stall = session
                .connected
                .then(|| session.last_media + STALL_TIMEOUT);
            let deadline = [
                session.gate.deadline(now),
                session.assembler.deadline(now),
                stall,
            ]
            .into_iter()
            .flatten()
            .min();
            let wake = tokio::select! {
                _ = &mut *stop => return End::Stopped,
                () = keyframe_wanted.notified() => {
                    if session.connected {
                        session.gate.request(now);
                    }
                    continue;
                }
                wake = transport.wait(deadline) => wake,
            };
            let now = Instant::now();
            let result = transport
                .handle(wake, now)
                .and_then(|()| self.step(transport, &mut session, now));
            transport.flush().await;
            if let Err(reason) = result {
                return End::Lost(reason);
            }
        }
    }

    fn disconnected(&mut self, reason: String) {
        self.stats.send_modify(|s| {
            s.reconnects += u64::from(s.connected);
            s.connected = false;
            (s.kbps, s.fps) = (0, 0.0);
        });
        let _ = self.control.send(ViewerEvent::Disconnected(reason));
    }
}

/// Aplica a oferta do SFU e devolve a mídia de vídeo e a resposta.
fn answer_offer(mut rtc: Rtc, offer: &str) -> Result<(Rtc, Mid, String), ScreenError> {
    let mid = offer
        .lines()
        .skip_while(|line| !line.starts_with("m=video"))
        .find_map(|line| line.strip_prefix("a=mid:"))
        .map(|mid| Mid::from(mid.trim()))
        .ok_or(ScreenError::InvalidSdp)?;
    let offer = SdpOffer::from_sdp_string(&normalize_candidates(offer))
        .map_err(|_| ScreenError::InvalidSdp)?;
    let answer = rtc.sdp_api().accept_offer(offer)?;
    if negotiated_h264(&rtc, mid).is_empty() {
        return Err(ScreenError::H264NotNegotiated);
    }
    Ok((rtc, mid, answer.to_sdp_string()))
}

/// Pacote original contido em uma retransmissão (RFC 4588).
///
/// O `str0m` só aceita retransmissões entre os 100 pacotes mais novos, cerca de
/// 110 ms a 8 Mbps, e menos ainda dentro de um quadro-chave. Com RTT de 80 ms boa
/// parte chega tarde para ele, mas ainda a tempo para o [`Assembler`], que ignora
/// repetidos e o que já passou.
pub(super) fn repaired(
    rtc: &Rtc,
    newest: Option<(u64, u64)>,
    header: &RtpHeader,
    data: &[u8],
    now: Instant,
) -> Option<Packet> {
    let is_rtx = rtc
        .codec_config()
        .params()
        .iter()
        .any(|p| p.resend() == Some(header.payload_type));
    let (original_seq, payload) = data.split_first_chunk::<2>()?;
    if !is_rtx || payload.is_empty() {
        return None;
    }
    let (newest_seq, newest_time) = newest?;
    let seq_behind = (newest_seq as u16).wrapping_sub(u16::from_be_bytes(*original_seq)) as i16;
    let time_behind = (newest_time as u32).wrapping_sub(header.timestamp) as i32;
    Some(Packet {
        seq: newest_seq.checked_add_signed(-i64::from(seq_behind))?,
        time: newest_time.checked_add_signed(-i64::from(time_behind))?,
        marker: header.marker,
        payload: payload.into(),
        arrival: now,
    })
}

/// Estado que vale só para uma conexão.
struct Session {
    connected: bool,
    /// Falta uma referência: só um quadro-chave pode ser entregue.
    waiting: bool,
    /// Houve descarte desde o último quadro entregue.
    interrupted: bool,
    assembler: Assembler,
    /// Mais novos vistos, para estender os campos de uma retransmissão.
    newest: Option<(u64, u64)>,
    struggling: bool,
    gate: KeyframeRequester,
    meter: RateMeter,
    last_media: Instant,
}

impl Viewer {
    fn step(
        &mut self,
        transport: &mut Transport,
        session: &mut Session,
        now: Instant,
    ) -> Result<(), String> {
        for event in std::mem::take(&mut transport.events) {
            match event {
                Event::Connected => {
                    session.connected = true;
                    session.last_media = now;
                    self.stats.send_modify(|s| s.connected = true);
                    let _ = self.control.send(ViewerEvent::Connected);
                }
                Event::RtpPacket(packet) => {
                    session.last_media = now;
                    session.newest = session
                        .newest
                        .max(Some((*packet.seq_no, packet.time.numer())));
                    session.assembler.push(Packet {
                        seq: *packet.seq_no,
                        time: packet.time.numer(),
                        marker: packet.header.marker,
                        payload: packet.payload,
                        arrival: now,
                    });
                }
                Event::RawPacket(raw) => {
                    if let RawPacket::RtpRx(header, data) = *raw
                        && let Some(packet) =
                            repaired(&transport.rtc, session.newest, &header, &data, now)
                    {
                        session.assembler.push(packet);
                    }
                }
                Event::PeerStats(stats) => {
                    let (kbps, fps) = session.meter.report(now, stats.bytes_rx);
                    let rtt = round_trip(&stats);
                    if let Some(rtt) = rtt {
                        session.assembler.set_rtt(rtt);
                    }
                    self.stats.send_modify(|s| {
                        s.kbps = kbps;
                        s.fps = fps;
                        s.loss = stats.ingress_loss_fraction.unwrap_or(0.0);
                        s.rtt = rtt;
                    });
                }
                _ => {}
            }
        }
        while let Some(frame) = session.assembler.pop(now) {
            self.deliver(frame, session);
        }
        if session.connected && now >= session.last_media + STALL_TIMEOUT {
            return Err("nenhum vídeo recebido do SFU".into());
        }
        if session.connected && (session.waiting || session.assembler.wants_keyframe(now)) {
            session.gate.request(now);
        }
        if session.gate.poll(now) {
            let mut api = transport.rtc.direct_api();
            let stream = api.stream_rx_by_mid(transport.mid, None);
            let requested = stream
                .map(|stream| stream.request_keyframe(KeyframeRequestKind::Pli))
                .is_some();
            if requested {
                self.stats.send_modify(|s| s.keyframe_requests += 1);
                self.check_struggle(session);
                transport.advance(now)?;
            } else {
                session.gate.retry_at(now + PLI_RETRY);
            }
        }
        Ok(())
    }

    /// Avisa uma vez por episódio: vários pedidos seguidos, com pacotes que nunca
    /// chegam. Sem perda, o problema seria de quem publica.
    fn check_struggle(&self, session: &mut Session) {
        let struggling = session.gate.attempts() >= STRUGGLING_AFTER
            && session.assembler.missing() >= STRUGGLING_LOSS;
        if struggling && !session.struggling {
            let _ = self.control.send(ViewerEvent::Struggling);
        }
        // Um episódio novo recomeça a contagem de pedidos.
        session.struggling = struggling || (session.struggling && session.gate.attempts() > 1);
    }

    fn deliver(&self, frame: Frame, session: &mut Session) {
        session.interrupted |= !frame.contiguous;
        if frame.keyframe {
            session.waiting = false;
            session.gate.satisfied();
        }
        if !session.waiting {
            let frame = ReceivedFrame {
                data: frame.data,
                rtp_time: frame.time,
                keyframe: frame.keyframe,
                contiguous: !session.interrupted,
                arrival: frame.arrival,
            };
            if self.frames.try_send(frame).is_ok() {
                session.interrupted = false;
                session.meter.frame();
                return;
            }
            // O decoder não acompanha: recomeça do próximo quadro-chave.
            session.waiting = true;
        }
        session.interrupted = true;
        self.stats.send_modify(|s| s.dropped_frames += 1);
    }
}
