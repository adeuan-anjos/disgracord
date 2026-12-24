//! Encoder H.264 por hardware (MFT assíncrono do Media Foundation).
//!
//! Tudo roda na thread de quem chama: o MFT só sinaliza um evento quando há algo a fazer.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{E_NOTIMPL, HANDLE, LUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR, Ref, implement};

use crate::bitstream::Normalizer;
use crate::gpu::{Adapter, Gpu, VENDOR_AMD, VENDOR_NVIDIA};
use crate::platform::Event;
use crate::{FPS, HEIGHT, VideoFrame, WIDTH};

/// 10 minutos: na prática só há quadro-chave sob demanda. Cabe em 16 bits, o limite do
/// período de IDR em encoders antigos.
const GOP: u32 = FPS * 600;
/// Tamanho do buffer do controle de taxa, em quadros médios. É o teto de um quadro-chave:
/// pequeno para não represar a rede, sem deixá-lo borrado demais.
const VBV_FRAMES: u32 = 6;
/// Bem acima da latência com a GPU cheia (~50 ms no pior caso medido).
const STUCK_AFTER: Duration = Duration::from_secs(2);

/// Resultado assíncrono à espera da thread do encoder.
struct Pending(IMFAsyncResult);
// SAFETY: resultados assíncronos do Media Foundation são livres de apartamento.
unsafe impl Send for Pending {}

#[derive(Clone)]
struct Mailbox {
    result: Arc<Mutex<Option<Pending>>>,
    ready: Arc<Event>,
}

/// Chamado numa thread do Media Foundation: guarda o resultado e acorda o encoder.
#[implement(IMFAsyncCallback)]
struct Wake(Mailbox);

impl IMFAsyncCallback_Impl for Wake_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        *self.0.result.lock().expect("lock") = result.cloned().map(Pending);
        self.0.ready.signal();
        Ok(())
    }
}

struct InFlight {
    time: i64,
    slot: usize,
    captured_at: Instant,
    submitted: Instant,
}

pub(crate) struct Encoded {
    pub frame: VideoFrame,
    pub submitted: Instant,
}

pub(crate) struct Encoder {
    activate: IMFActivate,
    mft: IMFTransform,
    api: ICodecAPI,
    events: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    mailbox: Mailbox,
    _manager: IMFDXGIDeviceManager,
    normalizer: Normalizer,
    in_flight: VecDeque<InFlight>,
    /// Entradas que o encoder já pediu e ainda não recebeu.
    requests: u32,
    /// Último sinal de vida do encoder.
    progress: Instant,
    honors_min_qp: bool,
    pub name: String,
}

impl Encoder {
    pub fn new(gpu: &Gpu, adapter: &Adapter, bitrate: u32) -> Result<Self> {
        let candidates = find(adapter)?;
        if candidates.is_empty() {
            bail!(
                "a placa de vídeo {} não oferece codificação H.264 por hardware; \
                 atualize o driver ou escolha outra placa",
                adapter.name
            );
        }
        let mut last = None;
        for activate in candidates {
            let name = friendly_name(&activate);
            match Self::open(gpu, adapter, &activate, bitrate, name.clone()) {
                Ok(encoder) => {
                    tracing::info!(encoder = %encoder.name, bitrate, "encoder iniciado");
                    return Ok(encoder);
                }
                Err(error) => {
                    tracing::warn!(encoder = %name, "encoder recusado: {error:#}");
                    // SAFETY: objeto ativado por nós e já sem uso.
                    let _ = unsafe { activate.ShutdownObject() };
                    last = Some(error);
                }
            }
        }
        Err(last.expect("houve ao menos um candidato")).with_context(|| {
            format!(
                "o encoder H.264 da placa {} não pôde ser iniciado; feche outros programas \
                 que gravam ou transmitem vídeo e tente de novo",
                adapter.name
            )
        })
    }

    /// Há algum encoder H.264 de hardware nesta placa?
    #[cfg(test)]
    pub fn available(adapter: &Adapter) -> bool {
        find(adapter).is_ok_and(|found| !found.is_empty())
    }

    fn open(
        gpu: &Gpu,
        adapter: &Adapter,
        activate: &IMFActivate,
        bitrate: u32,
        name: String,
    ) -> Result<Self> {
        // SAFETY: interfaces vivas e estruturas válidas durante cada chamada. O gerenciador
        // de dispositivo passado como ponteiro fica guardado no encoder.
        unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("gerenciador de dispositivo nulo")?;
            manager.ResetDevice(&gpu.device, token)?;

            let mft: IMFTransform = activate.ActivateObject()?;
            let attributes = mft.GetAttributes()?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            if low_latency_mode(adapter) {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("o encoder não aceita a placa de vídeo da captura")?;

            let api: ICodecAPI = mft.cast()?;
            // As propriedades vêm antes dos tipos: depois deles vários encoders as ignoram.
            let b_frames_off = configure(&api, adapter, bitrate)?;

            let output = media_type(MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            // Sem a propriedade que desliga os quadros B (NVIDIA), pede o perfil que os proíbe:
            // Constrained High é o High sem quadros B nem entrelaçamento.
            let profiles = if b_frames_off {
                [
                    eAVEncH264VProfile_High,
                    eAVEncH264VProfile_UCConstrainedHigh,
                ]
            } else {
                [
                    eAVEncH264VProfile_UCConstrainedHigh,
                    eAVEncH264VProfile_High,
                ]
            };
            let mut accepted = Ok(());
            for profile in profiles {
                output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
                accepted = mft.SetOutputType(0, &output, 0);
                if accepted.is_ok() {
                    tracing::debug!(perfil = profile.0, "perfil H.264 aceito");
                    break;
                }
            }
            accepted.context("formato de saída recusado")?;
            mft.SetInputType(0, &media_type(MFVideoFormat_NV12)?, 0)
                .context("formato de entrada recusado")?;

            let mut normalizer = Normalizer::default();
            if let Ok(current) = mft.GetOutputCurrentType(0) {
                learn_header(&mut normalizer, &current);
            }

            let mailbox = Mailbox {
                result: Arc::default(),
                ready: Arc::new(Event::new()?),
            };
            let encoder = Self {
                activate: activate.clone(),
                api,
                events: mft.cast()?,
                callback: Wake(mailbox.clone()).into(),
                mailbox,
                _manager: manager,
                normalizer,
                in_flight: VecDeque::new(),
                requests: 0,
                progress: Instant::now(),
                honors_min_qp: adapter.vendor != VENDOR_NVIDIA,
                name,
                mft,
            };
            encoder.events.BeginGetEvent(&encoder.callback, None)?;
            encoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(encoder)
        }
    }

    /// Sinalizado quando `poll` tem trabalho.
    pub fn ready(&self) -> HANDLE {
        self.mailbox.ready.handle()
    }

    pub fn wants_input(&self) -> bool {
        self.requests > 0
    }

    /// O encoder tem trabalho a fazer e não dá sinal há tempo demais?
    pub fn is_stuck(&self, now: Instant) -> bool {
        let owes = !self.in_flight.is_empty() || self.requests == 0;
        owes && now.duration_since(self.progress) > STUCK_AFTER
    }

    /// O driver da NVIDIA aceita o QP mínimo e o ignora; a taxa dele não precisa disso.
    pub fn honors_min_qp(&self) -> bool {
        self.honors_min_qp
    }

    /// A textura `slot` ainda está sendo lida pelo encoder?
    pub fn is_busy(&self, slot: usize) -> bool {
        self.in_flight.iter().any(|frame| frame.slot == slot)
    }

    /// Entrega a textura NV12. `slot` identifica-a em `is_busy` até o quadro sair.
    pub fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        slot: usize,
        index: u64,
        captured_at: Instant,
    ) -> Result<bool> {
        let time = (index * 10_000_000 / u64::from(FPS)) as i64;
        // SAFETY: a textura é do dispositivo do encoder e fica viva (e sem escrita) até
        // o quadro sair; os objetos criados aqui têm contagem de referência.
        let result = unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            buffer.SetCurrentLength(buffer.GetMaxLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(i64::from(10_000_000 / FPS))?;
            self.mft.ProcessInput(0, &sample, 0)
        };
        self.requests = self.requests.saturating_sub(1);
        match result {
            Ok(()) => {
                self.in_flight.push_back(InFlight {
                    time,
                    slot,
                    captured_at,
                    submitted: Instant::now(),
                });
                Ok(true)
            }
            // Alguns drivers recusam uma entrada que eles mesmos pediram: o pedido continua
            // valendo e o quadro seguinte ocupa o lugar deste.
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                self.requests += 1;
                Ok(false)
            }
            Err(error) => Err(error).context("envio de quadro ao encoder"),
        }
    }

    /// Trata os eventos pendentes e entrega os quadros prontos.
    pub fn poll(&mut self, mut deliver: impl FnMut(Encoded)) -> Result<()> {
        let Some(Pending(result)) = self.mailbox.result.lock().expect("lock").take() else {
            return Ok(());
        };
        // SAFETY: `result` veio do `BeginGetEvent` deste gerador; sem outro pedido pendente,
        // `GetEvent` pode esvaziar a fila antes de rearmar.
        unsafe {
            let mut next = self.events.EndGetEvent(&result);
            loop {
                match next {
                    Ok(event) => self.handle(&event, &mut deliver)?,
                    Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(error) => return Err(error).context("eventos do encoder"),
                }
                next = self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT);
            }
            self.events.BeginGetEvent(&self.callback, None)?;
        }
        Ok(())
    }

    fn handle(&mut self, event: &IMFMediaEvent, deliver: &mut impl FnMut(Encoded)) -> Result<()> {
        // SAFETY: evento vivo.
        let (kind, status) = unsafe { (event.GetType()?, event.GetStatus()?) };
        status.ok().context("o encoder relatou uma falha")?;
        self.progress = Instant::now();
        if kind == METransformNeedInput.0 as u32 {
            self.requests += 1;
        } else if kind == METransformHaveOutput.0 as u32
            && let Some(encoded) = self.output()?
        {
            deliver(encoded);
        }
        Ok(())
    }

    fn output(&mut self) -> Result<Option<Encoded>> {
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER::default()];
        let mut status = 0;
        // SAFETY: encoders de hardware fornecem o sample; os dois campos `ManuallyDrop` são
        // retomados logo após a chamada, com ou sem erro.
        let (result, sample) = unsafe {
            let result = self.mft.ProcessOutput(0, &mut buffers, &mut status);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            (result, ManuallyDrop::take(&mut buffers[0].pSample))
        };
        match result {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: interface viva; o tipo oferecido é aceito como veio.
                unsafe {
                    let new = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &new, 0)?;
                    learn_header(&mut self.normalizer, &new);
                }
                return Ok(None);
            }
            Err(error) => return Err(error).context("saída do encoder"),
        }
        let sample = sample.context("o encoder não devolveu dados")?;
        // SAFETY: o ponteiro de `Lock` vale até `Unlock`, e a cópia termina antes.
        let (time, normalized) = unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let normalized = self
                .normalizer
                .normalize(std::slice::from_raw_parts(data, length as usize));
            buffer.Unlock()?;
            (sample.GetSampleTime()?, normalized)
        };
        let source = take_source(&mut self.in_flight, time)?;
        Ok(normalized.map(|(data, keyframe)| Encoded {
            frame: VideoFrame {
                data,
                captured_at: source.captured_at,
                keyframe,
            },
            submitted: source.submitted,
        }))
    }

    pub fn request_keyframe(&self) -> Result<()> {
        set(&self.api, &CODECAPI_AVEncVideoForceKeyFrame, 1u32)
            .map_err(|error| anyhow!(error).context("pedido de quadro-chave"))
    }

    /// Limita a qualidade máxima (0 = sem limite). Só o regulador de taxa usa.
    pub fn set_min_qp(&self, qp: u32) {
        optional(&self.api, &CODECAPI_AVEncVideoMinQP, qp);
    }

    /// Muda a taxa em andamento, sem reiniciar o encoder nem gerar quadro-chave.
    pub fn set_bitrate(&self, bitrate: u32) -> Result<()> {
        // O teto do buffer acompanha a taxa. Se o encoder só o aceita no início, fica o antigo.
        optional(
            &self.api,
            &CODECAPI_AVEncCommonBufferSize,
            vbv_size(bitrate),
        );
        set(&self.api, &CODECAPI_AVEncCommonMeanBitRate, bitrate)
            .map_err(|error| anyhow!(error).context("mudança de taxa"))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: encerra o MFT, o que também cancela o `BeginGetEvent` pendente e desfaz o
        // ciclo de referências com o callback.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
        // O cancelamento chega como um último resultado, que segura o callback, que segura
        // esta caixa: sem esvaziá-la, o conjunto nunca seria liberado.
        *self.mailbox.result.lock().expect("lock") = None;
    }
}

/// Entrada que deu origem à saída com horário `time`.
///
/// A saída tem de seguir a ordem da entrada. Entradas puladas foram descartadas pelo
/// encoder; uma que volta depois disso indica quadros B, que atrasariam a imagem e cujos
/// horários a transmissão não sabe representar.
fn take_source(in_flight: &mut VecDeque<InFlight>, time: i64) -> Result<InFlight> {
    while let Some(frame) = in_flight.pop_front() {
        if frame.time == time {
            return Ok(frame);
        }
        if frame.time > time {
            break;
        }
    }
    Err(anyhow!(EncoderFault(
        "o encoder da placa de vídeo entrega quadros fora de ordem (quadros B); \
         atualize o driver ou escolha outra placa"
    )))
}

/// Defeito do encoder que repetir não conserta.
#[derive(Debug)]
pub(crate) struct EncoderFault(pub &'static str);

impl std::fmt::Display for EncoderFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for EncoderFault {}

/// Encoders H.264 de hardware do adaptador, achados pelo LUID.
fn find(adapter: &Adapter) -> Result<Vec<IMFActivate>> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    // SAFETY: atributos e tipo vivem durante a chamada; a lista devolvida é percorrida uma
    // vez, tomando posse de cada item, e depois liberada.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.context("atributos nulos")?;
        let luid =
            std::slice::from_raw_parts((&raw const adapter.luid).cast::<u8>(), size_of::<LUID>());
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid)?;
        let (mut list, mut count) = (std::ptr::null_mut::<Option<IMFActivate>>(), 0);
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &attributes,
            &mut list,
            &mut count,
        )?;
        let found = (0..count as usize)
            .filter_map(|i| (*list.add(i)).take())
            // Há versões do Windows que ignoram o LUID e devolvem os de todas as placas.
            .filter(|activate| vendor(activate).is_none_or(|id| id == adapter.vendor))
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

/// No driver da AMD este modo limita a fila de entrada a um quadro: com um jogo ocupando a
/// GPU cada quadro demora mais de 16 ms e a transmissão cai para ~46 fps. Sem ele são 60, e
/// a latência não aumenta, pois já não há quadros B nem análise antecipada.
fn low_latency_mode(adapter: &Adapter) -> bool {
    adapter.vendor != VENDOR_AMD
}

/// Propriedades do encoder. Só taxa constante e bitrate são obrigatórias: o resto melhora
/// latência ou qualidade, e cada fabricante aceita um subconjunto. Devolve se os quadros B
/// foram desligados.
fn configure(api: &ICodecAPI, adapter: &Adapter, bitrate: u32) -> Result<bool> {
    set(
        api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_CBR.0 as u32,
    )
    .context("o encoder não aceita taxa constante")?;
    set(api, &CODECAPI_AVEncCommonMeanBitRate, bitrate).context("taxa recusada")?;
    optional(api, &CODECAPI_AVEncCommonBufferSize, vbv_size(bitrate));
    optional(api, &CODECAPI_AVEncMPVGOPSize, GOP);
    let b_frames_off = optional(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32);
    if low_latency_mode(adapter) {
        optional(api, &CODECAPI_AVLowLatencyMode, true);
    }
    optional(api, &CODECAPI_AVEncH264CABACEnable, true);
    if adapter.vendor == VENDOR_AMD {
        // O VCE da RX 480/580 divide a placa com o jogo e não tem folga em 1080p60: a
        // predefinição rápida mantém a cadência. A NVIDIA fica no padrão do driver.
        optional(api, &CODECAPI_AVEncCommonQualityVsSpeed, 0u32);
    }
    Ok(b_frames_off)
}

/// Capacidade do buffer do controle de taxa, em bytes (é a unidade no H.264, embora parte da
/// documentação fale em bits).
fn vbv_size(bitrate: u32) -> u32 {
    bitrate / FPS * VBV_FRAMES / 8
}

fn set(api: &ICodecAPI, key: &GUID, value: impl Into<VARIANT>) -> windows::core::Result<()> {
    // SAFETY: chave e valor vivem durante a chamada.
    unsafe { api.SetValue(key, &value.into()) }
}

/// Devolve se o encoder aceitou.
fn optional(api: &ICodecAPI, key: &GUID, value: impl Into<VARIANT>) -> bool {
    // SAFETY: chave válida; `IsSupported` devolve S_FALSE (ou erro) quando não há suporte.
    let supported = unsafe { api.IsSupported(key) }.is_ok();
    let result = supported.then(|| set(api, key, value));
    let accepted = matches!(result, Some(Ok(())));
    if !accepted {
        tracing::debug!(?key, ?result, "propriedade opcional ignorada pelo encoder");
    }
    accepted
}

/// Tipo de mídia 1080p60 progressivo com a cor declarada.
pub(crate) fn media_type(subtype: GUID) -> Result<IMFMediaType> {
    // SAFETY: objeto recém-criado e constantes estáticas.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(WIDTH) << 32 | u64::from(HEIGHT),
        )?;
        t.SetUINT64(&MF_MT_FRAME_RATE, u64::from(FPS) << 32 | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

fn learn_header(normalizer: &mut Normalizer, media_type: &IMFMediaType) {
    // SAFETY: o buffer tem o tamanho informado pelo próprio atributo.
    unsafe {
        if let Ok(size) = media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
            let mut header = vec![0; size as usize];
            if media_type
                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)
                .is_ok()
            {
                normalizer.learn(&header);
            }
        }
    }
}

fn string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let (mut text, mut length) = (PWSTR::null(), 0);
    // SAFETY: em sucesso a string pertence a quem chama e é liberada após a cópia.
    unsafe {
        activate
            .GetAllocatedString(key, &mut text, &mut length)
            .ok()?;
        let out = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast()));
        out
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    string(activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "desconhecido".into())
}

/// Fabricante no formato "VEN_10DE".
fn vendor(activate: &IMFActivate) -> Option<u32> {
    let text = string(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)?;
    u32::from_str_radix(text.strip_prefix("VEN_")?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reordered_output_is_an_error_and_dropped_input_is_not() {
        let now = Instant::now();
        let queue = |times: &[i64]| -> VecDeque<InFlight> {
            let frame = |&time| InFlight {
                time,
                slot: time as usize,
                captured_at: now,
                submitted: now,
            };
            times.iter().map(frame).collect()
        };
        let mut frames = queue(&[0, 1, 2, 3]);
        assert_eq!(take_source(&mut frames, 0).unwrap().slot, 0);
        assert_eq!(take_source(&mut frames, 2).unwrap().slot, 2);
        assert_eq!(take_source(&mut frames, 3).unwrap().slot, 3);
        // Ordem de decodificação com um quadro B: 0, 2, 1.
        for rest in [&[1, 2][..], &[1, 2, 3]] {
            let mut frames = queue(rest);
            assert_eq!(take_source(&mut frames, 2).unwrap().slot, 2);
            let error = take_source(&mut frames, 1).err().unwrap();
            assert!(error.is::<EncoderFault>());
        }
    }
}
