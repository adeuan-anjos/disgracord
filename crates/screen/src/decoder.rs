//! Decoder H.264 do Windows em modo D3D11: a imagem fica numa textura NV12 da GPU.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use crate::encoder::media_type;
use crate::gpu::Gpu;
use crate::{HEIGHT, WIDTH};

pub(crate) struct DecodedFrame {
    /// Mantém a textura fora do pool do decoder enquanto estiver em uso.
    _sample: IMFSample,
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    /// Área visível: a textura costuma ter 1088 linhas para 1080 de imagem.
    pub visible: (u32, u32),
    /// O decoder avisou que a imagem tem partes faltando.
    pub corrupted: bool,
}

pub(crate) struct Decoder {
    mft: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    visible: (u32, u32),
}

impl Decoder {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        // SAFETY: interfaces vivas e ponteiros válidos durante cada chamada; o gerenciador
        // passado como ponteiro fica guardado no decoder.
        unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("gerenciador de dispositivo nulo")?;
            manager.ResetDevice(&gpu.device, token)?;

            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("o decoder H.264 do Windows não está disponível")?;
            let attributes = mft.GetAttributes()?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                bail!("o decoder H.264 do Windows não aceita a placa de vídeo");
            }
            // Sem isso ele segura vários quadros antes de entregar o primeiro.
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("decodificação por hardware indisponível")?;
            mft.SetInputType(0, &media_type(MFVideoFormat_H264)?, 0)?;
            let mut decoder = Self {
                mft,
                _manager: manager,
                visible: (WIDTH, HEIGHT),
            };
            decoder.select_output()?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn select_output(&mut self) -> Result<()> {
        // SAFETY: interface viva; a enumeração termina em erro, e `area` tem o tamanho exato
        // do atributo lido.
        unsafe {
            for index in 0.. {
                let Ok(t) = self.mft.GetOutputAvailableType(0, index) else {
                    break;
                };
                if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.mft.SetOutputType(0, &t, 0)?;
                let mut area = MFVideoArea::default();
                let bytes = std::slice::from_raw_parts_mut(
                    (&raw mut area).cast::<u8>(),
                    size_of::<MFVideoArea>(),
                );
                self.visible = if t
                    .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                    .is_ok()
                {
                    (area.Area.cx as u32, area.Area.cy as u32)
                } else {
                    let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    ((size >> 32) as u32, size as u32)
                };
                return Ok(());
            }
        }
        bail!("o decoder não oferece saída NV12")
    }

    /// Entrega uma unidade de acesso e devolve, em ordem, os quadros que ficaram prontos.
    pub fn decode(&mut self, data: &[u8], time: i64) -> Result<Vec<DecodedFrame>> {
        // SAFETY: a cópia cabe no buffer recém-alocado com `data.len()` bytes e termina
        // antes de `Unlock`.
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample
        };
        let mut out = Vec::new();
        // SAFETY: `sample` está vivo; o decoder guarda a própria referência.
        unsafe {
            match self.mft.ProcessInput(0, &sample, 0) {
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    self.drain(&mut out)?;
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
                result => result.context("entrada do decoder")?,
            }
        }
        self.drain(&mut out)?;
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<DecodedFrame>) -> Result<()> {
        loop {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            // SAFETY: em modo D3D11 o decoder fornece o sample; os dois campos
            // `ManuallyDrop` são retomados logo após a chamada, com ou sem erro.
            let (result, sample) = unsafe {
                let result = self.mft.ProcessOutput(0, &mut buffers, &mut status);
                drop(ManuallyDrop::take(&mut buffers[0].pEvents));
                (result, ManuallyDrop::take(&mut buffers[0].pSample))
            };
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_output()?;
                    continue;
                }
                Err(error) => return Err(error).context("saída do decoder"),
            }
            let sample = sample.context("o decoder não devolveu imagem")?;
            // SAFETY: interfaces vivas; `GetResource` escreve a textura em `texture`.
            unsafe {
                let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
                let mut texture: Option<ID3D11Texture2D> = None;
                buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                out.push(DecodedFrame {
                    texture: texture.context("textura nula")?,
                    slice: buffer.GetSubresourceIndex()?,
                    visible: self.visible,
                    corrupted: sample
                        .GetUINT32(&MFSampleExtension_FrameCorruption)
                        .unwrap_or(0)
                        != 0,
                    _sample: sample,
                });
            }
        }
    }

    /// Esquece as referências; o próximo quadro precisa ser um quadro-chave.
    pub fn reset(&self) -> Result<()> {
        // SAFETY: interface viva.
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)? };
        Ok(())
    }
}
