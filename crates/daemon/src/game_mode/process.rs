//! Consulta e ajuste de processos, sempre com o menor acesso possível.

use std::ffi::c_void;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL,
    D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL, D3DKMTGetProcessSchedulingPriorityClass,
    D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetPriorityClass,
    GetProcessDefaultCpuSets, GetProcessInformation, GetProcessTimes, MEMORY_PRIORITY_INFORMATION,
    MEMORY_PRIORITY_LOW, NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_ACCESS_RIGHTS,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION_CLASS, PROCESS_NAME_WIN32,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    PROCESS_SET_LIMITED_INFORMATION, ProcessMemoryPriority, ProcessPowerThrottling,
    QueryFullProcessImageNameW, SetPriorityClass, SetProcessDefaultCpuSets, SetProcessInformation,
};
use windows::core::{Owned, PWSTR};

const ECO: u32 = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;

/// Um processo na lista do Windows. Montá-la não abre nenhum deles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    pub parent: u32,
    /// Nome do executável em minúsculas.
    pub name: String,
}

pub fn list() -> Vec<Entry> {
    let mut entries = Vec::new();
    // SAFETY: `dwSize` preenchido como a API exige; o handle é fechado por `Owned`.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return entries;
        };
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
    entries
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
        Self::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
    }

    fn adjust(pid: u32) -> Option<Self> {
        Self::open(
            pid,
            PROCESS_QUERY_LIMITED_INFORMATION
                | PROCESS_SET_INFORMATION
                | PROCESS_SET_LIMITED_INFORMATION,
        )
    }

    /// Só para CPU Sets.
    pub fn place(pid: u32) -> Option<Self> {
        Self::open(
            pid,
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_LIMITED_INFORMATION,
        )
    }

    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Self> {
        // SAFETY: o handle novo é fechado por `Owned`.
        unsafe {
            OpenProcess(access, false, pid)
                .ok()
                .map(|h| Self(Owned::new(h)))
        }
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

    pub fn cpu_sets(&self) -> Vec<u32> {
        let mut count = 0;
        // SAFETY: a primeira chamada só mede; o buffer da segunda tem esse tamanho.
        unsafe {
            let _ = GetProcessDefaultCpuSets(*self.0, None, &mut count);
            let mut ids = vec![0; count as usize];
            let read = count == 0
                || GetProcessDefaultCpuSets(*self.0, Some(&mut ids), &mut count).as_bool();
            if read { ids } else { Vec::new() }
        }
    }

    /// Preferência, e não prisão: o Windows ainda pode usar outros núcleos. Vazio
    /// devolve a escolha a ele.
    pub fn set_cpu_sets(&self, ids: &[u32]) -> bool {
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

    fn gpu(&self) -> Option<i32> {
        let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
        // SAFETY: ponteiro válido durante a chamada.
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(*self.0, &mut class) }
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

/// O que mudar em um processo de segundo plano. `None` fica como está; nas
/// anotações, é o valor de antes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Levels {
    priority: Option<u32>,
    memory: Option<u32>,
    throttling: Option<(u32, u32)>,
    gpu: Option<i32>,
}

const LOWERED_PRIORITY: u32 = BELOW_NORMAL_PRIORITY_CLASS.0;
const LOWERED_MEMORY: u32 = MEMORY_PRIORITY_LOW.0;
const LOWERED_GPU: i32 = D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL.0;

/// Um processo rebaixado e como devolvê-lo ao que era.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lowered {
    pub pid: u32,
    pub created: u64,
    before: Levels,
    /// Recebeu CPU Sets nossos; antes não tinha nenhum.
    #[serde(default)]
    pub moved: bool,
}

impl Lowered {
    /// Lê o estado atual, sem mudar nada. `parent` é o processo rebaixado que
    /// criou este: o filho nasce com valores nossos, e os de antes são os do pai.
    pub fn plan(pid: u32, parent: Option<&Self>) -> Option<Self> {
        let process = Process::adjust(pid)?;
        let created = process.created()?;
        let inherited = parent.filter(|p| p.created <= created).map(|p| p.before);
        let inherited = inherited.unwrap_or_default();

        let priority = match process.priority() {
            LOWERED_PRIORITY => inherited.priority,
            class if class == NORMAL_PRIORITY_CLASS.0 => Some(class),
            class if class == ABOVE_NORMAL_PRIORITY_CLASS.0 => Some(class),
            // Alta ou tempo real é escolha de quem precisa (áudio, entrada).
            _ => None,
        };
        let memory = match process.memory() {
            Some(LOWERED_MEMORY) => inherited.memory,
            Some(memory) if memory > LOWERED_MEMORY => Some(memory),
            _ => None,
        };
        let throttling = match process.throttling() {
            Some((control, state)) if control & ECO == 0 => Some((control, state)),
            Some((_, state)) if state & ECO != 0 => inherited.throttling,
            // O programa pediu para nunca ser limitado, ou o Windows não informa.
            _ => None,
        };
        let gpu = match process.gpu() {
            Some(LOWERED_GPU) => inherited.gpu,
            Some(class) if class == D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL.0 => Some(class),
            _ => None,
        };
        let before = Levels {
            priority,
            memory,
            throttling,
            gpu,
        };
        (before != Levels::default()).then_some(Self {
            pid,
            created,
            before,
            moved: false,
        })
    }

    #[cfg(test)]
    pub fn uses_gpu(&self) -> bool {
        self.before.gpu.is_some()
    }

    /// `None` se o processo terminou, mesmo que o PID já seja de outro.
    fn open(&self) -> Option<Process> {
        Process::adjust(self.pid).filter(|p| p.created() == Some(self.created))
    }

    pub fn lower(&self) {
        let Some(process) = self.open() else { return };
        if self.before.priority.is_some() {
            process.set_priority(LOWERED_PRIORITY);
        }
        if self.before.memory.is_some() {
            process.set_memory(LOWERED_MEMORY);
        }
        if let Some((control, state)) = self.before.throttling {
            process.set_throttling((control | ECO, state | ECO));
        }
        if self.before.gpu.is_some() {
            process.set_gpu(LOWERED_GPU);
        }
    }

    /// Devolve só o que ainda está como deixamos: o que o próprio programa mudou
    /// nesse meio-tempo é dele.
    pub fn restore(&self, other_ccd: Option<&[u32]>) {
        let Some(process) = self.open() else { return };
        if let Some(priority) = self.before.priority
            && process.priority() == LOWERED_PRIORITY
        {
            process.set_priority(priority);
        }
        if let Some(memory) = self.before.memory
            && process.memory() == Some(LOWERED_MEMORY)
        {
            process.set_memory(memory);
        }
        if let Some((control, state)) = self.before.throttling
            && process.throttling() == Some((control | ECO, state | ECO))
        {
            process.set_throttling((control, state));
        }
        if let Some(gpu) = self.before.gpu
            && process.gpu() == Some(LOWERED_GPU)
        {
            process.set_gpu(gpu);
        }
        if self.moved && other_ccd.is_some_and(|ids| process.cpu_sets() == ids) {
            process.set_cpu_sets(&[]);
        }
    }

    /// Leva para `ids`, se ninguém escolheu outros núcleos, ou desfaz.
    pub fn place(&self, ids: &[u32], there: bool) {
        let Some(process) = self.open() else { return };
        let current = process.cpu_sets();
        if there && current.is_empty() {
            process.set_cpu_sets(ids);
        } else if !there && current == ids {
            process.set_cpu_sets(&[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};

    use super::*;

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

        fn levels(&self) -> State {
            let p = Process::adjust(self.0.id()).unwrap();
            (p.priority(), p.memory(), p.throttling(), p.gpu())
        }
    }

    impl Drop for Idle {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn lowers_and_restores_exactly() {
        for class in [NORMAL_PRIORITY_CLASS.0, ABOVE_NORMAL_PRIORITY_CLASS.0] {
            let child = Idle::new(class);
            let before = child.levels();
            assert_eq!(before.0, class);
            let plan = Lowered::plan(child.0.id(), None).unwrap();
            assert_eq!(child.levels(), before, "planejar não muda nada");

            plan.lower();
            let lowered = child.levels();
            assert_eq!(lowered.0, LOWERED_PRIORITY);
            assert_eq!(lowered.1, Some(LOWERED_MEMORY));
            assert_eq!(lowered.2, Some((ECO, ECO)));
            eprintln!("GPU: {:?} -> {:?}", before.3, lowered.3);

            plan.restore(None);
            assert_eq!(child.levels(), before);
        }
    }

    #[test]
    fn respects_changes_made_meanwhile_and_high_priority() {
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let plan = Lowered::plan(child.0.id(), None).unwrap();
        plan.lower();
        let process = Process::adjust(child.0.id()).unwrap();
        process.set_priority(ABOVE_NORMAL_PRIORITY_CLASS.0);
        plan.restore(None);
        assert_eq!(process.priority(), ABOVE_NORMAL_PRIORITY_CLASS.0);

        const HIGH: u32 = 0x80;
        let child = Idle::new(HIGH);
        let plan = Lowered::plan(child.0.id(), None).unwrap();
        plan.lower();
        assert_eq!(child.levels().0, HIGH);
    }

    #[test]
    fn a_child_born_lowered_goes_back_to_what_the_parent_was() {
        let parent = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let parent = Lowered::plan(parent.0.id(), None).unwrap();
        let child = Idle::new(LOWERED_PRIORITY);
        // Sem relação com ninguém rebaixado, a prioridade baixa é escolha dele.
        let alone = Lowered::plan(child.0.id(), None).unwrap();
        assert_eq!(alone.before.priority, None);
        let plan = Lowered::plan(child.0.id(), Some(&parent)).unwrap();
        plan.lower();
        plan.restore(None);
        assert_eq!(child.levels().0, NORMAL_PRIORITY_CLASS.0);
    }

    #[test]
    fn a_reused_pid_is_not_touched() {
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let mut plan = Lowered::plan(child.0.id(), None).unwrap();
        plan.created -= 1;
        plan.lower();
        assert_eq!(child.levels().0, NORMAL_PRIORITY_CLASS.0);
    }

    #[test]
    fn cpu_sets_are_applied_and_cleared() {
        let child = Idle::new(NORMAL_PRIORITY_CLASS.0);
        let plan = Lowered::plan(child.0.id(), None).unwrap();
        let process = Process::place(child.0.id()).unwrap();
        assert!(process.cpu_sets().is_empty());
        let first = [256]; // o primeiro CPU Set do Windows
        plan.place(&first, true);
        assert_eq!(process.cpu_sets(), first);
        plan.place(&first, false);
        assert!(process.cpu_sets().is_empty());
        // Núcleos escolhidos por outro programa ficam.
        assert!(process.set_cpu_sets(&first));
        plan.place(&[257], true);
        plan.place(&[257], false);
        assert_eq!(process.cpu_sets(), first);
    }

    #[test]
    fn lists_this_process() {
        let id = std::process::id();
        let entries = list();
        let own = entries.iter().find(|e| e.pid == id).unwrap();
        let path = Process::query(id).unwrap().path().unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
        assert_eq!(own.name, name);
        assert_eq!(session_of(id), session_of(own.parent));
    }
}
