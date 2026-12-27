//! Topologia do processador: qual CCD tem o 3D V-Cache.

use windows::Win32::System::SystemInformation::{
    CACHE_RELATIONSHIP, CpuSetInformation, GetLogicalProcessorInformationEx,
    GetSystemCpuSetInformation, RelationCache, SYSTEM_CPU_SET_INFORMATION,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};

/// O CCD com V-Cache tem 96 MB ou mais; nenhum outro L3 de consumo passa disto.
const VCACHE_MIN: u32 = 64 * 1024 * 1024;
const PARKED: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cpu {
    id: u32,
    group: u16,
    index: u8,
    /// Mais alto é preferido pelo Windows.
    class: u8,
    parked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct L3 {
    size: u32,
    group: u16,
    mask: u64,
}

/// Os CPU Sets de um Ryzen X3D em que só parte dos núcleos tem V-Cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitCache {
    pub cache: Vec<u32>,
    pub other: Vec<u32>,
}

impl SplitCache {
    /// `None` em qualquer processador em que os núcleos alcançam o mesmo cache:
    /// Intel, Ryzen de um CCD e X3D com V-Cache nos dois.
    pub fn detect() -> Option<Self> {
        split(&l3_caches(), &cpus())
    }

    /// O Windows e o driver da AMD já mandam o trabalho para o V-Cache: o outro
    /// CCD está estacionado ou é o menos preferido. `None` se ele não informar.
    pub fn steered_by_windows(&self) -> Option<bool> {
        steered(self, &cpus())
    }
}

fn split(caches: &[L3], cpus: &[Cpu]) -> Option<SplitCache> {
    let largest = caches.iter().map(|l3| l3.size).max()?;
    let smallest = caches.iter().map(|l3| l3.size).min()?;
    if largest < VCACHE_MIN || largest < smallest.saturating_mul(2) {
        return None;
    }
    let (cache, other): (Vec<_>, Vec<_>) = cpus.iter().partition(|cpu| {
        caches
            .iter()
            .any(|l3| l3.size == largest && l3.group == cpu.group && l3.mask >> cpu.index & 1 == 1)
    });
    let ids = |cpus: Vec<&Cpu>| cpus.into_iter().map(|cpu| cpu.id).collect::<Vec<_>>();
    let split = SplitCache {
        cache: ids(cache),
        other: ids(other),
    };
    (!split.cache.is_empty() && !split.other.is_empty()).then_some(split)
}

fn steered(split: &SplitCache, cpus: &[Cpu]) -> Option<bool> {
    let of = |ids: &[u32]| -> Vec<Cpu> {
        let cpus = cpus.iter().filter(|cpu| ids.contains(&cpu.id));
        cpus.copied().collect()
    };
    let (cache, other) = (of(&split.cache), of(&split.other));
    let best = |cpus: &[Cpu]| cpus.iter().map(|cpu| cpu.class).max();
    let (on_cache, on_other) = (best(&cache)?, best(&other)?);
    Some(other.iter().all(|cpu| cpu.parked) || on_cache > on_other)
}

fn cpus() -> Vec<Cpu> {
    let mut length = 0;
    // SAFETY: a primeira chamada só mede; a segunda recebe um buffer desse tamanho,
    // alinhado a 8 bytes.
    let buffer = unsafe {
        let _ = GetSystemCpuSetInformation(None, 0, &mut length, None, None);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        let data = buffer.as_mut_ptr().cast();
        if !GetSystemCpuSetInformation(Some(data), length, &mut length, None, None).as_bool() {
            return Vec::new();
        }
        buffer
    };
    let mut cpus = Vec::new();
    for_each_record(&buffer, length, false, |record, size| {
        if size < size_of::<SYSTEM_CPU_SET_INFORMATION>() {
            return;
        }
        // SAFETY: o registro tem o tamanho da struct, e o tipo diz qual união vale.
        unsafe {
            let info = record.cast::<SYSTEM_CPU_SET_INFORMATION>().read_unaligned();
            if info.Type == CpuSetInformation {
                let cpu = info.Anonymous.CpuSet;
                cpus.push(Cpu {
                    id: cpu.Id,
                    group: cpu.Group,
                    index: cpu.LogicalProcessorIndex,
                    class: cpu.Anonymous2.SchedulingClass,
                    parked: cpu.Anonymous1.AllFlags & PARKED != 0,
                });
            }
        }
    });
    cpus
}

fn l3_caches() -> Vec<L3> {
    let mut length = 0;
    // SAFETY: como em `cpus`.
    let buffer = unsafe {
        let _ = GetLogicalProcessorInformationEx(RelationCache, None, &mut length);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        let data = buffer.as_mut_ptr().cast();
        if GetLogicalProcessorInformationEx(RelationCache, Some(data), &mut length).is_err() {
            return Vec::new();
        }
        buffer
    };
    let header = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let mut caches = Vec::new();
    for_each_record(&buffer, length, true, |record, size| {
        if size < header + size_of::<CACHE_RELATIONSHIP>() {
            return;
        }
        // SAFETY: só pedimos `RelationCache`, e o registro contém a struct inteira.
        unsafe {
            let cache = record
                .add(header)
                .cast::<CACHE_RELATIONSHIP>()
                .read_unaligned();
            if cache.Level == 3 {
                let affinity = cache.Anonymous.GroupMask;
                caches.push(L3 {
                    size: cache.CacheSize,
                    group: affinity.Group,
                    mask: affinity.Mask as u64,
                });
            }
        }
    });
    caches
}

/// Percorre registros de tamanho variável. O `u32` do tamanho é o primeiro campo
/// ou, com `after_kind`, o segundo.
fn for_each_record(
    buffer: &[u64],
    length: u32,
    after_kind: bool,
    mut visit: impl FnMut(*const u8, usize),
) {
    let length = (length as usize).min(size_of_val(buffer));
    let start = buffer.as_ptr().cast::<u8>();
    let mut offset = 0;
    while offset + 8 <= length {
        // SAFETY: `offset + 8 <= length`, dentro do buffer.
        let record = unsafe { start.add(offset) };
        // SAFETY: idem; o campo ocupa os bytes 0..4 ou 4..8 do registro.
        let size = unsafe { record.cast::<u32>().add(after_kind.into()).read_unaligned() } as usize;
        if size < 8 || size > length - offset {
            break;
        }
        visit(record, size);
        offset += size;
    }
}

/// Dois CPU Sets que existem neste computador.
#[cfg(test)]
pub fn two_ids() -> [u32; 2] {
    let cpus = cpus();
    [cpus[0].id, cpus[1].id]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u32 = 1024 * 1024;

    fn l3(size: u32, mask: u64) -> L3 {
        L3 {
            size: size * MB,
            group: 0,
            mask,
        }
    }

    fn machine(count: u8, class: impl Fn(u8) -> u8, parked: impl Fn(u8) -> bool) -> Vec<Cpu> {
        (0..count)
            .map(|index| Cpu {
                id: 256 + u32::from(index),
                group: 0,
                index,
                class: class(index),
                parked: parked(index),
            })
            .collect()
    }

    #[test]
    fn finds_the_vcache_ccd_wherever_it_is() {
        let cpus = machine(32, |_| 0, |_| false);
        let found = split(&[l3(96, 0xFFFF), l3(32, 0xFFFF_0000)], &cpus).unwrap();
        assert_eq!(found.cache, (256..272).collect::<Vec<_>>());
        assert_eq!(found.other, (272..288).collect::<Vec<_>>());
        let found = split(&[l3(32, 0xFFFF), l3(96, 0xFFFF_0000)], &cpus).unwrap();
        assert_eq!(found.cache, (272..288).collect::<Vec<_>>());
    }

    #[test]
    fn other_processors_are_left_alone() {
        let cpus = machine(16, |_| 0, |_| false);
        for caches in [
            &[][..],                         // sem L3 informado
            &[l3(6, 0xFF)],                  // Intel antigo de 4 núcleos
            &[l3(96, 0xFFFF)],               // X3D de um CCD
            &[l3(32, 0xFF), l3(32, 0xFF00)], // Ryzen de dois CCDs
            &[l3(96, 0xFF), l3(96, 0xFF00)], // V-Cache nos dois
            &[l3(16, 0xFF), l3(8, 0xFF00)],  // Zen 5 com Zen 5c
        ] {
            assert_eq!(split(caches, &cpus), None, "{caches:?}");
        }
    }

    #[test]
    fn recognizes_when_windows_already_steers() {
        let split = SplitCache {
            cache: (256..272).collect(),
            other: (272..288).collect(),
        };
        let on_cache = |i: u8| i < 16;
        // Medido em um 9950X3D: sem jogo, o Windows prefere o CCD sem V-Cache.
        let idle = machine(32, |i| if on_cache(i) { 7 } else { 14 }, |_| false);
        assert_eq!(steered(&split, &idle), Some(false));
        // Com o PUBG em foco, ele inverte e estaciona o outro.
        let game = machine(32, |i| if on_cache(i) { 14 } else { 7 }, |i| !on_cache(i));
        assert_eq!(steered(&split, &game), Some(true));
        let equal = machine(32, |_| 5, |_| false);
        assert_eq!(steered(&split, &equal), Some(false));
        assert_eq!(steered(&split, &[]), None);
    }

    #[test]
    fn reads_this_machine() {
        let cpus = cpus();
        assert!(!cpus.is_empty());
        if let Some(split) = SplitCache::detect() {
            assert_eq!(split.cache.len() + split.other.len(), cpus.len());
        }
    }
}
