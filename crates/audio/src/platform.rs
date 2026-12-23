//! Ajustes de processo/thread do Windows e medição de recursos.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    GetCurrentProcess, GetProcessTimes, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetEvent, SetProcessInformation,
    WaitForMultipleObjects,
};
use windows::core::{PCWSTR, Result, w};

/// Impede que o Windows aplique EcoQoS ou afrouxe timers deste processo, o que
/// ele faz por conta própria com processos sem janela visível.
pub fn disable_power_throttling() -> Result<()> {
    let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    set_power_throttling(speed | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION)
        // O Windows 10 rejeita o bit de timer (e não tem esse comportamento).
        .or_else(|_| set_power_throttling(speed))
}

/// `StateMask` zero em bits controlados significa "nunca aplicar".
fn set_power_throttling(control_mask: u32) -> Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control_mask,
        StateMask: 0,
    };
    // SAFETY: ponteiro e tamanho descrevem `state`, viva durante a chamada.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    }
}

/// Prioridade MMCSS "Pro Audio" para a thread atual, desfeita no `Drop`.
#[derive(Debug)]
pub struct ProAudioThread {
    handle: HANDLE,
}

impl ProAudioThread {
    pub fn enter() -> Result<Self> {
        let mut task_index = 0;
        // SAFETY: `task_index` é válido; o handle é devolvido no `Drop`. O tipo
        // não é `Send` (contém `HANDLE`), logo o revert ocorre nesta thread.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index)? };
        Ok(Self { handle })
    }
}

impl Drop for ProAudioThread {
    fn drop(&mut self) {
        // SAFETY: handle obtido em `enter`, nesta mesma thread.
        if let Err(error) = unsafe { AvRevertMmThreadCharacteristics(self.handle) } {
            tracing::debug!(%error, "falha ao reverter MMCSS");
        }
    }
}

/// COM multithread inicializado na thread atual enquanto existir.
pub(crate) struct ComApartment(());

impl ComApartment {
    pub(crate) fn enter() -> Result<Self> {
        // SAFETY: pareado com `CoUninitialize` no `Drop`.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self(()))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: só existe se `CoInitializeEx` teve sucesso.
        unsafe { CoUninitialize() };
    }
}

/// Evento Win32 de reset automático.
#[derive(Debug)]
pub struct Event(HANDLE);

// SAFETY: handles de evento podem ser usados de qualquer thread.
unsafe impl Send for Event {}
// SAFETY: idem; o kernel sincroniza sinalização e espera.
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: sem atributos nem nome; o handle é fechado no `Drop`.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()).map(Self) }
    }

    pub fn signal(&self) {
        // SAFETY: handle válido enquanto `self` existir.
        if let Err(error) = unsafe { SetEvent(self.0) } {
            tracing::debug!(%error, "SetEvent falhou");
        }
    }

    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }

    /// Devolve `false` se o tempo esgotar.
    pub fn wait(&self, timeout: Duration) -> bool {
        wait_any([self], timeout).is_some()
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: handle próprio, fechado uma única vez.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Índice do primeiro evento sinalizado, ou `None` se o tempo esgotar.
pub(crate) fn wait_any<const N: usize>(events: [&Event; N], timeout: Duration) -> Option<usize> {
    let handles = events.map(Event::handle);
    let millis = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: os handles vivem enquanto as referências em `events`.
    let result = unsafe { WaitForMultipleObjects(&handles, false, millis) };
    let index = result.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    (index < N).then_some(index)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResourceSample {
    /// Memória privada do processo (`PrivateUsage`).
    pub private_bytes: u64,
    /// Tempo de CPU gasto por segundo desde a amostra anterior.
    pub cpu_ms_per_s: f64,
}

/// Mede CPU e memória do processo atual entre chamadas de [`sample`].
///
/// [`sample`]: ResourceMeter::sample
#[derive(Debug)]
pub struct ResourceMeter {
    last_cpu: Duration,
    last_instant: Instant,
}

impl ResourceMeter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            last_cpu: process_cpu_time()?,
            last_instant: Instant::now(),
        })
    }

    pub fn sample(&mut self) -> Result<ResourceSample> {
        let (cpu, now) = (process_cpu_time()?, Instant::now());
        let elapsed = (now - self.last_instant).as_secs_f64().max(1e-6);
        let used = cpu.saturating_sub(self.last_cpu).as_secs_f64();
        self.last_cpu = cpu;
        self.last_instant = now;
        Ok(ResourceSample {
            private_bytes: private_bytes()?,
            cpu_ms_per_s: used * 1_000.0 / elapsed,
        })
    }
}

fn private_bytes() -> Result<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of_val(&counters) as u32;
    // SAFETY: a versão EX estende a struct base; `size` informa qual foi usada.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )?;
    }
    Ok(counters.PrivateUsage as u64)
}

/// Tempo de CPU (kernel + usuário) desde o início do processo.
pub fn process_cpu_time() -> Result<Duration> {
    let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: quatro ponteiros válidos para escrita.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )?;
    }
    // FILETIME conta intervalos de 100 ns.
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::GetProcessInformation;

    #[test]
    fn power_throttling_is_explicitly_disabled() {
        disable_power_throttling().unwrap();
        let mut state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ..Default::default()
        };
        // SAFETY: ponteiro e tamanho descrevem `state`.
        unsafe {
            GetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw mut state).cast(),
                size_of_val(&state) as u32,
            )
            .unwrap();
        }
        assert_ne!(
            state.ControlMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            0
        );
        assert_eq!(state.StateMask, 0);
    }

    #[test]
    fn mmcss_guard_can_be_reentered_after_drop() {
        drop(ProAudioThread::enter().unwrap());
        drop(ProAudioThread::enter().unwrap());
    }

    #[test]
    fn meter_sees_busy_work_and_memory() {
        let mut meter = ResourceMeter::new().unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(200) {
            std::hint::black_box(start.elapsed());
        }
        let sample = meter.sample().unwrap();
        assert!(sample.cpu_ms_per_s > 300.0, "{sample:?}");
        assert!(sample.private_bytes > 100_000);
    }

    #[test]
    fn wait_any_reports_the_signaled_event() {
        let (a, b) = (Event::new().unwrap(), Event::new().unwrap());
        assert_eq!(wait_any([&a, &b], Duration::ZERO), None);
        b.signal();
        assert_eq!(wait_any([&a, &b], Duration::ZERO), Some(1));
        assert!(!b.wait(Duration::ZERO), "reset automático");
    }
}
