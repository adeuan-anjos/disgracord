//! Liga o microfone, o mixer e os atalhos à sessão de voz.
//!
//! Uma única thread conduz o áudio. Fora de chamada ela dorme em um evento do
//! Windows, sem dispositivo aberto; os streams só existem durante uma chamada,
//! um teste de microfone ou o tempo de tocar um bip.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use disgracord_audio::capture::{CaptureConfig, CapturePipeline};
use disgracord_audio::chimes::Chime;
use disgracord_audio::controls::VoiceControls;
use disgracord_audio::dsp::rms;
use disgracord_audio::hotkeys::{Backend, Binding, HotkeyConfig, HotkeyEvent, HotkeyListener};
use disgracord_audio::mixer::{Mixer, ParticipantId};
use disgracord_audio::platform::{Event, ProAudioThread};
use disgracord_audio::wasapi_io::{
    AudioStream, DeviceSelector, Direction, StreamEvent, list_devices,
};
use disgracord_audio::{BLOCK_SAMPLES, FRAME_SAMPLES};
use disgracord_net::{EncodedAudioFrame, IncomingRtp};
use disgracord_protocol::ipc::{
    AudioDevice, AudioDeviceList, HotkeySettings, PeerDiagnostics, UserSettings,
};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use tokio::sync::mpsc;

const BLOCK_DURATION: Duration = Duration::from_millis(10);
const RING_SAMPLES: usize = FRAME_SAMPLES * 10;
/// Folga entre a mixagem e a thread de saída.
const RENDER_LEAD_SAMPLES: usize = BLOCK_SAMPLES;
/// Rede de segurança: com stream aberto, o áudio acorda a thread antes disso.
const ACTIVE_WAIT: Duration = Duration::from_millis(50);
const IDLE_WAIT: Duration = Duration::from_secs(24 * 3600);
/// Mantém a saída aberta após um bip: abrir o dispositivo já leva dezenas de ms.
const CHIME_TAIL: Duration = Duration::from_millis(1_500);
const REOPEN_DELAY: Duration = Duration::from_secs(5);
const LEVEL_INTERVAL: Duration = Duration::from_millis(66);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// O próprio microfone, durante o teste.
const SELF_ID: ParticipantId = 0;

/// Outro participante da chamada e como ouvi-lo.
#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub user_id: String,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSettings {
    pub input: Option<String>,
    pub output: Option<String>,
    pub denoise: bool,
    pub gain: f32,
    pub vad_threshold: f32,
}

impl From<&UserSettings> for AudioSettings {
    fn from(s: &UserSettings) -> Self {
        Self {
            input: s.input_device.clone(),
            output: s.output_device.clone(),
            denoise: s.noise_suppression,
            gain: s.input_gain,
            vad_threshold: s.vad_threshold,
        }
    }
}

/// De onde vem o microfone e para onde vai o som.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioBackend {
    Wasapi,
    /// Microfone em silêncio e saída descartada, no ritmo de um dispositivo.
    /// Nenhum som toca: é o que os testes usam.
    Null,
}

enum EngineCommand {
    /// Destino dos frames codificados; `None` sem conta conectada.
    Network(Option<mpsc::Sender<EncodedAudioFrame>>),
    InVoice(bool),
    MicTest(bool),
    Settings(AudioSettings),
    Peers(Vec<Peer>),
    Chime(Chime),
    Rtp(IncomingRtp),
    Stop,
}

/// Avisos da voz para a aplicação.
#[derive(Debug)]
pub enum VoiceEvent {
    /// Um atalho mudou mute ou deafen.
    ControlsChanged,
    Levels {
        own_level: f32,
        own_speaking: bool,
        /// Quem está na chamada e se está falando.
        peers: Vec<(String, bool)>,
    },
    PeerStats(Vec<PeerDiagnostics>),
    Stream {
        input: bool,
        event: StreamEvent,
    },
}

/// Acesso à engine a partir de qualquer thread.
#[derive(Clone)]
pub struct EngineHandle {
    commands: Sender<EngineCommand>,
    wake: Arc<Event>,
    monitored: Arc<AtomicBool>,
    peer_levels: Arc<Mutex<HashMap<String, f32>>>,
    pub controls: Arc<VoiceControls>,
}

impl EngineHandle {
    fn send(&self, command: EngineCommand) {
        let _ = self.commands.send(command);
        self.wake.signal();
    }

    pub fn set_network(&self, frames: Option<mpsc::Sender<EncodedAudioFrame>>) {
        self.send(EngineCommand::Network(frames));
    }

    pub fn set_in_voice(&self, in_voice: bool) {
        self.send(EngineCommand::InVoice(in_voice));
    }

    pub fn set_mic_test(&self, enabled: bool) {
        self.send(EngineCommand::MicTest(enabled));
    }

    pub fn set_settings(&self, settings: AudioSettings) {
        self.send(EngineCommand::Settings(settings));
    }

    pub fn set_peers(&self, peers: Vec<Peer>) {
        self.send(EngineCommand::Peers(peers));
    }

    pub fn play(&self, chime: Chime) {
        self.send(EngineCommand::Chime(chime));
    }

    /// Níveis e estatísticas só são calculados com alguém para vê-los.
    pub fn set_monitored(&self, monitored: bool) {
        self.monitored.store(monitored, Ordering::Release);
    }

    /// Nível RMS da voz de um participante (`0.0..=1.0`) no último
    /// [`VoiceEvent::Levels`]; zero se ele está em silêncio ou silenciado.
    pub fn peer_level(&self, user_id: &str) -> f32 {
        self.peer_levels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(user_id)
            .copied()
            .unwrap_or(0.0)
    }

    /// Não acorda a thread: a saída de áudio já faz isso a cada 10 ms.
    pub fn push_rtp(&self, packet: IncomingRtp) {
        let _ = self.commands.send(EngineCommand::Rtp(packet));
    }

    pub fn toggle_mute(&self) {
        let muted = self.controls.toggle_mute();
        self.play(if muted { Chime::Mute } else { Chime::Unmute });
    }

    pub fn toggle_deafen(&self) {
        let deafened = self.controls.toggle_deafen();
        self.play(if deafened {
            Chime::Deafen
        } else {
            Chime::Undeafen
        });
    }
}

/// Thread de áudio. Encerra no `Drop`.
pub struct AudioEngine {
    handle: EngineHandle,
    thread: Option<JoinHandle<()>>,
}

impl AudioEngine {
    pub fn start(
        backend: AudioBackend,
        settings: AudioSettings,
        events: mpsc::UnboundedSender<VoiceEvent>,
    ) -> anyhow::Result<Self> {
        let (commands, receiver) = channel();
        let handle = EngineHandle {
            commands,
            wake: Arc::new(Event::new()?),
            monitored: Arc::default(),
            peer_levels: Arc::default(),
            controls: Arc::new(VoiceControls::new()),
        };
        let engine = Engine {
            backend,
            commands: receiver,
            wake: Arc::clone(&handle.wake),
            monitored: Arc::clone(&handle.monitored),
            peer_levels: Arc::clone(&handle.peer_levels),
            controls: Arc::clone(&handle.controls),
            events,
            settings,
            network: None,
            in_voice: false,
            mic_test: false,
            chime_until: None,
            mixer: Mixer::new(),
            peers: HashMap::new(),
            next_peer_id: SELF_ID + 1,
            input: None,
            output: None,
            reopen_at: None,
            pipeline: None,
            timestamp_base: 0,
            last_timestamp: 0,
            loopback_seq: 0,
            started: Instant::now(),
            peak_level: 0.0,
            next_levels: Instant::now(),
            next_stats: Instant::now(),
        };
        let thread = thread::Builder::new()
            .name("audio-engine".into())
            .spawn(move || engine.run())?;
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> &EngineHandle {
        &self.handle
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.handle.send(EngineCommand::Stop);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("a engine de áudio terminou com panic");
        }
    }
}

struct InputStream {
    ring: HeapCons<f32>,
    events: Receiver<StreamEvent>,
    /// Fecha o dispositivo no `Drop`.
    _stream: Box<dyn Any + Send>,
}

struct OutputStream {
    ring: HeapProd<f32>,
    events: Receiver<StreamEvent>,
    /// Fecha o dispositivo no `Drop`.
    _stream: Box<dyn Any + Send>,
}

fn selector(id: Option<&String>) -> DeviceSelector {
    id.cloned()
        .map_or(DeviceSelector::Default, DeviceSelector::Id)
}

/// Faz o papel de um dispositivo. Encerra no `Drop`.
struct NullStream {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl NullStream {
    /// Chama `transfer` uma vez por bloco e acorda a engine, como o WASAPI.
    fn start(
        wake: &Arc<Event>,
        mut transfer: impl FnMut() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = channel();
        let wake = Arc::clone(wake);
        let thread = thread::Builder::new()
            .name("null-audio".into())
            .spawn(move || {
                let mut next = Instant::now();
                // Só um prazo vencido continua o laço; o relógio absoluto
                // compensa a espera imprecisa do Windows.
                while stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
                    == Err(RecvTimeoutError::Timeout)
                {
                    transfer();
                    wake.signal();
                    next += BLOCK_DURATION;
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for NullStream {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl InputStream {
    fn open(
        backend: AudioBackend,
        device: Option<&String>,
        wake: &Arc<Event>,
    ) -> std::io::Result<Self> {
        let (mut producer, ring) = HeapRb::new(RING_SAMPLES).split();
        let (tx, events) = channel();
        let stream: Box<dyn Any + Send> = match backend {
            AudioBackend::Wasapi => Box::new(AudioStream::capture(
                selector(device),
                producer,
                Arc::clone(wake),
                tx,
            )?),
            AudioBackend::Null => Box::new(NullStream::start(wake, move || {
                producer.push_slice(&[0.0; BLOCK_SAMPLES]);
            })?),
        };
        Ok(Self {
            ring,
            events,
            _stream: stream,
        })
    }
}

impl OutputStream {
    fn open(
        backend: AudioBackend,
        device: Option<&String>,
        wake: &Arc<Event>,
    ) -> std::io::Result<Self> {
        let (ring, mut consumer) = HeapRb::new(RING_SAMPLES).split();
        let (tx, events) = channel();
        let stream: Box<dyn Any + Send> = match backend {
            AudioBackend::Wasapi => Box::new(AudioStream::render(
                selector(device),
                consumer,
                Arc::clone(wake),
                tx,
            )?),
            AudioBackend::Null => Box::new(NullStream::start(wake, move || {
                consumer.skip(BLOCK_SAMPLES);
            })?),
        };
        Ok(Self {
            ring,
            events,
            _stream: stream,
        })
    }
}

struct Engine {
    backend: AudioBackend,
    commands: Receiver<EngineCommand>,
    wake: Arc<Event>,
    monitored: Arc<AtomicBool>,
    peer_levels: Arc<Mutex<HashMap<String, f32>>>,
    controls: Arc<VoiceControls>,
    events: mpsc::UnboundedSender<VoiceEvent>,
    settings: AudioSettings,
    network: Option<mpsc::Sender<EncodedAudioFrame>>,
    in_voice: bool,
    mic_test: bool,
    chime_until: Option<Instant>,
    mixer: Mixer,
    peers: HashMap<String, ParticipantId>,
    next_peer_id: ParticipantId,
    input: Option<InputStream>,
    output: Option<OutputStream>,
    /// Espera depois de não conseguir nem criar a thread de um stream.
    reopen_at: Option<Instant>,
    pipeline: Option<CapturePipeline>,
    /// Um pipeline novo recomeça do zero; isto continua a linha do tempo.
    timestamp_base: u32,
    last_timestamp: u32,
    loopback_seq: u16,
    started: Instant,
    peak_level: f32,
    next_levels: Instant,
    next_stats: Instant,
}

impl Engine {
    fn run(mut self) {
        let mut priority = None;
        loop {
            let active = self.input.is_some() || self.output.is_some();
            let wanted = self.wants_input() || self.wants_output();
            self.wake.wait(if active || wanted {
                ACTIVE_WAIT
            } else {
                IDLE_WAIT
            });
            loop {
                match self.commands.try_recv() {
                    Ok(EngineCommand::Stop) | Err(TryRecvError::Disconnected) => return,
                    Ok(command) => self.handle(command),
                    Err(TryRecvError::Empty) => break,
                }
            }
            self.reconcile_streams();
            if self.input.is_none() && self.output.is_none() {
                priority = None;
                continue;
            }
            if priority.is_none() {
                priority = ProAudioThread::enter()
                    .inspect_err(|error| tracing::debug!(%error, "sem prioridade Pro Audio"))
                    .ok();
            }
            self.mixer.set_deafened(self.controls.deafened());
            self.process_microphone();
            self.refill_output();
            self.forward_stream_events();
            self.report();
        }
    }

    fn wants_input(&self) -> bool {
        self.in_voice || self.mic_test
    }

    fn wants_output(&self) -> bool {
        self.wants_input() || self.chime_until.is_some_and(|t| Instant::now() < t)
    }

    fn handle(&mut self, command: EngineCommand) {
        match command {
            EngineCommand::Network(network) => self.network = network,
            EngineCommand::InVoice(in_voice) => self.in_voice = in_voice,
            EngineCommand::MicTest(enabled) => {
                self.mic_test = enabled;
                self.mixer.remove_participant(SELF_ID);
                if enabled && let Err(error) = self.mixer.add_participant(SELF_ID) {
                    tracing::error!(%error, "sem decoder para o teste de microfone");
                }
            }
            EngineCommand::Settings(settings) => self.apply_settings(settings),
            EngineCommand::Peers(peers) => self.set_peers(peers),
            EngineCommand::Chime(chime) => {
                self.mixer.play_chime(chime);
                self.chime_until = Some(Instant::now() + CHIME_TAIL);
            }
            EngineCommand::Rtp(packet) => {
                if let Some(id) = self.peers.get(&packet.user_id) {
                    let arrival = packet.arrival.saturating_duration_since(self.started);
                    self.mixer.push_packet(
                        *id,
                        packet.seq,
                        packet.timestamp,
                        &packet.payload,
                        arrival.as_micros() as u64,
                    );
                }
            }
            EngineCommand::Stop => {}
        }
    }

    fn apply_settings(&mut self, settings: AudioSettings) {
        if settings.input != self.settings.input {
            self.input = None;
        }
        if settings.output != self.settings.output {
            self.output = None;
        }
        // O pipeline não permite trocar o limiar em uso.
        if settings.vad_threshold != self.settings.vad_threshold {
            self.pipeline = None;
        }
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.set_gain(settings.gain);
            pipeline.set_denoise(settings.denoise);
        }
        self.settings = settings;
        self.reopen_at = None;
    }

    fn set_peers(&mut self, peers: Vec<Peer>) {
        let mixer = &mut self.mixer;
        self.peers.retain(|user_id, id| {
            let stays = peers.iter().any(|p| p.user_id == *user_id);
            if !stays {
                mixer.remove_participant(*id);
            }
            stays
        });
        for peer in peers {
            let id = *self.peers.entry(peer.user_id).or_insert_with(|| {
                let id = self.next_peer_id;
                self.next_peer_id += 1;
                id
            });
            if let Err(error) = mixer.add_participant(id) {
                tracing::error!(%error, "sem decoder para o participante");
            }
            mixer.set_volume(id, peer.volume);
            mixer.set_local_mute(id, peer.muted);
        }
    }

    /// Abre e fecha dispositivos conforme o que está em uso.
    fn reconcile_streams(&mut self) {
        if !self.wants_input() {
            self.input = None;
            self.pipeline = None;
        }
        if !self.wants_output() {
            self.output = None;
            self.chime_until = None;
        }
        if self.reopen_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.reopen_at = None;
        let mut failure = None;
        if self.wants_input() && self.input.is_none() {
            match InputStream::open(self.backend, self.settings.input.as_ref(), &self.wake) {
                Ok(stream) => self.input = Some(stream),
                Err(error) => failure = Some(error),
            }
        }
        if self.wants_output() && self.output.is_none() {
            match OutputStream::open(self.backend, self.settings.output.as_ref(), &self.wake) {
                Ok(stream) => self.output = Some(stream),
                Err(error) => failure = Some(error),
            }
        }
        if let Some(error) = failure {
            tracing::error!(%error, "não foi possível criar a thread de áudio");
            self.reopen_at = Some(Instant::now() + REOPEN_DELAY);
        }
    }

    fn ensure_pipeline(&mut self) -> bool {
        if self.pipeline.is_some() {
            return true;
        }
        let config = CaptureConfig {
            gain: self.settings.gain,
            denoise: self.settings.denoise,
            vad_threshold: self.settings.vad_threshold,
            ..CaptureConfig::default()
        };
        match CapturePipeline::new(config) {
            Ok(pipeline) => {
                self.pipeline = Some(pipeline);
                self.timestamp_base = self.last_timestamp.wrapping_add(FRAME_SAMPLES as u32);
                true
            }
            Err(error) => {
                tracing::error!(%error, "encoder Opus indisponível");
                false
            }
        }
    }

    fn process_microphone(&mut self) {
        if self.input.is_none() || !self.ensure_pipeline() {
            return;
        }
        let (Some(input), Some(pipeline)) = (&mut self.input, &mut self.pipeline) else {
            return;
        };
        while input.ring.occupied_len() >= BLOCK_SAMPLES {
            let mut block = [0.0; BLOCK_SAMPLES];
            input.ring.pop_slice(&mut block);
            // No teste a pessoa se ouve mesmo mutada, e a sala não a ouve.
            let transmit = self.mic_test || self.controls.may_transmit();
            if transmit {
                let level = (rms(&block) * self.settings.gain).min(1.0);
                self.peak_level = self.peak_level.max(level);
            }

            let was_open = pipeline.gate_open();
            let mut frames = Vec::new();
            let result = pipeline.process_block(&block, None, transmit, |frame| {
                frames.push((frame.payload.to_vec(), frame.timestamp_offset()));
            });
            if let Err(error) = result {
                tracing::warn!(%error, "falha ao codificar o microfone");
            }
            let is_dtx = !was_open && !pipeline.gate_open();
            for (payload, offset) in frames {
                let timestamp = self.timestamp_base.wrapping_add(offset);
                self.last_timestamp = timestamp;
                if self.mic_test {
                    let now = self.started.elapsed().as_micros() as u64;
                    self.mixer
                        .push_packet(SELF_ID, self.loopback_seq, timestamp, &payload, now);
                    self.loopback_seq = self.loopback_seq.wrapping_add(1);
                } else if let Some(network) = &self.network {
                    // Fila cheia: áudio atrasado não serve, então é descartado.
                    let _ = network.try_send(EncodedAudioFrame {
                        payload,
                        timestamp,
                        is_dtx,
                    });
                }
            }
        }
    }

    fn refill_output(&mut self) {
        let Some(output) = &mut self.output else {
            return;
        };
        while output.ring.occupied_len() < RENDER_LEAD_SAMPLES {
            let mut frame = [0.0; FRAME_SAMPLES];
            self.mixer.mix(&mut frame);
            output.ring.push_slice(&frame);
        }
    }

    fn forward_stream_events(&self) {
        let inputs = self.input.iter().flat_map(|s| s.events.try_iter());
        let outputs = self.output.iter().flat_map(|s| s.events.try_iter());
        let all = inputs
            .map(|event| (true, event))
            .chain(outputs.map(|event| (false, event)));
        for (input, event) in all {
            let _ = self.events.send(VoiceEvent::Stream { input, event });
        }
    }

    fn report(&mut self) {
        if !self.monitored.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if now >= self.next_levels {
            self.next_levels = now + LEVEL_INTERVAL;
            let own_speaking = self.pipeline.as_ref().is_some_and(|p| p.gate_open());
            {
                let mut levels = self
                    .peer_levels
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                levels.retain(|user_id, _| self.peers.contains_key(user_id));
                for (user_id, id) in &self.peers {
                    let level = self.mixer.peer_level(*id);
                    match levels.get_mut(user_id) {
                        Some(current) => *current = level,
                        None => {
                            levels.insert(user_id.clone(), level);
                        }
                    }
                }
            }
            let playing = |id| self.mixer.jitter(id).is_some_and(|j| j.is_playing());
            let _ = self.events.send(VoiceEvent::Levels {
                own_level: std::mem::take(&mut self.peak_level),
                own_speaking,
                peers: self
                    .peers
                    .iter()
                    .map(|(user_id, id)| (user_id.clone(), playing(*id)))
                    .collect(),
            });
        }
        if now >= self.next_stats {
            self.next_stats = now + STATS_INTERVAL;
            let stats = self.peers.iter().filter_map(|(user_id, id)| {
                let s = self.mixer.stats(*id)?;
                Some(PeerDiagnostics {
                    user_id: user_id.clone(),
                    jitter_ms: s.jitter_ms,
                    buffer_ms: s.buffer_depth_ms,
                    packets_received: s.packets_received,
                    packets_lost: s.packets_lost,
                    fec_recovered: s.fec_recovered,
                    underruns: s.underruns,
                })
            });
            let _ = self.events.send(VoiceEvent::PeerStats(stats.collect()));
        }
    }
}

/// Atalhos globais ativos. Soltar o valor os desregistra.
pub struct Hotkeys {
    // O listener vai primeiro: é ele que encerra o canal lido pela thread.
    _listener: HotkeyListener,
}

impl Hotkeys {
    /// `None` se nenhum atalho está definido. Mantenha no máximo um ativo.
    pub fn start(
        settings: &HotkeySettings,
        engine: &EngineHandle,
        events: mpsc::UnboundedSender<VoiceEvent>,
    ) -> anyhow::Result<Option<Self>> {
        let config = hotkey_config(settings)?;
        let bindings = [
            config.toggle_mute,
            config.toggle_deafen,
            config.push_to_talk,
        ];
        if bindings.iter().all(Option::is_none) {
            return Ok(None);
        }
        let (tx, keys) = channel();
        let listener = HotkeyListener::start(config, tx)?;
        let engine = engine.clone();
        thread::Builder::new()
            .name("hotkey-actions".into())
            .spawn(move || {
                // Age aqui, sem passar pela aplicação: o PTT não pode atrasar.
                for key in keys {
                    match key {
                        HotkeyEvent::ToggleMute => engine.toggle_mute(),
                        HotkeyEvent::ToggleDeafen => engine.toggle_deafen(),
                        HotkeyEvent::PushToTalk(held) => {
                            engine.controls.set_push_to_talk_held(held);
                            continue;
                        }
                    }
                    let _ = events.send(VoiceEvent::ControlsChanged);
                }
            })?;
        Ok(Some(Self {
            _listener: listener,
        }))
    }
}

/// Traduz os textos da configuração, com erro que diz qual está errado.
fn hotkey_config(settings: &HotkeySettings) -> anyhow::Result<HotkeyConfig> {
    let parse = |text: &Option<String>| -> anyhow::Result<Option<Binding>> {
        Ok(text
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(str::parse)
            .transpose()?)
    };
    Ok(HotkeyConfig {
        toggle_mute: parse(&settings.mute)?,
        toggle_deafen: parse(&settings.deafen)?,
        push_to_talk: parse(&settings.ptt)?,
        backend: if settings.use_register_hotkey_fallback {
            Backend::RegisterHotKey
        } else {
            Backend::RawInput
        },
    })
}

/// Lista os dispositivos no formato do IPC. Bloqueia por alguns milissegundos.
pub fn device_list() -> anyhow::Result<AudioDeviceList> {
    let mut list = AudioDeviceList::default();
    for device in list_devices()? {
        let target = match device.direction {
            Direction::Input => &mut list.inputs,
            Direction::Output => &mut list.outputs,
        };
        target.push(AudioDevice {
            id: device.id,
            name: device.name,
            is_default: device.is_default,
            is_likely_bluetooth_handsfree: device.is_likely_bluetooth_handsfree,
        });
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_settings_are_translated() {
        let mut settings = HotkeySettings {
            mute: Some("Ctrl+Shift+M".into()),
            ptt: Some("  ".into()),
            use_register_hotkey_fallback: true,
            ..HotkeySettings::default()
        };
        let config = hotkey_config(&settings).unwrap();
        assert_eq!(config.toggle_mute, Some("Ctrl+Shift+M".parse().unwrap()));
        assert_eq!((config.toggle_deafen, config.push_to_talk), (None, None));
        assert_eq!(config.backend, Backend::RegisterHotKey);
        settings.deafen = Some("Foo".into());
        assert!(
            hotkey_config(&settings)
                .unwrap_err()
                .to_string()
                .contains("Foo")
        );
    }

    #[test]
    fn idle_engine_opens_nothing_and_stops() {
        let (tx, mut events) = mpsc::unbounded_channel();
        let engine =
            AudioEngine::start(AudioBackend::Null, (&UserSettings::default()).into(), tx).unwrap();
        engine.handle().set_monitored(true);
        engine.handle().set_peers(vec![Peer {
            user_id: "u".into(),
            volume: 1.0,
            muted: false,
        }]);
        thread::sleep(Duration::from_millis(200));
        assert!(events.try_recv().is_err());
        drop(engine);
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }
}
