//! Socket UDP + `str0m` de uma sessão de tela, comum aos dois lados.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use socket2::{Domain, Socket, Type};
use str0m::format::{Codec, CodecConfig, PayloadParams};
use str0m::media::Mid;
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig, RtcError};
use tokio::net::UdpSocket;
use tokio::time::sleep_until;

use super::{H264Profile, ScreenError};
use crate::discover_local_ip;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// ICE pode voltar sozinho de uma oscilação curta.
const DISCONNECT_GRACE: Duration = Duration::from_secs(5);
/// O padrão do Windows (64 KiB) transborda com a rajada de um quadro-chave.
const SOCKET_BUFFER: usize = 2 * 1024 * 1024;
/// Datagramas tratados por despertar, para não atrasar timers nem envios.
const MAX_BATCH: usize = 128;
/// O pacer do `str0m` libera um pacote por avanço de relógio e pede o seguinte
/// 1 µs depois. Dormir entre eles limitaria o envio a um pacote por tick do timer.
const IMMEDIATE: Duration = Duration::from_micros(2);
const MAX_IMMEDIATE_STEPS: usize = 512;
const STATS_INTERVAL: Duration = Duration::from_millis(500);

pub enum Wake {
    Datagram(io::Result<(usize, SocketAddr)>),
    Timer,
}

pub struct Transport {
    pub rtc: Rtc,
    pub mid: Mid,
    /// Eventos do `str0m` ainda não tratados pelo dono da sessão.
    pub events: Vec<Event>,
    socket: UdpSocket,
    local_addr: SocketAddr,
    buffer: Vec<u8>,
    outbox: Vec<Transmit>,
    timeout: Instant,
    connected: bool,
    connect_deadline: Instant,
    ice_down_since: Option<Instant>,
}

/// Socket e `Rtc` com o candidato local, antes da troca de SDP.
pub fn open(config: RtcConfig) -> Result<(Rtc, UdpSocket), ScreenError> {
    let socket = bind()?;
    let mut rtc = config
        .set_stats_interval(Some(STATS_INTERVAL))
        .build(Instant::now());
    let candidate = Candidate::host(socket.local_addr()?, "udp").map_err(RtcError::from)?;
    rtc.add_local_candidate(candidate);
    Ok((rtc, socket))
}

fn bind() -> Result<UdpSocket, ScreenError> {
    let address = SocketAddr::new(discover_local_ip()?, 0);
    let socket = Socket::new(Domain::for_address(address), Type::DGRAM, None)?;
    // São só um pedido: o sistema pode conceder menos.
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
    socket.bind(&address.into())?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// H.264 em packetization-mode 1 e nível 4.2 (1080p60), do melhor para o pior.
pub fn add_h264(config: &mut CodecConfig, profiles: &[H264Profile]) {
    const PAYLOAD_TYPES: [(u8, u8); 5] =
        [(114, 115), (112, 113), (123, 119), (108, 109), (127, 121)];
    const LEVEL_4_2: u32 = 0x2a;
    for (profile, (pt, rtx)) in profiles.iter().zip(PAYLOAD_TYPES) {
        let id = profile.id_prefix() << 8 | LEVEL_4_2;
        config.add_h264(pt.into(), Some(rtx.into()), true, id);
    }
}

/// Parâmetros H.264 que o outro lado aceitou nesta mídia.
pub fn negotiated_h264(rtc: &Rtc, mid: Mid) -> Vec<PayloadParams> {
    let Some(media) = rtc.media(mid) else {
        return Vec::new();
    };
    rtc.codec_config()
        .params()
        .iter()
        .filter(|p| p.spec().codec == Codec::H264 && media.remote_pts().contains(&p.pt()))
        .copied()
        .collect()
}

impl Transport {
    pub fn new(rtc: Rtc, socket: UdpSocket, mid: Mid) -> io::Result<Self> {
        let now = Instant::now();
        Ok(Self {
            rtc,
            mid,
            events: Vec::new(),
            local_addr: socket.local_addr()?,
            socket,
            buffer: vec![0; 2048],
            outbox: Vec::new(),
            timeout: now,
            connected: false,
            connect_deadline: now + CONNECT_TIMEOUT,
            ice_down_since: None,
        })
    }

    /// ICE e DTLS chegaram a completar.
    pub fn was_connected(&self) -> bool {
        self.connected
    }

    /// Espera um datagrama ou o próximo prazo. Cancel-safe.
    pub async fn wait(&mut self, deadline: Option<Instant>) -> Wake {
        let health = if self.connected {
            self.ice_down_since.map(|t| t + DISCONNECT_GRACE)
        } else {
            Some(self.connect_deadline)
        };
        let at = [deadline, health]
            .into_iter()
            .flatten()
            .fold(self.timeout, Instant::min);
        tokio::select! {
            received = self.socket.recv_from(&mut self.buffer) => Wake::Datagram(received),
            () = sleep_until(at.into()) => Wake::Timer,
        }
    }

    /// Trata o despertar e avança os timers. `Err` pede uma sessão nova.
    pub fn handle(&mut self, wake: Wake, now: Instant) -> Result<(), String> {
        if let Wake::Datagram(mut received) = wake {
            for _ in 0..MAX_BATCH {
                match received {
                    Ok((len, source)) => self.receive(len, source, now)?,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // No Windows, um ICMP "port unreachable" vira erro no próximo recv.
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                    Err(error) => return Err(format!("socket UDP: {error}")),
                }
                received = self.socket.try_recv_from(&mut self.buffer);
            }
        }
        if now >= self.timeout {
            self.advance(now)?;
        }
        self.check_health(now)
    }

    fn receive(&mut self, len: usize, source: SocketAddr, now: Instant) -> Result<(), String> {
        let data = &self.buffer[..len];
        let Ok(receive) = Receive::new(Protocol::Udp, source, self.local_addr, data) else {
            return Ok(()); // não é STUN/DTLS/RTP/RTCP
        };
        let input = Input::Receive(now, receive);
        // Um datagrama de terceiros não pode derrubar a sessão.
        if self.rtc.accepts(&input) {
            self.rtc.handle_input(input).map_err(|e| e.to_string())?;
            self.drain(now)?;
        }
        Ok(())
    }

    /// Processa o que foi escrito no `Rtc`; obrigatório depois de cada mutação.
    pub fn advance(&mut self, now: Instant) -> Result<(), String> {
        self.rtc
            .handle_input(Input::Timeout(now))
            .map_err(|e| e.to_string())?;
        self.drain(now)
    }

    fn drain(&mut self, now: Instant) -> Result<(), String> {
        let mut steps = 0;
        let mut clock = now;
        loop {
            match self.rtc.poll_output().map_err(|e| e.to_string())? {
                Output::Timeout(at) if at <= clock + IMMEDIATE && steps < MAX_IMMEDIATE_STEPS => {
                    steps += 1;
                    clock = clock.max(at);
                    self.rtc
                        .handle_input(Input::Timeout(clock))
                        .map_err(|e| e.to_string())?;
                }
                Output::Timeout(at) => {
                    self.timeout = at;
                    return Ok(());
                }
                Output::Transmit(transmit) => self.outbox.push(transmit),
                Output::Event(event) => {
                    match &event {
                        Event::Connected => self.connected = true,
                        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                            self.ice_down_since = Some(now);
                        }
                        Event::IceConnectionStateChange(state) if state.is_connected() => {
                            self.ice_down_since = None;
                        }
                        _ => {}
                    }
                    self.events.push(event);
                }
            }
        }
    }

    fn check_health(&self, now: Instant) -> Result<(), String> {
        if !self.rtc.is_alive() {
            return Err("o SFU encerrou a sessão".into());
        }
        if !self.connected && now >= self.connect_deadline {
            return Err("ICE/DTLS não conectou a tempo".into());
        }
        if self
            .ice_down_since
            .is_some_and(|since| now >= since + DISCONNECT_GRACE)
        {
            return Err("ICE desconectado".into());
        }
        Ok(())
    }

    pub async fn flush(&mut self) {
        for transmit in self.outbox.drain(..) {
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

    /// Envia RTCP BYE e DTLS close_notify.
    pub async fn close(mut self) {
        let result = self.rtc.close().map_err(|e| e.to_string());
        if let Err(error) = result.and_then(|()| self.advance(Instant::now())) {
            tracing::debug!(error, "encerramento WebRTC incompleto");
        }
        self.flush().await;
    }
}
