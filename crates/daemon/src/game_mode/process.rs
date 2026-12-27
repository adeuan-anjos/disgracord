//! Consulta e ajuste de processos, sempre com o menor acesso possível.

use std::ffi::c_void;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
    D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL, D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
    D3DKMTGetProcessSchedulingPriorityClass, D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, FILETIME, HANDLE, STILL_ACTIVE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetExitCodeProcess, GetPriorityClass,
    GetProcessDefaultCpuSets, GetProcessId, GetProcessInformation, GetProcessTimes,
    IDLE_PRIORITY_CLASS, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, MEMORY_PRIORITY_NORMAL,
    NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION_CLASS, PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_LIMITED_INFORMATION,
    ProcessMemoryPriority, ProcessPowerThrottling, QueryFullProcessImageNameW, SetPriorityClass,
    SetProcessDefaultCpuSets, SetProcessInformation,
};
use windows::core::{Owned, PWSTR};

const ECO: u32 = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
const IDLE: u32 = IDLE_PRIORITY_CLASS.0;

/// Um processo na lista do Windows. Montá-la não abre nenhum deles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    pub parent: u32,
    /// Nome do executável em minúsculas.
    pub name: String,
}

/// `None` se o Windows recusar: não é o mesmo que não haver nada aberto.
pub fn list() -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    // SAFETY: `dwSize` preenchido como a API exige; o handle é fechado por `Owned`.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let snapshot = Owned::new(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(*snapshot, &mut entry);
        while next.is_ok() {
            let name = &entry.szExeFile;
            let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            entries.push(Entry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&name[..length]).to_lowercase(),
            });
            next = Process32NextW(*snapshot, &mut entry);
        }
    }
    (!entries.is_empty()).then_some(entries)
}

pub fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    // SAFETY: ponteiro válido durante a chamada.
    unsafe { ProcessIdToSessionId(pid, &mut session) }.ok()?;
    Some(session)
}

/// Um processo aberto. O PID não é reaproveitado enquanto o handle existir.
pub struct Process(Owned<HANDLE>);

impl Process {
    /// Só consulta básica: o mesmo acesso do Gerenciador de Tarefas.
    pub fn query(pid: u32) -> Option<Self> {
        Self::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()
    }

    /// O processo `(pid, created)`, só para consulta. `Ok(None)` se ele terminou,
    /// mesmo que o PID já seja de outro; `Err` se não dá para saber.
    pub fn find(pid: u32, created: u64) -> Result<Option<Self>, ()> {
        match Self::open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(process) => match process.created() {
                Some(found) if found == created && process.running() => Ok(Some(process)),
                Some(_) => Ok(None),
                None => Err(()),
            },
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => Ok(None),
            Err(_) => Err(()),
        }
    }

    /// Abre para ajuste o mesmo processo de `self`: com este handle vivo, o PID não
    /// passa a outro.
    fn adjust(&self) -> Option<Self> {
        self.reopen(PROCESS_SET_INFORMATION | PROCESS_SET_LIMITED_INFORMATION)
    }

    /// Como `adjust`, mas só para CPU Sets.
    fn adjust_cpu_sets(&self) -> Option<Self> {
        self.reopen(PROCESS_SET_LIMITED_INFORMATION)
    }

    fn reopen(&self, access: PROCESS_ACCESS_RIGHTS) -> Option<Self> {
        // SAFETY: handle válido.
        let pid = unsafe { GetProcessId(*self.0) };
        Self::open(pid, PROCESS_QUERY_LIMITED_INFORMATION | access).ok()
    }

    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<Self> {
        // SAFETY: o handle novo é fechado por `Owned`.
        unsafe { OpenProcess(access, false, pid).map(|h| Self(Owned::new(h))) }
    }

    fn running(&self) -> bool {
        let mut code = 0;
        // SAFETY: ponteiro válido durante a chamada.
        let result = unsafe { GetExitCodeProcess(*self.0, &mut code) };
        result.is_err() || code == STILL_ACTIVE.0 as u32
    }

    /// Momento de criação: com o PID, identifica o processo para sempre.
    pub fn created(&self) -> Option<u64> {
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: quatro ponteiros válidos para escrita.
        unsafe { GetProcessTimes(*self.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    pub fn path(&self) -> Option<PathBuf> {
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        let buffer = PWSTR(path.as_mut_ptr());
        // SAFETY: `length` é a capacidade do buffer, vivo durante a chamada.
        unsafe { QueryFullProcessImageNameW(*self.0, PROCESS_NAME_WIN32, buffer, &mut length) }
            .ok()?;
        Some(String::from_utf16_lossy(&path[..length as usize]).into())
    }

    /// `None` se não der para ler: não é o mesmo que não haver escolha.
    pub fn cpu_sets(&self) -> Option<Vec<u32>> {
        let mut ids: Vec<u32> = Vec::new();
        for _ in 0..4 {
            let mut count = 0;
            let buffer = (!ids.is_empty()).then_some(ids.as_mut_slice());
            // SAFETY: a fatia vive durante a chamada e leva o próprio tamanho.
            if unsafe { GetProcessDefaultCpuSets(*self.0, buffer, &mut count) }.as_bool() {
                ids.truncate(count as usize);
                return Some(ids);
            }
            if count as usize <= ids.len() {
                return None; // não foi falta de espaço
            }
            ids.resize(count as usize, 0);
        }
        None
    }

    /// Preferência, e não prisão: o Windows ainda pode usar outros núcleos. Vazio
    /// devolve a escolha a ele.
    fn set_cpu_sets(&self, ids: &[u32]) -> bool {
        // SAFETY: a fatia vive durante a chamada.
        unsafe { SetProcessDefaultCpuSets(*self.0, (!ids.is_empty()).then_some(ids)) }.as_bool()
    }

    pub fn priority(&self) -> u32 {
        // SAFETY: handle válido.
        unsafe { GetPriorityClass(*self.0) }
    }

    fn set_priority(&self, class: u32) {
        // SAFETY: handle válido; uma recusa deixa tudo como estava.
        let _ = unsafe { SetPriorityClass(*self.0, PROCESS_CREATION_FLAGS(class)) };
    }

    fn information<T: Default>(&self, class: PROCESS_INFORMATION_CLASS, mut value: T) -> Option<T> {
        let data = (&raw mut value).cast::<c_void>();
        // SAFETY: ponteiro e tamanho descrevem `value`.
        unsafe { GetProcessInformation(*self.0, class, data, size_of::<T>() as u32) }.ok()?;
        Some(value)
    }

    fn set_information<T>(&self, class: PROCESS_INFORMATION_CLASS, value: &T) {
        let data = (&raw const *value).cast::<c_void>();
        // SAFETY: ponteiro e tamanho descrevem `value`.
        let _ = unsafe { SetProcessInformation(*self.0, class, data, size_of::<T>() as u32) };
    }

    fn memory(&self) -> Option<u32> {
        self.information(
            ProcessMemoryPriority,
            MEMORY_PRIORITY_INFORMATION::default(),
        )
        .map(|info| info.MemoryPriority.0)
    }

    fn set_memory(&self, priority: u32) {
        let mut info = MEMORY_PRIORITY_INFORMATION::default();
        info.MemoryPriority.0 = priority;
        self.set_information(ProcessMemoryPriority, &info);
    }

    /// `(ControlMask, StateMask)`.
    fn throttling(&self) -> Option<(u32, u32)> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ..Default::default()
        };
        self.information(ProcessPowerThrottling, state)
            .map(|state| (state.ControlMask, state.StateMask))
    }

    fn set_throttling(&self, (control, state): (u32, u32)) {
        self.set_information(
            ProcessPowerThrottling,
            &PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: control,
                StateMask: state,
            },
        );
    }

    /// O Windows só responde a quem tem o direito de ajustar, mesmo para ler.
    fn gpu(&self) -> Option<i32> {
        let process = self.reopen(PROCESS_SET_INFORMATION)?;
        let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
        // SAFETY: ponteiro válido durante a chamada.
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(*process.0, &mut class) }
            .is_ok()
            .then_some(class.0)
    }

    fn set_gpu(&self, class: i32) {
        // SAFETY: handle válido; uma recusa deixa tudo como estava.
        let _ = unsafe {
            D3DKMTSetProcessSchedulingPriorityClass(*self.0, D3DKMT_SCHEDULINGPRIORITYCLASS(class))
        };
    }
}

/// Os valores de antes, só do que mudamos.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Before {
    priority: Option<u32>,
    memory: Option<u32>,
    gpu: Option<i32>,
    /// O modo de eficiência estava nas mãos do Windows.
    eco: bool,
    /// Do jogo, que sobe em vez de descer.
    raised_priority: Option<u32>,
    raised_gpu: Option<i32>,
}

const LOWERED_PRIORITY: u32 = BELOW_NORMAL_PRIORITY_CLASS.0;
/// "Alta" tiraria a vez do som, do mouse e do próprio Windows.
const RAISED_PRIORITY: u32 = ABOVE_NORMAL_PRIORITY_CLASS.0;
const RAISED_GPU: i32 = D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL.0;
const LOWERED_MEMORY: u32 = MEMORY_PRIORITY_LOW.0;
const LOWERED_GPU: i32 = D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL.0;

/// Um processo que mudamos e como devolvê-lo ao que era.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    pub pid: u32,
    pub created: u64,
    #[serde(default)]
    before: Before,
    /// Desde quando está baixo: quem ele cria a partir daí nasce baixo também.
    #[serde(default)]
    low_since: Option<u64>,
    /// Os CPU Sets que pedimos; antes não havia nenhum.
    #[serde(default)]
    pub sets: Option<Vec<u32>>,
}

impl Changed {
    /// Ainda sem nada mudado.
    pub fn untouched(pid: u32, created: u64) -> Self {
        Self {
            pid,
            created,
            before: Before::default(),
            low_since: None,
            sets: None,
        }
    }

    /// Lê o estado atual, sem mudar nada. `of_lowered`: foi criado por um processo
    /// que rebaixamos.
    ///
    /// As prioridades de CPU e de memória passam de pai para filho (a de GPU e o
    /// modo de eficiência, não), e quem não escolhe nenhuma nasceria normal. Um
    /// filho que pediu para ser baixo é indistinguível: ficar normal pesa menos do
    /// que ficar baixo para sempre.
    pub fn plan(process: &Process, pid: u32, of_lowered: bool) -> Option<Self> {
        const NORMAL: u32 = NORMAL_PRIORITY_CLASS.0;
        const ABOVE_NORMAL: u32 = ABOVE_NORMAL_PRIORITY_CLASS.0;
        let priority = match process.priority() {
            LOWERED_PRIORITY => of_lowered.then_some(NORMAL),
            class @ (NORMAL | ABOVE_NORMAL) => Some(class),
            IDLE => None,
            // Alta ou tempo real é de quem precisa (áudio, entrada): nada muda.
            _ => return None,
        };
        let before = Before {
            priority,
            memory: match process.memory() {
                Some(LOWERED_MEMORY) => of_lowered.then_some(MEMORY_PRIORITY_NORMAL.0),
                memory => memory.filter(|&memory| memory > LOWERED_MEMORY),
            },
            gpu: (process.gpu()).filter(|&gpu| gpu == D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL.0),
            // Quem escolheu por conta própria fica como escolheu.
            eco: (process.throttling()).is_some_and(|(control, _)| control & ECO == 0),
            ..Before::default()
        };
        let created = process.created()?;
        let born_low = of_lowered && Self::is_low(process);
        (before != Before::default()).then(|| Self {
            before,
            low_since: born_low.then_some(created),
            ..Self::untouched(pid, created)
        })
    }

    fn is_low(process: &Process) -> bool {
        process.priority() == LOWERED_PRIORITY || process.memory() == Some(LOWERED_MEMORY)
    }

    /// Um filho que herdou os valores baixos sem ser segundo plano.
    pub fn inherited(process: &Process, pid: u32) -> Option<Self> {
        if !Self::is_low(process) {
            return None;
        }
        let created = process.created()?;
        let low_memory = process.memory() == Some(LOWERED_MEMORY);
        Some(Self {
            before: Before {
                priority: (process.priority() == LOWERED_PRIORITY)
                    .then_some(NORMAL_PRIORITY_CLASS.0),
                memory: low_memory.then_some(MEMORY_PRIORITY_NORMAL.0),
                ..Before::default()
            },
            low_since: Some(created),
            ..Self::untouched(pid, created)
        })
    }

    /// Anota que vai ser rebaixado agora.
    pub fn mark(&mut self) {
        if self.before.priority.is_none() && self.before.memory.is_none() {
            return; // o resto não passa aos filhos
        }
        // SAFETY: consulta sem argumentos.
        let now = unsafe { GetSystemTimeAsFileTime() };
        self.low_since
            .get_or_insert(u64::from(now.dwHighDateTime) << 32 | u64::from(now.dwLowDateTime));
    }

    /// Um filho criado em `created` nasceu com os valores baixos deste.
    pub fn passed_on_to(&self, created: u64) -> bool {
        self.low_since.is_some_and(|since| since <= created)
    }

    #[cfg(test)]
    pub fn uses_gpu(&self) -> bool {
        self.before.gpu.is_some()
    }

    /// `false` se o Windows não deixou, e nada mudou.
    pub fn lower(&self) -> bool {
        let Ok(Some(process)) = Process::find(self.pid, self.created) else {
            return false;
        };
        let Some(process) = process.adjust() else {
            return false;
        };
        if self.before.priority.is_some() {
            process.set_priority(LOWERED_PRIORITY);
        }
        if self.before.memory.is_some() {
            process.set_memory(LOWERED_MEMORY);
        }
        if self.before.gpu.is_some() {
            process.set_gpu(LOWERED_GPU);
        }
        if self.before.eco
            && let Some((control, state)) = process.throttling()
        {
            process.set_throttling((control | ECO, state | ECO));
        }
        true
    }

    /// Devolve só o que ainda está como deixamos: o que o próprio programa mudou
    /// nesse meio-tempo é dele. Cada ajuste é esquecido quando se confirma que
    /// voltou; `false` se sobrou algum para tentar de novo.
    pub fn restore(&mut self) -> bool {
        let process = match Process::find(self.pid, self.created) {
            Ok(Some(process)) => process,
            Ok(None) => return true,
            Err(()) => return false,
        };
        let before = &mut self.before;
        if before.priority.is_some()
            || before.memory.is_some()
            || before.gpu.is_some()
            || before.eco
            || before.raised_priority.is_some()
            || before.raised_gpu.is_some()
        {
            // Sem o acesso, resta ver se ainda há algo nosso ali.
            let writable = process.adjust();
            let target = writable.as_ref().unwrap_or(&process);
            let class = || Some(target.priority()).filter(|&class| class != 0);
            settle(&mut before.priority, LOWERED_PRIORITY, class, |v| {
                target.set_priority(v)
            });
            settle(
                &mut before.memory,
                LOWERED_MEMORY,
                || target.memory(),
                |v| target.set_memory(v),
            );
            settle(
                &mut before.gpu,
                LOWERED_GPU,
                || target.gpu(),
                |v| target.set_gpu(v),
            );
            settle(&mut before.raised_priority, RAISED_PRIORITY, class, |v| {
                target.set_priority(v)
            });
            settle(
                &mut before.raised_gpu,
                RAISED_GPU,
                || target.gpu(),
                |v| target.set_gpu(v),
            );
            let is_eco = || {
                target
                    .throttling()
                    .map(|(control, state)| control & state & ECO != 0)
            };
            if before.eco {
                if is_eco() == Some(true)
                    && let Some((control, state)) = target.throttling()
                {
                    target.set_throttling((control & !ECO, state & !ECO));
                }
                before.eco = is_eco() != Some(false);
            }
        }
        self.unplace_in(&process);
        self.before == Before::default() && self.sets.is_none()
    }

    /// Desfaz `place`. Só esquece a anotação depois de confirmar.
    pub fn unplace(&mut self) {
        match Process::find(self.pid, self.created) {
            Ok(Some(process)) => self.unplace_in(&process),
            Ok(None) => self.sets = None,
            Err(()) => {}
        }
    }

    fn unplace_in(&mut self, process: &Process) {
        let Some(sets) = &self.sets else { return };
        if process.cpu_sets().as_ref() == Some(sets)
            && let Some(process) = process.adjust_cpu_sets()
        {
            process.set_cpu_sets(&[]);
        }
        if process.cpu_sets().is_some_and(|current| current != *sets) {
            self.sets = None;
        }
    }

    /// Anota o que subir no jogo: só o que está normal. Quem chama garante que ele
    /// não tem anti-cheat.
    pub fn plan_raise(&mut self) {
        let Ok(Some(process)) = Process::find(self.pid, self.created) else {
            return;
        };
        let normal_gpu = D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL.0;
        self.before.raised_priority =
            Some(process.priority()).filter(|&class| class == NORMAL_PRIORITY_CLASS.0);
        self.before.raised_gpu = process.gpu().filter(|&class| class == normal_gpu);
    }

    pub fn raise(&self) {
        let Ok(Some(process)) = Process::find(self.pid, self.created) else {
            return;
        };
        let Some(process) = process.adjust() else {
            return;
        };
        if self.before.raised_priority.is_some() {
            process.set_priority(RAISED_PRIORITY);
        }
        if self.before.raised_gpu.is_some() {
            process.set_gpu(RAISED_GPU);
        }
    }

    /// Ninguém escolheu os núcleos deste processo.
    pub fn is_free(&self) -> bool {
        self.sets.is_none()
            && Process::find(self.pid, self.created)
                .ok()
                .flatten()
                .and_then(|process| process.cpu_sets())
                .is_some_and(|sets| sets.is_empty())
    }

    /// Pede os núcleos anotados em `sets`. `false` se não deu.
    pub fn place(&self) -> bool {
        let Some(sets) = &self.sets else { return false };
        let Ok(Some(process)) = Process::find(self.pid, self.created) else {
            return false;
        };
        // Confere de novo: outro programa pode ter escolhido depois de `is_free`.
        process.adjust_cpu_sets().is_some_and(|process| {
            process.cpu_sets().is_some_and(|current| current.is_empty())
                && process.set_cpu_sets(sets)
        })
    }
}

/// Devolve um ajuste, se ainda for o nosso, e o esquece se voltou.
fn settle<T: Copy + PartialEq>(
    before: &mut Option<T>,
    ours: T,
    read: impl Fn() -> Option<T>,
    write: impl FnOnce(T),
) {
    let Some(value) = *before else { return };
    if read() == Some(ours) {
        write(value);
    }
    if read().is_some_and(|current| current != ours) {
        *before = None;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use windows::Win32::System::Threading::HIGH_PRIORITY_CLASS;

    use super::*;
    use crate::game_mode::cpu::two_ids;

    type State = (u32, Option<u32>, Option<(u32, u32)>, Option<i32>);

    /// Um processo próprio do teste, parado e sem janela.
    struct Idle(Child);

    impl Idle {
        fn new(class: u32) -> Self {
            const NO_WINDOW: u32 = 0x0800_0000;
            let child = Command::new("cmd.exe")
                .args(["/d", "/q", "/k"])
                .creation_flags(NO_WINDOW | class)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }

        fn process(&self) -> Process {
            Process::query(self.0.id()).unwrap()
        }

        fn plan(&self) -> Changed {
            Changed::plan(&self.process(), self.0.id(), false).unwrap()
        }

        fn state(&self) -> State {
            state(&self.process())
        }
    }

    impl Drop for Idle {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn state(p: &Process) -> State {
        (p.priority(), p.memory(), p.throttling(), p.gpu())
    }

    #[test]
    fn lowers_and_restores_exactly() {
        for class in [NORMAL_PRIORITY_CLASS.0, ABOVE_NORMAL_PRIORITY_CLASS.0] {
            let child = Idle::new(class);
            let before = child.state();
            assert_eq!(before.0, class);
            let mut plan = child.plan();
            assert_eq!(child.state(), before, "planejar não muda nada");

            assert!(plan.lower());
            let lowered = child.state();
            assert_eq!(lowered.0, LOWERED_PRIORITY);
            assert_eq!(lowered.1, Some(LOWERED_MEMORY));
            assert_eq!(lowered.2, Some((ECO, ECO)));

            assert!(plan.restore());
            assert_eq!(child.state(), before);
            assert!(plan.restore(), "repetir não faz mal");
        }
    }

    #[test]
    fn respects_changes_made_meanwhile() {
        const TIMER: u32 = 4;
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let mut plan = child.plan();
        plan.lower();
        let process = child.process().adjust().unwrap();
        process.set_priority(ABOVE_NORMAL_PRIORITY_CLASS.0);
        process.set_throttling((ECO | TIMER, ECO | TIMER));
        assert!(plan.restore());
        assert_eq!(process.priority(), ABOVE_NORMAL_PRIORITY_CLASS.0);
        // Só o nosso bit volta atrás.
        assert_eq!(process.throttling(), Some((TIMER, TIMER)));
    }

    #[test]
    fn high_priority_is_left_alone() {
        let child = Idle::new(HIGH_PRIORITY_CLASS.0);
        assert_eq!(Changed::plan(&child.process(), child.0.id(), false), None);
    }

    /// O que o Windows realmente passa de pai para filho.
    #[test]
    fn real_children_inherit_cpu_and_memory_priority() {
        let mut parent = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let pid = parent.0.id();
        let mut plan = parent.plan();
        assert!(!plan.passed_on_to(u64::MAX));
        plan.mark();
        plan.lower();
        let input = parent.0.stdin.as_mut().unwrap();
        input.write_all(b"cmd.exe /d /q /k\r\n").unwrap();
        input.flush().unwrap();
        let child = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            let entries = list()?;
            let mut children = entries.iter().filter(|e| e.parent == pid);
            children.find(|e| e.name == "cmd.exe").map(|e| e.pid)
        });
        let child_pid = child.expect("o filho não apareceu");
        let child = Process::query(child_pid).unwrap();
        let (priority, memory, throttling, _) = state(&child);
        assert_eq!(priority, LOWERED_PRIORITY);
        assert_eq!(memory, Some(LOWERED_MEMORY));
        assert_eq!(throttling, Some((0, 0)));
        assert!(plan.passed_on_to(child.created().unwrap()));
        assert!(
            !plan.passed_on_to(plan.created),
            "quem já existia não herdou"
        );

        // Sem relação com ninguém rebaixado, a prioridade baixa é escolha dele.
        let alone = Changed::plan(&child, child_pid, false).unwrap();
        assert_eq!((alone.before.priority, alone.before.memory), (None, None));
        let normal = (NORMAL_PRIORITY_CLASS.0, Some(MEMORY_PRIORITY_NORMAL.0));
        assert!(Changed::inherited(&child, child_pid).unwrap().restore());
        assert_eq!((child.priority(), child.memory()), normal);
        assert_eq!(Changed::inherited(&child, child_pid), None);
    }

    #[test]
    fn a_reused_pid_is_not_touched() {
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let before = child.state();
        let mut plan = child.plan();
        plan.created -= 1;
        assert!(!plan.lower());
        assert!(plan.restore(), "o processo anotado já terminou");
        assert_eq!(child.state(), before);
    }

    #[test]
    fn an_ended_process_needs_nothing() {
        let mut child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let mut plan = child.plan();
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        // `child` ainda segura o PID, como outro programa poderia segurar.
        assert!(plan.restore());
    }

    #[test]
    fn cpu_sets_are_applied_and_cleared() {
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let [first, second] = two_ids();
        let mut plan = child.plan();
        assert!(plan.is_free());
        plan.sets = Some(vec![first]);
        assert!(plan.place());
        assert_eq!(child.process().cpu_sets(), Some(vec![first]));
        plan.unplace();
        assert_eq!(plan.sets, None);
        assert_eq!(child.process().cpu_sets(), Some(Vec::new()));
        // Núcleos escolhidos por outro programa ficam.
        assert!(child.process().adjust().unwrap().set_cpu_sets(&[second]));
        assert!(!plan.is_free());
        plan.sets = Some(vec![first]);
        assert!(plan.restore());
        assert_eq!(child.process().cpu_sets(), Some(vec![second]));
    }

    #[test]
    fn lists_this_process() {
        let id = std::process::id();
        let entries = list().unwrap();
        let own = entries.iter().find(|e| e.pid == id).unwrap();
        let path = Process::query(id).unwrap().path().unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
        assert_eq!(own.name, name);
        assert_eq!(session_of(id), session_of(own.parent));
    }
}
