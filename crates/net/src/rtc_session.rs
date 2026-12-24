//! Uma sessão WebRTC com o SFU: socket UDP + `str0m` em modo RTP.
//!
//! [`RtcCore`] não faz I/O e garante a invariante do `str0m`: toda mutação é
//! seguida de `poll_output` até `Output::Timeout`. [`RtcSession`] acrescenta o
//! socket, o HTTP e a fila serial de renegociação. Para reconectar, chame
//! [`RtcSession::close`] e crie outra sessão com [`RtcSession::connect`].

use std::collections::HashMap;
use std::future::{Future, pending};
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use disgracord_protocol::{
    CloseTracksRequest, PublishTrackRequest, RemoteTrackSpec, RenegotiateRequest,
    SessionDescription, SubscribeTracksRequest, SubscribeTracksResponse,
};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, Mid, Pt};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::rtp::RtpWrite;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::net::UdpSocket;
use tokio::time::sleep_until;

use crate::negotiation::{NegotiationQueue, Operation, backoff};
use crate::rtp::{
    ArrivalTracker, AudioClock, ExternalClock, OPUS_CLOCK_RATE, OPUS_SILENCE, ScheduledPacket,
};
use crate::sfu_client::{ApiError, SfuClient};
use crate::{EncodedAudioFrame, LocalIpError, SessionStats, discover_local_ip};

pub const TRACK_NAME: &str = "voice";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// ICE pode voltar sozinho de uma oscilação curta.
const DISCONNECT_GRACE: Duration = Duration::from_secs(5);
/// Um peer mudo ainda envia a cada 400 ms.
const PEER_ACTIVE_WINDOW: Duration = Duration::from_secs(2);
const MAX_RENEGOTIATE_REJECTIONS: u32 = 3;
const MAX_SUBSCRIBE_REJECTIONS: u32 = 5;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    LocalIp(#[from] LocalIpError),
    #[error("socket UDP: {0}")]
    Socket(#[from] io::Error),
    #[error("WebRTC: {0}")]
    Rtc(#[from] RtcError),
    #[error(transparent)]
    Api(#[from] ApiError),
    // O conteúdo do SDP não entra no erro para não vazar em logs.
    #[error("SDP inválido recebido do SFU ({0})")]
    InvalidSdp(&'static str),
    #[error("o SFU não aceitou Opus a 48 kHz")]
    OpusNotNegotiated,
}

/// Remove dos candidatos ICE as extensões que o `str0m` não precisa.
///
/// O parser do `str0m` 0.26 só aceita as extensões em uma ordem fixa
/// (`generation` antes de `ufrag`) e ignora em silêncio a linha que foge dela. O
/// SFU da Cloudflare envia `ufrag ... generation 0`, o que deixava o ICE sem
/// nenhum candidato remoto. O `ufrag` pode sair: vale o `a=ice-ufrag` do SDP.
pub(crate) fn normalize_candidates(sdp: &str) -> String {
    /// foundation, component, transporte, prioridade, IP, porta, `typ` e tipo.
    const FIXED_FIELDS: usize = 8;

    let mut out = String::with_capacity(sdp.len());
    for line in sdp.lines() {
        if line.starts_with("a=candidate:") {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            let (fixed, extensions) = fields.split_at(fields.len().min(FIXED_FIELDS));
            out.push_str(&fixed.join(" "));
            // A ordem entre estas também é fixa no parser.
            for name in ["raddr", "rport", "tcptype"] {
                if let Some(pair) = extensions
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .find(|[key, _]| *key == name)
                {
                    out.push(' ');
                    out.push_str(&pair.join(" "));
                }
            }
        } else {
            out.push_str(line);
        }
        out.push_str("\r\n");
    }
    out
}

#[derive(Debug)]
struct MediaRx {
    tracker: ArrivalTracker,
    last_packet: Instant,
}

/// De onde vem o áudio enviado.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioSource {
    /// Frames de silêncio gerados aqui, na cadência de fala ou de DTX (probe).
    #[default]
    Synthetic,
    /// Frames entregues por [`RtcSession::send_audio`]. Também habilita
    /// [`RtcSession::take_received`].
    External,
}

#[derive(Debug)]
enum TxClock {
    Synthetic(AudioClock),
    External(ExternalClock),
}

impl TxClock {
    fn next_due(&self) -> Instant {
        match self {
            Self::Synthetic(clock) => clock.next_due(),
            Self::External(clock) => clock.next_due(),
        }
    }

    fn poll(&mut self, now: Instant) -> Option<ScheduledPacket> {
        match self {
            Self::Synthetic(clock) => clock.poll(now),
            Self::External(clock) => clock.poll(now),
        }
    }
}

/// Pacote de áudio recebido, ainda sem saber de quem é.
#[derive(Clone, Debug)]
pub struct ReceivedAudio {
    pub mid: Mid,
    pub seq: u16,
    pub timestamp: u32,
    pub payload: Arc<[u8]>,
    pub arrival: Instant,
}

/// Estado WebRTC sem I/O. Datagramas a enviar ficam em `outbox`.
#[derive(Debug)]
pub struct RtcCore {
    rtc: Rtc,
    local_addr: SocketAddr,
    audio_mid: Mid,
    speaking: bool,
    /// Criado quando a conexão sobe; a partir daí a track nunca fica ociosa.
    clock: Option<TxClock>,
    source: AudioSource,
    ice_down_since: Option<Instant>,
    receivers: HashMap<Mid, MediaRx>,
    timeout: Instant,
    outbox: Vec<Transmit>,
    /// Só preenchido com [`AudioSource::External`].
    inbox: Vec<ReceivedAudio>,
}

impl RtcCore {
    /// Cria o `Rtc` e a oferta que publica a track de áudio.
    pub fn new(
        local_addr: SocketAddr,
        speaking: bool,
        source: AudioSource,
        now: Instant,
    ) -> Result<(Self, SdpOffer, SdpPendingOffer), SessionError> {
        let mut rtc = Rtc::builder()
            .set_rtp_mode(true)
            .set_reordering_size_audio(0)
            .clear_codecs()
            .enable_opus(true, false)
            .build(now);
        let candidate = Candidate::host(local_addr, "udp").map_err(RtcError::from)?;
        rtc.add_local_candidate(candidate);

        let mut api = rtc.sdp_api();
        let audio_mid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let (offer, pending) = api.apply().expect("add_media sempre gera mudança");

        let core = Self {
            rtc,
            local_addr,
            audio_mid,
            speaking,
            clock: None,
            source,
            ice_down_since: None,
            receivers: HashMap::new(),
            timeout: now,
            outbox: Vec::new(),
            inbox: Vec::new(),
        };
        Ok((core, offer, pending))
    }

    pub fn audio_mid(&self) -> Mid {
        self.audio_mid
    }

    pub fn is_connected(&self) -> bool {
        self.clock.is_some()
    }

    pub fn is_alive(&self) -> bool {
        self.rtc.is_alive()
    }

    pub fn take_outbox(&mut self) -> Vec<Transmit> {
        std::mem::take(&mut self.outbox)
    }

    pub fn take_inbox(&mut self) -> Vec<ReceivedAudio> {
        std::mem::take(&mut self.inbox)
    }

    /// Próximo instante em que [`Self::advance`] precisa ser chamado.
    pub fn deadline(&self) -> Instant {
        match &self.clock {
            Some(clock) => self.timeout.min(clock.next_due()),
            None => self.timeout,
        }
    }

    pub fn accept_answer(
        &mut self,
        pending: SdpPendingOffer,
        answer: SdpAnswer,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), SessionError> {
        self.rtc.sdp_api().accept_answer(pending, answer)?;
        self.drain(now, stats)?;
        self.opus_payload_type()
            .map(drop)
            .ok_or(SessionError::OpusNotNegotiated)
    }

    pub fn accept_offer(
        &mut self,
        offer: SdpOffer,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<SdpAnswer, SessionError> {
        let answer = self.rtc.sdp_api().accept_offer(offer)?;
        self.drain(now, stats)?;
        Ok(answer)
    }

    pub fn set_speaking(&mut self, speaking: bool, now: Instant) {
        self.speaking = speaking;
        if let Some(TxClock::Synthetic(clock)) = &mut self.clock {
            clock.set_speaking(now, speaking);
        }
    }

    pub fn handle_datagram(
        &mut self,
        source: SocketAddr,
        data: &[u8],
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), SessionError> {
        let Ok(receive) = Receive::new(Protocol::Udp, source, self.local_addr, data) else {
            return Ok(()); // não é STUN/DTLS/RTP/RTCP
        };
        let input = Input::Receive(now, receive);
        // Um datagrama de terceiros não pode derrubar a sessão.
        if self.rtc.accepts(&input) {
            self.rtc.handle_input(input)?;
            self.drain(now, stats)?;
        }
        Ok(())
    }

    /// Avança timers do `str0m` e envia os pacotes de áudio vencidos.
    pub fn advance(&mut self, now: Instant, stats: &mut SessionStats) -> Result<(), SessionError> {
        if now >= self.timeout {
            self.rtc.handle_input(Input::Timeout(now))?;
            self.drain(now, stats)?;
        }
        while let Some(packet) = self.clock.as_mut().and_then(|c| c.poll(now)) {
            self.write(packet, &OPUS_SILENCE, now, stats)?;
        }
        Ok(())
    }

    /// Envia um frame da engine de áudio. Descartado antes da conexão.
    pub fn send_audio(
        &mut self,
        frame: &EncodedAudioFrame,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), SessionError> {
        let Some(TxClock::External(clock)) = &mut self.clock else {
            return Ok(());
        };
        let packet = clock.frame(now, frame.timestamp, frame.is_dtx);
        self.write(packet, &frame.payload, now, stats)
    }

    fn write(
        &mut self,
        packet: ScheduledPacket,
        payload: &[u8],
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), SessionError> {
        let pt = self
            .opus_payload_type()
            .ok_or(SessionError::OpusNotNegotiated)?;
        let mut api = self.rtc.direct_api();
        let stream = api
            .stream_tx_by_mid(self.audio_mid, None)
            .ok_or(SessionError::OpusNotNegotiated)?;
        stream.write_rtp(
            RtpWrite::new(
                pt,
                packet.seq.into(),
                packet.timestamp,
                packet.wallclock,
                payload,
            )
            .marker(packet.marker),
        );
        stats.tx_packets += 1;
        stats.tx_dtx_packets += u64::from(packet.is_dtx);
        stats.tx_bytes += payload.len() as u64;
        self.drain(now, stats)?;
        // Pacotes RTP só saem da fila do str0m quando o tempo avança.
        self.rtc.handle_input(Input::Timeout(now))?;
        self.drain(now, stats)
    }

    /// Envia RTCP BYE e DTLS close_notify; depois a instância fica inerte.
    pub fn close(&mut self, now: Instant, stats: &mut SessionStats) {
        self.clock = None;
        if let Err(error) = self.rtc.close().map_err(SessionError::from).and_then(|()| {
            self.rtc.handle_input(Input::Timeout(now))?;
            self.drain(now, stats)
        }) {
            tracing::debug!(%error, "encerramento WebRTC incompleto");
        }
        self.clock = None;
        stats.ice_connected = false;
    }

    /// Payload type que o SFU aceitou para Opus 48 kHz nesta mídia.
    fn opus_payload_type(&self) -> Option<Pt> {
        let config = self.rtc.codec_config();
        self.rtc
            .media(self.audio_mid)?
            .remote_pts()
            .iter()
            .copied()
            .find(|pt| {
                config
                    .find(|p| {
                        let spec = p.spec();
                        p.pt() == *pt
                            && spec.codec == Codec::Opus
                            && spec.clock_rate.get() == OPUS_CLOCK_RATE
                    })
                    .is_some()
            })
    }

    fn active_receivers(&self, now: Instant) -> usize {
        self.receivers
            .values()
            .filter(|r| now.saturating_duration_since(r.last_packet) < PEER_ACTIVE_WINDOW)
            .count()
    }

    fn drain(&mut self, now: Instant, stats: &mut SessionStats) -> Result<(), SessionError> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(at) => {
                    self.timeout = at;
                    return Ok(());
                }
                Output::Transmit(transmit) => self.outbox.push(transmit),
                Output::Event(event) => self.handle_event(event, now, stats),
            }
        }
    }

    fn handle_event(&mut self, event: Event, now: Instant, stats: &mut SessionStats) {
        match event {
            Event::Connected => {
                stats.ice_connected = true;
                let base = RandomState::new().hash_one(self.audio_mid) as u32;
                self.clock = Some(match self.source {
                    AudioSource::Synthetic => {
                        TxClock::Synthetic(AudioClock::new(now, base, self.speaking))
                    }
                    AudioSource::External => TxClock::External(ExternalClock::new(now, base)),
                });
            }
            Event::IceConnectionStateChange(state) => {
                tracing::debug!(?state, "estado ICE");
                if state == IceConnectionState::Disconnected {
                    stats.ice_connected = false;
                    self.ice_down_since = Some(now);
                } else if state.is_connected() {
                    // Antes do DTLS a conexão ainda não está utilizável.
                    stats.ice_connected = self.is_connected();
                    self.ice_down_since = None;
                }
            }
            Event::RtpPacket(packet) => {
                let ssrc = packet.header.ssrc;
                let mid = packet.header.ext_vals.mid.or_else(|| {
                    let mut api = self.rtc.direct_api();
                    api.stream_rx(&ssrc).map(|stream| stream.mid())
                });
                let Some(mid) = mid else { return };
                let receiver = self.receivers.entry(mid).or_insert_with(|| MediaRx {
                    tracker: ArrivalTracker::default(),
                    last_packet: now,
                });
                receiver.last_packet = now;
                let arrival = receiver
                    .tracker
                    .observe(*ssrc, *packet.seq_no, packet.time.numer());
                stats.record_arrival(&mid, arrival);
                if self.source == AudioSource::External {
                    self.inbox.push(ReceivedAudio {
                        mid,
                        seq: packet.header.sequence_number,
                        timestamp: packet.header.timestamp,
                        payload: packet.payload,
                        arrival: now,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Resposta do passo HTTP em andamento.
enum Reply {
    Subscribed(Result<SubscribeTracksResponse, ApiError>),
    Renegotiated(Result<(), ApiError>),
    Closed(Result<(), ApiError>),
}

type PendingReply = Pin<Box<dyn Future<Output = Reply> + Send>>;

enum Wake {
    Datagram(io::Result<(usize, SocketAddr)>),
    Timer,
    Reply(Reply),
}

/// O que acordou a sessão; repasse a [`RtcSession::process`].
pub struct SessionWake(Wake);

/// Mudança que interessa a quem conduz a sessão.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Connected,
    /// A sessão não se recupera sozinha: destrua e crie outra.
    NeedsReconnect(String),
    /// A rede caiu; a sessão precisa ser recriada.
    IceDisconnected,
}

pub struct RtcSession {
    core: RtcCore,
    socket: UdpSocket,
    buffer: Vec<u8>,
    client: SfuClient,
    session_id: String,
    queue: NegotiationQueue,
    pending: Option<PendingReply>,
    subscribe_rejections: u32,
    connect_deadline: Instant,
    announced: bool,
}

impl RtcSession {
    /// Abre o socket, cria a sessão no SFU e publica a track local.
    pub async fn connect(
        client: SfuClient,
        muted: bool,
        deafened: bool,
        source: AudioSource,
    ) -> Result<Self, SessionError> {
        let socket = UdpSocket::bind((discover_local_ip()?, 0)).await?;
        let (mut core, offer, pending) =
            RtcCore::new(socket.local_addr()?, !muted, source, Instant::now())?;

        let response = client
            .publish_track(PublishTrackRequest {
                track_name: TRACK_NAME.to_owned(),
                mid: core.audio_mid().to_string(),
                offer: SessionDescription {
                    sdp_type: "offer".to_owned(),
                    sdp: offer.to_sdp_string(),
                },
                muted,
                deafened,
            })
            .await?;
        let answer = SdpAnswer::from_sdp_string(&normalize_candidates(&response.answer.sdp))
            .map_err(|_| SessionError::InvalidSdp("answer"))?;
        let now = Instant::now();
        // Antes da conexão não há pacote nem evento a contabilizar.
        core.accept_answer(pending, answer, now, &mut SessionStats::default())?;

        Ok(Self {
            core,
            socket,
            buffer: vec![0; 2048],
            client,
            session_id: response.session_id,
            queue: NegotiationQueue::default(),
            pending: None,
            subscribe_rejections: 0,
            connect_deadline: now + CONNECT_TIMEOUT,
            announced: false,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_connected(&self) -> bool {
        self.core.is_connected()
    }

    /// Peers cujo áudio (fala ou DTX) chegou há pouco.
    pub fn active_peers(&self) -> usize {
        self.core.active_receivers(Instant::now())
    }

    pub fn set_speaking(&mut self, speaking: bool) {
        self.core.set_speaking(speaking, Instant::now());
    }

    /// Envia um frame da engine. Não deve ser cancelada no meio.
    pub async fn send_audio(
        &mut self,
        frame: &EncodedAudioFrame,
        stats: &mut SessionStats,
    ) -> Result<(), SessionError> {
        let result = self.core.send_audio(frame, Instant::now(), stats);
        self.flush().await;
        result
    }

    /// Áudio recebido desde a última chamada.
    pub fn take_received(&mut self) -> Vec<ReceivedAudio> {
        self.core.take_inbox()
    }

    /// Track remota que chega por `mid`: `(sessão publicadora, nome)`.
    pub fn track_of_mid(&self, mid: &str) -> Option<(&str, &str)> {
        self.queue.track_of_mid(mid)
    }

    pub fn set_remote_tracks(&mut self, tracks: &[RemoteTrackSpec]) {
        self.queue.set_desired(tracks);
        self.start_next_operation(Instant::now());
    }

    pub fn retry_track_now(&mut self, track: &RemoteTrackSpec) {
        self.queue.retry_now(track);
        self.start_next_operation(Instant::now());
    }

    /// Espera o próximo acontecimento. Cancel-safe: não altera a sessão.
    pub async fn wait(&mut self) -> SessionWake {
        let mut deadline = self.core.deadline();
        if self.core.is_connected() {
            deadline = [
                self.queue.next_retry(),
                self.core.ice_down_since.map(|t| t + DISCONNECT_GRACE),
            ]
            .into_iter()
            .flatten()
            .fold(deadline, Instant::min);
        } else {
            deadline = deadline.min(self.connect_deadline);
        }
        let reply = async {
            match &mut self.pending {
                Some(reply) => reply.await,
                None => pending().await,
            }
        };
        SessionWake(tokio::select! {
            received = self.socket.recv_from(&mut self.buffer) => Wake::Datagram(received),
            () = sleep_until(deadline.into()) => Wake::Timer,
            reply = reply => Wake::Reply(reply),
        })
    }

    /// Trata um [`SessionWake`]. Não deve ser cancelada no meio.
    pub async fn process(
        &mut self,
        wake: SessionWake,
        stats: &mut SessionStats,
    ) -> Option<SessionEvent> {
        let now = Instant::now();
        let result = self.process_inner(wake.0, now, stats);
        self.flush().await;
        if let Err(error) = result {
            return Some(SessionEvent::NeedsReconnect(error));
        }
        if !self.core.is_alive() {
            return Some(SessionEvent::NeedsReconnect(
                "o SFU encerrou a sessão".into(),
            ));
        }
        if self.core.is_connected() {
            if !self.announced {
                self.announced = true;
                self.start_next_operation(now);
                return Some(SessionEvent::Connected);
            }
            if self
                .core
                .ice_down_since
                .is_some_and(|since| now >= since + DISCONNECT_GRACE)
            {
                return Some(SessionEvent::IceDisconnected);
            }
        } else if now >= self.connect_deadline {
            return Some(SessionEvent::NeedsReconnect(
                "ICE/DTLS não conectou a tempo".into(),
            ));
        }
        None
    }

    fn process_inner(
        &mut self,
        wake: Wake,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), String> {
        match wake {
            Wake::Timer => {}
            Wake::Datagram(Ok((len, source))) => self
                .core
                .handle_datagram(source, &self.buffer[..len], now, stats)
                .map_err(|e| e.to_string())?,
            // No Windows, um ICMP "port unreachable" vira erro no próximo recv.
            Wake::Datagram(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Wake::Datagram(Err(error)) => return Err(format!("socket UDP: {error}")),
            Wake::Reply(reply) => {
                self.pending = None;
                self.handle_reply(reply, now, stats)?;
            }
        }
        self.core.advance(now, stats).map_err(|e| e.to_string())?;
        self.start_next_operation(now);
        Ok(())
    }

    fn start_next_operation(&mut self, now: Instant) {
        // O SFU só aceita novas tracks depois que o transporte está de pé.
        if !self.core.is_connected() {
            return;
        }
        let Some(operation) = self.queue.next_operation(now) else {
            return;
        };
        let client = self.client.clone();
        let session_id = self.session_id.clone();
        self.pending = Some(match operation {
            Operation::Subscribe(tracks) => Box::pin(async move {
                let request = SubscribeTracksRequest { session_id, tracks };
                Reply::Subscribed(client.subscribe_tracks(request).await)
            }),
            Operation::Close(mids) => Box::pin(async move {
                let request = CloseTracksRequest {
                    session_id,
                    mids,
                    // Sem `force` o SFU exigiria outra troca de SDP, e o Worker
                    // não repassa essa oferta.
                    force: true,
                };
                Reply::Closed(client.close_tracks(request).await)
            }),
        });
    }

    fn handle_reply(
        &mut self,
        reply: Reply,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), String> {
        match reply {
            Reply::Subscribed(Ok(response)) => {
                self.subscribe_rejections = 0;
                for failure in self.queue.apply_subscribe(&response.tracks, now) {
                    tracing::warn!(
                        track = failure.track_name,
                        code = failure.error_code,
                        "SFU recusou a track; nova tentativa agendada"
                    );
                }
                match response.offer {
                    Some(offer) => self.answer_offer(&offer, now, stats)?,
                    None if response.requires_immediate_renegotiation => {
                        return Err("SFU pediu renegociação sem enviar oferta".into());
                    }
                    None => self.queue.finish(),
                }
            }
            Reply::Subscribed(Err(error)) => {
                tracing::warn!(%error, "falha ao inscrever tracks");
                self.queue.fail(now);
                if error.is_rejection() {
                    self.subscribe_rejections += 1;
                    if self.subscribe_rejections >= MAX_SUBSCRIBE_REJECTIONS {
                        return Err(format!("inscrição recusada repetidamente: {error}"));
                    }
                }
            }
            Reply::Renegotiated(Ok(())) => {
                self.queue.finish();
                stats.renegotiations += 1;
            }
            // O SDP local já mudou; sem o aceite do SFU os lados divergem.
            Reply::Renegotiated(Err(error)) => {
                return Err(format!("renegociação recusada: {error}"));
            }
            Reply::Closed(Ok(())) => self.queue.finish(),
            Reply::Closed(Err(error)) => {
                tracing::warn!(%error, "falha ao fechar tracks");
                self.queue.fail(now);
            }
        }
        Ok(())
    }

    fn answer_offer(
        &mut self,
        offer: &SessionDescription,
        now: Instant,
        stats: &mut SessionStats,
    ) -> Result<(), String> {
        let offer = SdpOffer::from_sdp_string(&normalize_candidates(&offer.sdp))
            .map_err(|_| SessionError::InvalidSdp("offer").to_string())?;
        let answer = self
            .core
            .accept_offer(offer, now, stats)
            .map_err(|e| e.to_string())?;
        let request = RenegotiateRequest {
            session_id: self.session_id.clone(),
            answer: SessionDescription {
                sdp_type: "answer".to_owned(),
                sdp: answer.to_sdp_string(),
            },
        };
        let client = self.client.clone();
        self.pending = Some(Box::pin(async move {
            Reply::Renegotiated(renegotiate_with_retry(&client, &request).await)
        }));
        Ok(())
    }

    async fn flush(&mut self) {
        for transmit in self.core.take_outbox() {
            let sent = self
                .socket
                .send_to(&transmit.contents, transmit.destination)
                .await;
            // UDP é melhor-esforço; se a rota caiu de vez, o ICE detecta.
            if let Err(error) = sent {
                tracing::debug!(%error, "datagrama não enviado");
            }
        }
    }

    /// Encerra a sessão, avisando o SFU quando possível.
    pub async fn close(mut self, stats: &mut SessionStats) {
        self.core.close(Instant::now(), stats);
        self.flush().await;
    }
}

/// Insiste enquanto o Worker estiver inacessível, pois a mídia já ativa continua
/// fluindo; desiste se ele responder e recusar.
async fn renegotiate_with_retry(
    client: &SfuClient,
    request: &RenegotiateRequest,
) -> Result<(), ApiError> {
    let mut attempt = 0;
    let mut rejections = 0;
    loop {
        let Err(error) = client.renegotiate(request).await else {
            return Ok(());
        };
        rejections += u32::from(error.is_rejection());
        if rejections >= MAX_RENEGOTIATE_REJECTIONS {
            return Err(error);
        }
        tracing::warn!(%error, "falha ao concluir renegociação; tentando de novo");
        tokio::time::sleep(backoff(attempt)).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Dois `Rtc` em memória com relógio simulado (sem sockets nem espera).
    struct Pair {
        client: RtcCore,
        client_stats: SessionStats,
        remote: Rtc,
        remote_addr: SocketAddr,
        received: Vec<(u64, u32, bool)>,
        now: Instant,
    }

    impl Pair {
        fn new(speaking: bool) -> Self {
            Self::with_answer(speaking, str::to_owned)
        }

        fn with_answer(speaking: bool, rewrite: impl Fn(&str) -> String) -> Self {
            let now = Instant::now();
            let client_addr = "192.0.2.1:5000".parse().unwrap();
            let remote_addr = "192.0.2.2:5000".parse().unwrap();
            let (mut client, offer, pending) =
                RtcCore::new(client_addr, speaking, AudioSource::Synthetic, now).unwrap();
            let mut remote = Rtc::builder().set_rtp_mode(true).build(now);
            remote.add_local_candidate(Candidate::host(remote_addr, "udp").unwrap());

            // Passa pelo texto do SDP, como no fluxo real.
            let offer = SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap();
            let answer = remote.sdp_api().accept_offer(offer).unwrap();
            let answer = SdpAnswer::from_sdp_string(&normalize_candidates(&rewrite(
                &answer.to_sdp_string(),
            )))
            .unwrap();
            let mut client_stats = SessionStats::default();
            client
                .accept_answer(pending, answer, now, &mut client_stats)
                .unwrap();
            Self {
                client,
                client_stats,
                remote,
                remote_addr,
                received: Vec::new(),
                now,
            }
        }

        fn poll_remote(&mut self) {
            loop {
                match self.remote.poll_output().unwrap() {
                    Output::Timeout(_) => return,
                    Output::Transmit(t) => self
                        .client
                        .handle_datagram(
                            self.remote_addr,
                            &t.contents,
                            self.now,
                            &mut self.client_stats,
                        )
                        .unwrap(),
                    Output::Event(Event::RtpPacket(p)) => {
                        assert_eq!(&p.payload[..], OPUS_SILENCE);
                        self.received
                            .push((*p.seq_no, p.header.timestamp, p.header.marker));
                    }
                    Output::Event(_) => {}
                }
            }
        }

        fn step(&mut self) {
            self.now += 5 * MS;
            self.client
                .advance(self.now, &mut self.client_stats)
                .unwrap();
            for t in self.client.take_outbox() {
                let r = Receive::new(Protocol::Udp, t.source, t.destination, &t.contents).unwrap();
                self.remote
                    .handle_input(Input::Receive(self.now, r))
                    .unwrap();
                self.poll_remote();
            }
            self.remote.handle_input(Input::Timeout(self.now)).unwrap();
            self.poll_remote();
        }

        fn run(&mut self, duration: Duration) {
            let end = self.now + duration;
            while self.now < end {
                self.step();
            }
        }

        fn connect(&mut self) {
            for _ in 0..2_000 {
                if self.client.is_connected() && self.remote.is_connected() {
                    return;
                }
                self.step();
            }
            panic!("não conectou");
        }
    }

    #[test]
    fn candidate_extensions_are_normalized() {
        let sdp = "v=0\r\n\
            a=candidate:1 1 udp 2130648831 192.0.2.2 1473 typ host ufrag abc generation 0\r\n\
            a=candidate:2 1 udp 99 192.0.2.3 5 typ srflx generation 0 raddr 192.0.2.4 rport 6\r\n\
            a=end-of-candidates\r\n";
        assert_eq!(
            normalize_candidates(sdp),
            "v=0\r\n\
             a=candidate:1 1 udp 2130648831 192.0.2.2 1473 typ host\r\n\
             a=candidate:2 1 udp 99 192.0.2.3 5 typ srflx raddr 192.0.2.4 rport 6\r\n\
             a=end-of-candidates\r\n"
        );
    }

    /// Mesmo formato de candidato que o SFU da Cloudflare envia.
    #[test]
    fn connects_with_cloudflare_style_candidates() {
        let mut pair = Pair::with_answer(true, |sdp| {
            let ufrag = sdp
                .lines()
                .find_map(|l| l.strip_prefix("a=ice-ufrag:"))
                .unwrap()
                .to_owned();
            sdp.lines()
                .map(|line| match line.split_once(" typ host") {
                    Some((head, _)) => {
                        format!("{head} typ host ufrag {ufrag} generation 0\r\n")
                    }
                    None => format!("{line}\r\n"),
                })
                .collect()
        });
        pair.connect();
    }

    #[test]
    fn muted_session_keeps_the_track_alive_for_ten_minutes() {
        let mut pair = Pair::new(false);
        pair.connect();
        pair.received.clear();
        pair.run(Duration::from_secs(600));

        assert!(
            (1_499..=1_502).contains(&pair.received.len()),
            "{}",
            pair.received.len()
        );
        for w in pair.received.windows(2) {
            assert_eq!(w[1].0, w[0].0 + 1);
            assert_eq!(w[1].1.wrapping_sub(w[0].1), 19_200);
        }
        assert_eq!(
            pair.client_stats.tx_packets,
            pair.client_stats.tx_dtx_packets
        );
        assert!(pair.client_stats.ice_connected);
    }

    #[test]
    fn speech_flows_every_20ms_and_mute_switches_to_dtx() {
        let mut pair = Pair::new(true);
        pair.connect();
        pair.received.clear();
        pair.run(Duration::from_secs(1));
        assert!((49..=52).contains(&pair.received.len()));
        assert!(
            pair.received
                .windows(2)
                .all(|w| w[1].1.wrapping_sub(w[0].1) == 960)
        );

        pair.client.set_speaking(false, pair.now);
        pair.received.clear();
        pair.run(Duration::from_secs(2));
        assert!((4..=6).contains(&pair.received.len()));

        pair.client.set_speaking(true, pair.now);
        pair.received.clear();
        pair.run(100 * MS);
        assert!(pair.received[0].2, "primeiro pacote da fala leva marker");
    }

    #[test]
    fn remote_track_is_received_after_renegotiation() {
        let mut pair = Pair::new(false);
        pair.connect();

        let mut api = pair.remote.sdp_api();
        let mid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let (offer, pending) = api.apply().unwrap();
        let answer = pair
            .client
            .accept_offer(offer, pair.now, &mut pair.client_stats)
            .unwrap();
        pair.remote
            .sdp_api()
            .accept_answer(pending, answer)
            .unwrap();

        let pt = pair.remote.media(mid).unwrap().remote_pts()[0];
        // seq 3 se perde; entre 4 e 5 há 400 ms de silêncio.
        for (seq, ts) in [(1_u64, 0), (2, 960), (4, 2_880), (5, 22_080)] {
            pair.remote
                .direct_api()
                .stream_tx_by_mid(mid, None)
                .unwrap()
                .write_rtp(RtpWrite::new(pt, seq.into(), ts, pair.now, OPUS_SILENCE));
            pair.poll_remote();
            pair.run(20 * MS);
        }
        let stats = &pair.client_stats;
        assert_eq!(stats.rx_by_mid[&*mid.to_string()], 4);
        assert_eq!(
            (stats.seq_gaps, stats.lost_packets, stats.dtx_jumps),
            (1, 1, 1)
        );
    }
}
