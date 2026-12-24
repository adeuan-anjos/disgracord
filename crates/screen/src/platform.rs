//! Ajustes de processo e thread do Windows, relógio e espera.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_FAILED};
use windows::Win32::Media::MediaFoundation::{
    MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentProcess,
    GetProcessTimes, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetEvent, SetProcessInformation,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::core::{Owned, w};

/// COM multithread e Media Foundation ligados na thread atual enquanto existir.
pub(crate) struct MediaRuntime(());

impl MediaRuntime {
    pub fn enter() -> Result<Self> {
        // SAFETY: pareado com `CoUninitialize` no `Drop`.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        // SAFETY: pareado com `MFShutdown` no `Drop`; em falha o COM é desfeito aqui.
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            // SAFETY: desfaz a inicialização acima.
            unsafe { CoUninitialize() };
            return Err(error).context(
                "o Media Foundation não está disponível (nas edições N do Windows, \
                 instale o Media Feature Pack)",
            );
        }
        Ok(Self(()))
    }
}

impl Drop for MediaRuntime {
    fn drop(&mut self) {
        // SAFETY: só existe se as duas inicializações tiveram sucesso.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// Evita EcoQoS e timers frouxos, que o Windows aplica a processos sem janela em foco:
/// quem transmite está justamente com outro programa na frente.
pub fn disable_power_throttling() {
    let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    // O Windows 10 rejeita o bit de timer (e não tem esse comportamento).
    for mask in [
        speed | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        speed,
    ] {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: mask,
            StateMask: 0,
        };
        // SAFETY: ponteiro e tamanho descrevem `state`, viva durante a chamada.
        let result = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of_val(&state) as u32,
            )
        };
        if result.is_ok() {
            return;
        }
    }
    tracing::debug!("não foi possível desligar a economia de energia do processo");
}

/// Prioridade MMCSS "Capture" para a thread atual, desfeita no `Drop`.
pub(crate) struct CaptureThread(HANDLE);

impl CaptureThread {
    pub fn enter() -> Option<Self> {
        let mut task = 0;
        // SAFETY: `task` é válido; o tipo não é `Send`, logo o revert é nesta thread.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task) }
            .inspect_err(|error| tracing::debug!(%error, "MMCSS indisponível"))
            .ok()
            .map(Self)
    }
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        // SAFETY: handle obtido em `enter`, nesta mesma thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Evento Win32 de reset automático.
#[derive(Debug)]
pub(crate) struct Event(HANDLE);

// SAFETY: handles de evento podem ser usados de qualquer thread.
unsafe impl Send for Event {}
// SAFETY: idem; o kernel sincroniza sinalização e espera.
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: sem atributos nem nome; o handle é fechado no `Drop`.
        Ok(Self(unsafe { CreateEventW(None, false, false, None)? }))
    }

    pub fn signal(&self) {
        // SAFETY: handle válido enquanto `self` existir.
        let _ = unsafe { SetEvent(self.0) };
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: handle criado em `new` e fechado uma única vez.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Timer de alta resolução (~0,5 ms), sem mexer na resolução global do sistema.
pub(crate) struct Timer(Owned<HANDLE>);

impl Timer {
    pub fn new() -> Result<Self> {
        // SAFETY: handle novo, entregue a `Owned`. A opção de alta resolução existe desde o
        // Windows 10 1803; o mínimo daqui é o 1903.
        unsafe {
            let handle = CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )?;
            Ok(Self(Owned::new(handle)))
        }
    }

    pub fn arm(&self, deadline: Instant) -> Result<()> {
        let wait = deadline.saturating_duration_since(Instant::now());
        // Negativo = relativo, em unidades de 100 ns.
        let due = -((wait.as_nanos() / 100) as i64).max(1);
        // SAFETY: `due` vive durante a chamada; sem rotina de conclusão.
        unsafe { SetWaitableTimer(*self.0, &due, 0, None, None, false)? };
        Ok(())
    }

    pub fn handle(&self) -> HANDLE {
        *self.0
    }
}

/// Espera qualquer um dos handles, no máximo `timeout`.
pub(crate) fn wait_any(handles: &[HANDLE], timeout: Duration) -> Result<()> {
    // SAFETY: quem chama mantém os donos dos handles vivos durante a espera.
    let result = unsafe { WaitForMultipleObjects(handles, false, timeout.as_millis() as u32) };
    if result == WAIT_FAILED {
        return Err(windows::core::Error::from_thread()).context("espera do Windows falhou");
    }
    Ok(())
}

/// Tempo de CPU (usuário + kernel) consumido pelo processo.
pub fn process_cpu_time() -> Duration {
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: os quatro ponteiros são válidos durante a chamada.
    let result = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if result.is_err() {
        return Duration::ZERO;
    }
    let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}
