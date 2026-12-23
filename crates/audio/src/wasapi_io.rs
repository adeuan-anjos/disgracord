//! Captura e saída WASAPI em modo compartilhado, dirigidas por evento.
//!
//! Cada stream tem uma thread própria que troca amostras mono `f32` a 48 kHz
//! por um ring buffer lock-free. O Windows converte de e para o formato do
//! dispositivo. Quando ele some ou o padrão muda, a thread reabre sozinha.
//!
//! Só o papel `eConsole` é usado: `eCommunications` faria o Windows abaixar o
//! volume do jogo durante a chamada.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ringbuf::traits::{Consumer, Producer};
use ringbuf::{HeapCons, HeapProd};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_EnumeratorName, PKEY_Device_FriendlyName,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND, ERROR_TIMEOUT, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    eConsole, eRender,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{Error, HSTRING, PCWSTR, PWSTR, Result, implement};

use crate::SAMPLE_RATE;
use crate::platform::{ComApartment, Event, ProAudioThread, wait_any};

/// Buffer pedido ao WASAPI, em unidades de 100 ns (20 ms).
const BUFFER_DURATION: i64 = 200_000;
/// Sem evento por este tempo o driver travou: reabre.
const STALL_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_MIN: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(2);
/// Maior bloco tratado de uma vez; pacotes maiores são divididos.
const SCRATCH_SAMPLES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

impl Direction {
    fn flow(self) -> EDataFlow {
        match self {
            Self::Input => eCapture,
            Self::Output => eRender,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub direction: Direction,
    pub is_default: bool,
    /// Usar este microfone provavelmente derruba o fone para qualidade de
    /// telefone, inclusive no jogo.
    pub is_likely_bluetooth_handsfree: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DeviceSelector {
    /// Segue o dispositivo padrão do Windows, mesmo se ele mudar.
    #[default]
    Default,
    /// ID de [`DeviceInfo::id`]. Usa o padrão enquanto ele estiver ausente.
    Id(String),
}

/// Mudanças de estado de um stream, na ordem em que acontecem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Started {
        device: String,
        /// O dispositivo escolhido está ausente e o padrão assumiu.
        fallback: bool,
    },
    /// O stream caiu e será reaberto.
    Interrupted { reason: String },
    /// Não há dispositivo utilizável; reabre quando surgir um.
    NoDevice,
    /// Acesso ao microfone negado nas configurações de privacidade do Windows.
    /// Não há novas tentativas até [`AudioStream::retry`].
    PermissionDenied,
}

impl StreamEvent {
    /// Texto para a interface.
    pub fn message(&self) -> String {
        match self {
            Self::Started {
                device,
                fallback: false,
            } => format!("Usando {device}"),
            Self::Started {
                device,
                fallback: true,
            } => format!("Dispositivo escolhido indisponível; usando {device}"),
            Self::Interrupted { reason } => format!("Áudio interrompido ({reason}); reconectando"),
            Self::NoDevice => "Nenhum dispositivo de áudio disponível".into(),
            Self::PermissionDenied => "O Windows bloqueou o microfone. Libere em Configurações → \
                 Privacidade e segurança → Microfone."
                .into(),
        }
    }
}

/// Um microfone Bluetooth só existe no perfil HFP/HSP.
fn is_bluetooth_handsfree(direction: Direction, name: &str, enumerator: &str) -> bool {
    let enumerator = enumerator.to_ascii_uppercase();
    let name = name.to_lowercase();
    let handsfree_name = ["hands-free", "handsfree", "hfp", "viva-voz", "viva voz"]
        .iter()
        .any(|hint| name.contains(hint));
    enumerator.starts_with("BTHHFENUM")
        || handsfree_name
        || (direction == Direction::Input && enumerator.starts_with("BTH"))
}

/// Lista os dispositivos ativos de entrada e saída.
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let _com = ComApartment::enter()?;
    let enumerator = device_enumerator()?;
    let mut devices = Vec::new();
    for direction in [Direction::Input, Direction::Output] {
        let default_id = default_device(&enumerator, direction)
            .and_then(|d| device_id(&d))
            .ok();
        // SAFETY: chamadas COM sobre interfaces válidas neste apartment.
        let (collection, count) = unsafe {
            let c = enumerator.EnumAudioEndpoints(direction.flow(), DEVICE_STATE_ACTIVE)?;
            let count = c.GetCount()?;
            (c, count)
        };
        for index in 0..count {
            // SAFETY: `index` está dentro da coleção.
            let info = unsafe { collection.Item(index) }
                .and_then(|device| describe(&device, direction, default_id.as_deref()));
            match info {
                Ok(info) => devices.push(info),
                // Pode ter sido removido durante a listagem.
                Err(error) => tracing::debug!(%error, index, "dispositivo ignorado"),
            }
        }
    }
    Ok(devices)
}

fn describe(
    device: &IMMDevice,
    direction: Direction,
    default_id: Option<&str>,
) -> Result<DeviceInfo> {
    let id = device_id(device)?;
    // SAFETY: interface válida; leitura apenas.
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let name = read_string(&store, &PKEY_Device_FriendlyName)?;
    let enumerator = read_string(&store, &PKEY_Device_EnumeratorName).unwrap_or_default();
    Ok(DeviceInfo {
        is_default: default_id == Some(id.as_str()),
        is_likely_bluetooth_handsfree: is_bluetooth_handsfree(direction, &name, &enumerator),
        id,
        name,
        direction,
    })
}

fn device_enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: quem chama mantém um `ComApartment` ativo.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn default_device(enumerator: &IMMDeviceEnumerator, direction: Direction) -> Result<IMMDevice> {
    // SAFETY: interface válida.
    unsafe { enumerator.GetDefaultAudioEndpoint(direction.flow(), eConsole) }
}

fn device_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: `GetId` transfere a posse da string.
    unsafe { Ok(take_string(device.GetId()?)) }
}

fn read_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Result<String> {
    // SAFETY: `PropVariantToStringAlloc` transfere a posse da string.
    unsafe {
        let value = store.GetValue(key)?;
        Ok(take_string(PropVariantToStringAlloc(&value)?))
    }
}

/// # Safety
/// `text` deve ser uma string terminada em zero alocada com `CoTaskMemAlloc`.
unsafe fn take_string(text: PWSTR) -> String {
    // SAFETY: garantido por quem chama.
    unsafe {
        let owned = String::from_utf16_lossy(text.as_wide());
        CoTaskMemFree(Some(text.as_ptr().cast()));
        owned
    }
}

/// Sinaliza `changed` quando os dispositivos mudam.
///
/// Os callbacks rodam numa thread do sistema e não podem bloquear.
#[implement(IMMNotificationClient)]
struct DeviceWatcher {
    direction: Direction,
    changed: Arc<Event>,
}

impl IMMNotificationClient_Impl for DeviceWatcher_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        self.changed.signal();
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        self.changed.signal();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        self.changed.signal();
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        if flow == self.direction.flow() && role == eConsole {
            self.changed.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// Registro do [`DeviceWatcher`], removido no `Drop`.
struct Watch<'a> {
    enumerator: &'a IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl<'a> Watch<'a> {
    fn new(
        enumerator: &'a IMMDeviceEnumerator,
        direction: Direction,
        changed: Arc<Event>,
    ) -> Result<Self> {
        let client: IMMNotificationClient = DeviceWatcher { direction, changed }.into();
        // SAFETY: `client` vive até o cancelamento no `Drop`.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        Ok(Self { enumerator, client })
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        // SAFETY: mesmo cliente registrado em `new`.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

#[derive(Debug, Default)]
struct Counters {
    frames: AtomicU64,
    glitches: AtomicU64,
}

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    /// Acorda a thread para parar ou tentar de novo.
    wake: Event,
    /// Sinalizado a cada bloco trocado com o ring buffer.
    activity: Arc<Event>,
    counters: Counters,
}

/// Stream em execução; parar é soltar o valor.
#[derive(Debug)]
pub struct AudioStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl AudioStream {
    /// Entrega o microfone em mono. `activity` é sinalizado a cada bloco.
    pub fn capture(
        selector: DeviceSelector,
        samples: HeapProd<f32>,
        activity: Arc<Event>,
        events: Sender<StreamEvent>,
    ) -> std::io::Result<Self> {
        Self::spawn(
            Direction::Input,
            selector,
            Endpoint::Capture(samples),
            activity,
            events,
        )
    }

    /// Toca mono nos dois canais. `activity` é sinalizado a cada bloco lido.
    pub fn render(
        selector: DeviceSelector,
        samples: HeapCons<f32>,
        activity: Arc<Event>,
        events: Sender<StreamEvent>,
    ) -> std::io::Result<Self> {
        Self::spawn(
            Direction::Output,
            selector,
            Endpoint::Render(samples),
            activity,
            events,
        )
    }

    fn spawn(
        direction: Direction,
        selector: DeviceSelector,
        endpoint: Endpoint,
        activity: Arc<Event>,
        events: Sender<StreamEvent>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            wake: Event::new().map_err(std::io::Error::from)?,
            activity,
            counters: Counters::default(),
        });
        let worker = Worker {
            direction,
            selector,
            endpoint,
            shared: Arc::clone(&shared),
            events,
        };
        let name = match direction {
            Direction::Input => "wasapi-capture",
            Direction::Output => "wasapi-render",
        };
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || worker.run())?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Tenta abrir de novo agora (ex.: a permissão foi concedida).
    pub fn retry(&self) {
        self.shared.wake.signal();
    }

    /// Amostras por canal trocadas com o dispositivo.
    pub fn frames(&self) -> u64 {
        self.shared.counters.frames.load(Ordering::Relaxed)
    }

    /// Amostras perdidas: descartadas na captura ou faltantes na saída.
    pub fn glitched_samples(&self) -> u64 {
        self.shared.counters.glitches.load(Ordering::Relaxed)
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.signal();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("a thread de áudio terminou com panic");
        }
    }
}

enum Endpoint {
    Capture(HeapProd<f32>),
    Render(HeapCons<f32>),
}

/// O que fazer depois que uma sessão termina sem erro.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    Stopped,
    DeviceChanged,
}

struct Worker {
    direction: Direction,
    selector: DeviceSelector,
    endpoint: Endpoint,
    shared: Arc<Shared>,
    events: Sender<StreamEvent>,
}

impl Worker {
    fn run(mut self) {
        if let Err(error) = self.run_until_stopped() {
            tracing::error!(%error, "áudio indisponível");
            self.report(StreamEvent::Interrupted {
                reason: error.message(),
            });
        }
    }

    fn report(&self, event: StreamEvent) {
        // Quem criou o stream pode não se interessar mais pelos eventos.
        let _ = self.events.send(event);
    }

    /// Só devolve erro se nem o COM ou o enumerador estiverem disponíveis.
    fn run_until_stopped(&mut self) -> Result<()> {
        let _com = ComApartment::enter()?;
        let _priority = ProAudioThread::enter()
            .inspect_err(|error| tracing::warn!(%error, "sem prioridade Pro Audio"))
            .ok();
        let enumerator = device_enumerator()?;
        let changed = Arc::new(Event::new()?);
        let _watch = Watch::new(&enumerator, self.direction, Arc::clone(&changed))?;

        let mut delay = RETRY_MIN;
        let mut reported_missing = false;
        while !self.shared.stop.load(Ordering::Acquire) {
            let frames_before = self.shared.counters.frames.load(Ordering::Relaxed);
            let error = match self.run_session(&enumerator, &changed, &mut reported_missing) {
                Ok(Ended::Stopped) => return Ok(()),
                Ok(Ended::DeviceChanged) => {
                    delay = RETRY_MIN;
                    continue;
                }
                Err(error) => error,
            };

            if error.code() == E_ACCESSDENIED {
                self.report(StreamEvent::PermissionDenied);
                self.wait_for_wake();
                continue;
            }
            if error.code() == ERROR_NOT_FOUND.to_hresult() {
                if !std::mem::replace(&mut reported_missing, true) {
                    self.report(StreamEvent::NoDevice);
                }
            } else {
                self.report(StreamEvent::Interrupted {
                    reason: describe_error(&error),
                });
            }
            // Só volta à espera curta se a sessão chegou a funcionar.
            if self.shared.counters.frames.load(Ordering::Relaxed) > frames_before {
                delay = RETRY_MIN;
            }
            // Um dispositivo novo encurta a espera.
            wait_any([&self.shared.wake, &changed], delay);
            delay = (delay * 2).min(RETRY_MAX);
        }
        Ok(())
    }

    fn wait_for_wake(&self) {
        while !self.shared.wake.wait(Duration::from_secs(3600)) {}
    }

    /// Dispositivo a usar agora e se ele é um substituto do escolhido.
    fn resolve(&self, enumerator: &IMMDeviceEnumerator) -> Result<(IMMDevice, bool)> {
        let DeviceSelector::Id(id) = &self.selector else {
            return Ok((default_device(enumerator, self.direction)?, false));
        };
        // SAFETY: a `HSTRING` vive durante a chamada.
        let chosen = unsafe { enumerator.GetDevice(&HSTRING::from(id)) }.and_then(|device| {
            // SAFETY: interface válida.
            let state = unsafe { device.GetState()? };
            Ok((state == DEVICE_STATE_ACTIVE).then_some(device))
        });
        match chosen {
            Ok(Some(device)) => Ok((device, false)),
            _ => Ok((default_device(enumerator, self.direction)?, true)),
        }
    }

    /// Abre o dispositivo e troca áudio até parar, mudar ou falhar.
    fn run_session(
        &mut self,
        enumerator: &IMMDeviceEnumerator,
        changed: &Event,
        reported_missing: &mut bool,
    ) -> Result<Ended> {
        let (device, fallback) = self.resolve(enumerator)?;
        let current_id = device_id(&device)?;
        let ready = Event::new()?;
        let session = Session::open(&device, self.direction, &ready)?;
        *reported_missing = false;
        let name = describe(&device, self.direction, None).map(|info| info.name);
        self.report(StreamEvent::Started {
            device: name.unwrap_or_else(|_| "dispositivo desconhecido".into()),
            fallback,
        });

        loop {
            // O áudio vem por último: parar e trocar têm precedência.
            match wait_any([&self.shared.wake, changed, &ready], STALL_TIMEOUT) {
                Some(0) => {
                    if self.shared.stop.load(Ordering::Acquire) {
                        return Ok(Ended::Stopped);
                    }
                }
                Some(1) => {
                    let (device, _) = self.resolve(enumerator)?;
                    if device_id(&device)? != current_id {
                        return Ok(Ended::DeviceChanged);
                    }
                }
                Some(_) => {
                    session.transfer(&mut self.endpoint, &self.shared.counters)?;
                    self.shared.activity.signal();
                }
                None => {
                    return Err(Error::new(
                        ERROR_TIMEOUT.to_hresult(),
                        "o dispositivo parou de responder",
                    ));
                }
            }
        }
    }
}

/// As mensagens do sistema para erros `AUDCLNT_*` costumam vir vazias.
fn describe_error(error: &Error) -> String {
    use windows::Win32::Media::Audio::{
        AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED,
        AUDCLNT_E_SERVICE_NOT_RUNNING,
    };
    match error.code() {
        AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED => {
            "dispositivo desconectado ou reconfigurado".into()
        }
        AUDCLNT_E_DEVICE_IN_USE => "dispositivo em uso exclusivo por outro programa".into(),
        AUDCLNT_E_SERVICE_NOT_RUNNING => "serviço de áudio do Windows parado".into(),
        code if error.message().is_empty() => format!("erro {:#010x}", code.0),
        _ => error.message(),
    }
}

enum Service {
    Capture(IAudioCaptureClient),
    Render(IAudioRenderClient),
}

/// Cliente WASAPI iniciado; para no `Drop`.
struct Session {
    client: IAudioClient,
    service: Service,
    channels: usize,
    buffer_frames: u32,
}

impl Session {
    fn open(device: &IMMDevice, direction: Direction, ready: &Event) -> Result<Self> {
        let preferred = match direction {
            Direction::Input => 1,
            Direction::Output => 2,
        };
        let (client, channels) = match initialize(device, preferred) {
            Ok(client) => (client, preferred),
            // Alguns drivers não misturam estéreo em mono: fazemos aqui.
            Err(e) if e.code() == AUDCLNT_E_UNSUPPORTED_FORMAT && preferred == 1 => {
                (initialize(device, 2)?, 2)
            }
            Err(error) => return Err(error),
        };
        // SAFETY: cliente inicializado; `ready` vive mais que a sessão, que é
        // local a `run_session`.
        unsafe {
            client.SetEventHandle(ready.handle())?;
            let buffer_frames = client.GetBufferSize()?;
            let service = match direction {
                Direction::Input => Service::Capture(client.GetService()?),
                Direction::Output => {
                    let render: IAudioRenderClient = client.GetService()?;
                    // Começa com silêncio para não tocar lixo do buffer.
                    render.GetBuffer(buffer_frames)?;
                    render.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                    Service::Render(render)
                }
            };
            client.Start()?;
            Ok(Self {
                client,
                service,
                channels: usize::from(channels),
                buffer_frames,
            })
        }
    }

    fn transfer(&self, endpoint: &mut Endpoint, counters: &Counters) -> Result<()> {
        match (&self.service, endpoint) {
            (Service::Capture(client), Endpoint::Capture(ring)) => {
                self.read(client, ring, counters)
            }
            (Service::Render(client), Endpoint::Render(ring)) => self.write(client, ring, counters),
            _ => unreachable!("serviço e ring são criados com a mesma direção"),
        }
    }

    fn read(
        &self,
        client: &IAudioCaptureClient,
        ring: &mut HeapProd<f32>,
        counters: &Counters,
    ) -> Result<()> {
        let mut scratch = [0.0f32; SCRATCH_SAMPLES];
        // SAFETY: entre `GetBuffer` e `ReleaseBuffer` o WASAPI garante
        // `frames * channels` amostras `f32` alinhadas em `data`.
        unsafe {
            while client.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                client.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let total = frames as usize;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let mut dropped = 0;
                for start in (0..total).step_by(SCRATCH_SAMPLES) {
                    let mono = &mut scratch[..SCRATCH_SAMPLES.min(total - start)];
                    if silent {
                        mono.fill(0.0);
                    } else {
                        let interleaved = std::slice::from_raw_parts(
                            data.cast::<f32>().add(start * self.channels),
                            mono.len() * self.channels,
                        );
                        for (m, frame) in
                            mono.iter_mut().zip(interleaved.chunks_exact(self.channels))
                        {
                            *m = frame.iter().sum::<f32>() / self.channels as f32;
                        }
                    }
                    dropped += mono.len() - ring.push_slice(mono);
                }
                client.ReleaseBuffer(frames)?;
                counters.frames.fetch_add(total as u64, Ordering::Relaxed);
                counters
                    .glitches
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn write(
        &self,
        client: &IAudioRenderClient,
        ring: &mut HeapCons<f32>,
        counters: &Counters,
    ) -> Result<()> {
        // SAFETY: `GetBuffer(frames)` devolve espaço para `frames * channels`
        // amostras `f32`, válido até `ReleaseBuffer`.
        unsafe {
            let frames = self.buffer_frames - self.client.GetCurrentPadding()?;
            if frames == 0 {
                return Ok(());
            }
            let total = frames as usize;
            let data = client.GetBuffer(frames)?.cast::<f32>();
            let output = std::slice::from_raw_parts_mut(data, total * self.channels);
            // Em blocos: tirar uma amostra por vez sincroniza o ring a cada uma.
            let mut scratch = [0.0f32; SCRATCH_SAMPLES];
            let mut missing = 0;
            for chunk in output.chunks_mut(SCRATCH_SAMPLES * self.channels) {
                let mono = &mut scratch[..chunk.len() / self.channels];
                let filled = ring.pop_slice(mono);
                mono[filled..].fill(0.0);
                missing += mono.len() - filled;
                for (frame, sample) in chunk.chunks_exact_mut(self.channels).zip(mono) {
                    frame.fill(*sample);
                }
            }
            client.ReleaseBuffer(frames, 0)?;
            counters.frames.fetch_add(total as u64, Ordering::Relaxed);
            counters
                .glitches
                .fetch_add(missing as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: cliente válido; falha é esperada se o dispositivo sumiu.
        let _ = unsafe { self.client.Stop() };
    }
}

fn initialize(device: &IMMDevice, channels: u16) -> Result<IAudioClient> {
    let block_align = channels * size_of::<f32>() as u16;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: channels,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: block_align / channels * 8,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: `format` vive durante a chamada; o cliente é novo a cada
    // tentativa, pois um `Initialize` que falhou pode inutilizá-lo.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_DURATION,
            0,
            &format,
            None,
        )?;
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_handsfree_heuristic() {
        use Direction::{Input, Output};
        assert!(is_bluetooth_handsfree(Input, "Headset", "BTHHFENUM"));
        assert!(is_bluetooth_handsfree(Input, "Headset", "BTHENUM"));
        assert!(is_bluetooth_handsfree(
            Output,
            "Fone (WH-1000XM4 Hands-Free AG Audio)",
            ""
        ));
        // Saída A2DP estéreo é boa; o problema é só o microfone.
        assert!(!is_bluetooth_handsfree(
            Output,
            "Fone (WH-1000XM4)",
            "BTHENUM"
        ));
        assert!(!is_bluetooth_handsfree(Input, "Microfone USB", "USB"));
    }

    #[test]
    fn permission_message_tells_where_to_fix() {
        assert!(
            StreamEvent::PermissionDenied
                .message()
                .contains("Privacidade")
        );
    }

    /// Máquinas de CI podem não ter áudio, então só valida a coerência.
    #[test]
    fn enumeration_has_at_most_one_default_per_direction() {
        let devices = list_devices().unwrap();
        for direction in [Direction::Input, Direction::Output] {
            let defaults = devices
                .iter()
                .filter(|d| d.direction == direction && d.is_default);
            assert!(defaults.count() <= 1);
        }
        assert!(devices.iter().all(|d| !d.id.is_empty()));
    }
}
