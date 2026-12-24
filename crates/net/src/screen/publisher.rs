//! Envio da tela: quadros do encoder → RTP → SFU.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use disgracord_protocol::{ScreenPublishRequest, SessionDescription};
use str0m::bwe::Bitrate;
use str0m::change::SdpAnswer;
use str0m::media::{Direction, MediaKind, Pt};
use str0m::rtp::RtpWrite;
use str0m::stats::PeerStats;
use str0m::{Event, Rtc};
use tokio::sync::{mpsc, oneshot, watch};

use super::bitrate::{Action, Sample};
use super::keyframe::KeyframeLimiter;
use super::send_queue::{Packet, SendQueue};
use super::transport::{Transport, Wake, add_h264, negotiated_h264, open};
use super::{
    BitrateConfig, BitrateController, End, H264Profile, Handle, OpenedSession, PublisherEvent,
    RateMeter, Role, ScreenError, ScreenStats, VideoFrame, supervise,
};
use crate::rtc_session::normalize_candidates;
use crate::sfu_client::SfuClient;

/// Quadros entre a thread do encoder e a rede. Só absorve atrasos da task; o
/// limite de latência de verdade está na [`SendQueue`].
const FRAME_CHANNEL: usize = 4;
/// A Cloudflare descarta a track após 30 s sem pacotes, e nada a traz de volta.
const TRACK_EXPIRES: Duration = Duration::from_secs(25);
const RTP_CLOCK: u128 = 90_000;
const PROFILES: [H264Profile; 3] = [
    H264Profile::High,
    H264Profile::ConstrainedHigh,
    H264Profile::ConstrainedBaseline,
];

/// Publica a tela e se reconecta sozinho até [`Self::stop`] ou ser solto.
///
/// O encoder precisa entregar quadros sem parar, mesmo com a imagem parada: o
/// SFU descarta uma track após 30 s sem pacotes, e quem assiste reconecta antes.
pub struct ScreenPublisher {
    frames: FrameSender,
    events: mpsc::UnboundedReceiver<PublisherEvent>,
    handle: Handle,
}

impl ScreenPublisher {
    /// Precisa ser chamado dentro de um runtime Tokio.
    pub fn start(client: SfuClient, bitrate: BitrateConfig) -> Self {
        let (frame_tx, frames) = mpsc::channel(FRAME_CHANNEL);
        let (event_tx, events) = mpsc::unbounded_channel();
        let (stats_tx, stats) = watch::channel(ScreenStats::default());
        let (stop, stop_rx) = oneshot::channel();
        let sender = FrameSender {
            frames: frame_tx,
            lost: Arc::new(AtomicBool::new(false)),
            dropped: Arc::default(),
        };
        let role = Publisher {
            frames,
            lost: sender.lost.clone(),
            channel_dropped: sender.dropped.clone(),
            events: event_tx,
            stats: stats_tx,
            controller: BitrateController::new(bitrate),
        };
        Self {
            frames: sender,
            events,
            handle: Handle {
                stop,
                task: tokio::spawn(supervise(role, client, stop_rx)),
                stats,
            },
        }
    }

    /// Entrada de quadros, para mover à thread de codificação.
    pub fn frame_sender(&self) -> FrameSender {
        self.frames.clone()
    }

    /// Próximo evento; `None` depois do encerramento definitivo. Cancel-safe.
    pub async fn next_event(&mut self) -> Option<PublisherEvent> {
        self.events.recv().await
    }

    pub fn stats(&self) -> ScreenStats {
        *self.handle.stats.borrow()
    }

    /// Encerra a sessão e avisa o servidor.
    pub async fn stop(self) {
        self.handle.stop().await;
    }
}

#[derive(Clone, Debug)]
pub struct FrameSender {
    frames: mpsc::Sender<VideoFrame>,
    /// Um quadro se perdeu aqui: os seguintes não têm referência.
    lost: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl FrameSender {
    /// Entrega um quadro sem bloquear. Devolve `false` se ele foi descartado.
    pub fn send(&self, frame: VideoFrame) -> bool {
        let keyframe = frame.keyframe;
        let sent =
            (keyframe || !self.lost.load(Ordering::Acquire)) && self.frames.try_send(frame).is_ok();
        if !sent {
            self.lost.store(true, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        } else if keyframe {
            self.lost.store(false, Ordering::Release);
        }
        sent
    }
}

struct Publisher {
    frames: mpsc::Receiver<VideoFrame>,
    lost: Arc<AtomicBool>,
    channel_dropped: Arc<AtomicU64>,
    events: mpsc::UnboundedSender<PublisherEvent>,
    stats: watch::Sender<ScreenStats>,
    controller: BitrateController,
}

impl Role for Publisher {
    const STOP_LOST_SESSION: bool = false;

    async fn connect(
        &self,
        client: &SfuClient,
        opened: &OpenedSession,
    ) -> Result<Transport, ScreenError> {
        // Modo RTP: o espaçamento e o descarte são da `SendQueue`; o `str0m` cuida
        // de NACK/RTX, TWCC e da estimativa de banda.
        let mut config = Rtc::builder()
            .set_rtp_mode(true)
            .clear_codecs()
            .enable_bwe(Some(Bitrate::bps(self.controller.current().into())))
            .set_bwe_smoothing(false);
        add_h264(config.codec_config(), &PROFILES);
        let (mut rtc, socket) = open(config)?;

        let mut api = rtc.sdp_api();
        let mid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        let (offer, pending) = api.apply().expect("add_media sempre gera mudança");
        let response = client
            .screen_publish(&ScreenPublishRequest {
                mid: mid.to_string(),
                offer: SessionDescription {
                    sdp_type: "offer".to_owned(),
                    sdp: offer.to_sdp_string(),
                },
            })
            .await?;
        opened.set(&response.session_id);
        let answer = SdpAnswer::from_sdp_string(&normalize_candidates(&response.answer.sdp))
            .map_err(|_| ScreenError::InvalidSdp)?;
        rtc.sdp_api().accept_answer(pending, answer)?;
        if negotiated_h264(&rtc, mid).is_empty() {
            return Err(ScreenError::H264NotNegotiated);
        }
        if let Some(stream) = rtc.direct_api().stream_tx_by_mid(mid, None) {
            stream.set_unpaced(true);
        }
        Ok(Transport::new(rtc, socket, mid)?)
    }

    async fn run(&mut self, transport: &mut Transport, stop: &mut oneshot::Receiver<()>) -> End {
        self.controller.restart();
        let mut session = Session::new(self.controller.current());
        self.apply_bitrate(transport, &mut session);
        loop {
            let now = Instant::now();
            let deadline = [session.queue.deadline(), session.gate.deadline(now)]
                .into_iter()
                .flatten()
                .min();
            let (wake, frame) = tokio::select! {
                _ = &mut *stop => return End::Stopped,
                Some(frame) = self.frames.recv() => (Wake::Timer, Some(frame)),
                wake = transport.wait(deadline) => (wake, None),
            };
            let now = Instant::now();
            let result = self.step(transport, &mut session, wake, frame, now);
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
        let _ = self.events.send(PublisherEvent::Disconnected(reason));
    }
}

/// Estado que vale só para uma conexão.
struct Session {
    connected: bool,
    queue: SendQueue,
    gate: KeyframeLimiter,
    meter: RateMeter,
    clock: Option<RtpClock>,
    pt: Option<Pt>,
    next_seq: u64,
    /// Último pacote de vídeo enviado, ou a conexão.
    last_sent: Instant,
    /// Perda informada em RTCP RR, para SFUs que não respondem TWCC.
    reported_loss: Option<f32>,
}

impl Session {
    fn new(bitrate: u32) -> Self {
        Self {
            connected: false,
            queue: SendQueue::new(Instant::now(), bitrate),
            gate: KeyframeLimiter::default(),
            meter: RateMeter::default(),
            clock: None,
            pt: None,
            // Abaixo de 65.536, como o SRTP exige na partida.
            next_seq: 1,
            last_sent: Instant::now(),
            reported_loss: None,
        }
    }
}

impl Publisher {
    fn step(
        &mut self,
        transport: &mut Transport,
        session: &mut Session,
        wake: Wake,
        frame: Option<VideoFrame>,
        now: Instant,
    ) -> Result<(), String> {
        transport.handle(wake, now)?;
        for event in std::mem::take(&mut transport.events) {
            self.handle_event(event, transport, session, now);
        }
        // Antes da conexão os quadros são velhos demais para guardar.
        if let Some(frame) = frame.filter(|_| session.connected) {
            if now >= session.last_sent + TRACK_EXPIRES {
                return Err("a track expirou por falta de vídeo".into());
            }
            self.push_frame(&frame, transport, session, now);
        }

        let mut wrote = false;
        while let Some(packet) = session.queue.pop(now) {
            if packet.marker {
                session.meter.frame();
            }
            write_packet(transport, session, packet)?;
            wrote = true;
        }
        if wrote {
            session.last_sent = now;
            transport.advance(now)?;
        }

        if session.connected
            && (session.queue.needs_keyframe() || self.lost.load(Ordering::Acquire))
        {
            // Insiste até chegar: um pedido isolado poderia se perder no encoder.
            session.gate.request();
        }
        if session.gate.poll(now) {
            self.stats.send_modify(|s| s.keyframe_requests += 1);
            let _ = self.events.send(PublisherEvent::KeyframeRequested);
        }
        Ok(())
    }

    fn push_frame(
        &mut self,
        frame: &VideoFrame,
        transport: &Transport,
        session: &mut Session,
        now: Instant,
    ) {
        session.queue.push(frame, now);
        if frame.keyframe {
            session.gate.satisfied();
            if session.pt.is_none() {
                let (pt, profile) = choose_payload_type(transport, &frame.data);
                session.pt = Some(pt);
                self.stats.send_modify(|s| s.profile = profile);
            }
        }
        let dropped =
            session.queue.take_dropped() + self.channel_dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            self.stats.send_modify(|s| s.dropped_frames += dropped);
        }
    }

    fn handle_event(
        &mut self,
        event: Event,
        transport: &mut Transport,
        session: &mut Session,
        now: Instant,
    ) {
        match event {
            Event::Connected => {
                session.connected = true;
                session.last_sent = now;
                self.stats.send_modify(|s| s.connected = true);
                let _ = self.events.send(PublisherEvent::Connected);
                let target = self.controller.current();
                let _ = self.events.send(PublisherEvent::TargetBitrate(target));
            }
            Event::KeyframeRequest(_) => session.gate.request(),
            Event::MediaEgressStats(stats) => {
                session.reported_loss = stats.loss.or(session.reported_loss);
            }
            Event::PeerStats(stats) if session.connected => {
                self.handle_stats(&stats, transport, session, now);
            }
            _ => {}
        }
    }

    fn handle_stats(
        &mut self,
        stats: &PeerStats,
        transport: &mut Transport,
        session: &mut Session,
        now: Instant,
    ) {
        let estimate = stats
            .bwe_tx
            .map(|b| u32::try_from(b.as_u64()).unwrap_or(u32::MAX));
        let loss = stats.egress_loss_fraction.or(session.reported_loss);
        let (kbps, fps) = session.meter.report(now, stats.bytes_tx);
        let sample = Sample {
            estimate,
            loss,
            sent: kbps.saturating_mul(1_000),
        };
        match self.controller.observe(now, sample) {
            Some(Action::Target(target)) => {
                tracing::info!(target, ?estimate, ?loss, "bitrate da tela ajustado");
                self.apply_bitrate(transport, session);
                let _ = self.events.send(PublisherEvent::TargetBitrate(target));
            }
            Some(Action::ResetEstimate) => {
                let current = Bitrate::bps(self.controller.current().into());
                transport.rtc.bwe().reset(current);
            }
            None => {}
        }
        self.stats.send_modify(|s| {
            s.kbps = kbps;
            s.fps = fps;
            s.loss = loss.unwrap_or(0.0);
            s.rtt = round_trip(stats);
            s.estimated_bitrate = estimate;
            s.target_bitrate = Some(self.controller.current());
        });
    }

    fn apply_bitrate(&self, transport: &mut Transport, session: &mut Session) {
        session.queue.set_bitrate(self.controller.current());
        // As sondagens do `str0m` vão ao dobro do desejado.
        let desired = u64::from(self.controller.wanted()) / 2;
        transport
            .rtc
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::bps(desired));
    }
}

fn write_packet(
    transport: &mut Transport,
    session: &mut Session,
    packet: Packet,
) -> Result<(), String> {
    let clock = session
        .clock
        .get_or_insert_with(|| RtpClock::new(packet.captured_at));
    let time = clock.timestamp(packet.captured_at, packet.marker);
    let pt = session.pt.ok_or("quadro sem payload type")?;
    let mid = transport.mid;
    let mut api = transport.rtc.direct_api();
    let stream = api
        .stream_tx_by_mid(mid, None)
        .ok_or("a track de tela deixou de existir")?;
    let seq = session.next_seq;
    session.next_seq += 1;
    stream.write_rtp(
        RtpWrite::new(pt, seq.into(), time, packet.captured_at, packet.payload)
            .marker(packet.marker)
            .nackable(true),
    );
    Ok(())
}

/// RTT do ICE quando houver: o do TWCC inclui a espera pelo relatório.
pub(super) fn round_trip(stats: &PeerStats) -> Option<Duration> {
    stats
        .selected_candidate_pair
        .as_ref()
        .and_then(|pair| pair.current_round_trip_time)
        .or(stats.rtt)
}

/// Payload type cujo perfil é o do SPS; sem ele, o melhor que o SFU aceitou.
fn choose_payload_type(transport: &Transport, keyframe: &[u8]) -> (Pt, Option<H264Profile>) {
    let accepted: Vec<_> = negotiated_h264(&transport.rtc, transport.mid)
        .iter()
        .map(|params| {
            let id = params.spec().format.profile_level_id.unwrap_or(0x42_e01f);
            let [_, idc, constraints, _] = id.to_be_bytes();
            (params.pt(), H264Profile::from_idc(idc, constraints))
        })
        .collect();
    let encoded = sps_profile(keyframe);
    let exact = accepted
        .iter()
        .find(|(_, profile)| encoded.is_some() && *profile == encoded);
    if exact.is_none() {
        tracing::warn!(?encoded, ?accepted, "perfil H.264 do encoder não negociado");
    }
    *exact
        .or(accepted.first())
        .expect("connect garante ao menos um H.264")
}

fn sps_profile(annex_b: &[u8]) -> Option<H264Profile> {
    const SPS: u8 = 7;
    annex_b
        .windows(6)
        .find(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == SPS)
        .and_then(|w| H264Profile::from_idc(w[4], w[5]))
}

/// Converte o instante da captura no relógio RTP de 90 kHz.
#[derive(Debug)]
struct RtpClock {
    origin: Instant,
    base: u32,
    /// Deslocamento do quadro anterior e do quadro em envio.
    previous: Option<u64>,
}

impl RtpClock {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            base: RandomState::new().hash_one(origin) as u32,
            previous: None,
        }
    }

    /// Mesmo valor em todos os pacotes do quadro e sempre maior que o do
    /// anterior: carimbos iguais fundiriam dois quadros no receptor.
    fn timestamp(&mut self, captured_at: Instant, end_of_frame: bool) -> u32 {
        let nanos = captured_at
            .saturating_duration_since(self.origin)
            .as_nanos();
        let ticks = (nanos * RTP_CLOCK / 1_000_000_000) as u64;
        let offset = self.previous.map_or(ticks, |last| ticks.max(last + 1));
        if end_of_frame {
            self.previous = Some(offset);
        }
        self.base.wrapping_add(offset as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_time_follows_the_capture_and_never_repeats() {
        let start = Instant::now();
        let mut clock = RtpClock::new(start);
        let first = clock.timestamp(start, false);
        assert_eq!(clock.timestamp(start, true), first);
        assert_eq!(clock.timestamp(start, true), first.wrapping_add(1));
        let later = start + Duration::from_millis(100);
        assert_eq!(clock.timestamp(later, true), first.wrapping_add(9_000));
    }

    #[test]
    fn reads_the_profile_from_the_sps() {
        let sps = |idc, constraints| {
            sps_profile(&[0, 0, 0, 1, 9, 16, 0, 0, 0, 1, 0x67, idc, constraints, 42])
        };
        assert_eq!(sps(0x64, 0), Some(H264Profile::High));
        assert_eq!(sps(0x64, 0x0c), Some(H264Profile::ConstrainedHigh));
        assert_eq!(sps(0x42, 0xe0), Some(H264Profile::ConstrainedBaseline));
        assert_eq!(sps_profile(&[0, 0, 0, 1, 0x65, 1, 2, 3]), None);
    }
}
