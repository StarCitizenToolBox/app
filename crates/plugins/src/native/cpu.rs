//! The logical processors: what each is part of, and how fast it may run.

use serde_json::{Map, Value as Json};

/// What the system doesn't say stays out.
#[derive(Debug, Default, PartialEq)]
struct Processor {
    id: u32,
    /// The lowest `id` of those in the same physical core.
    core: Option<u32>,
    /// The highest frequency.
    max_mhz: Option<u32>,
    /// In its place, where only the one without a boost is known.
    base_mhz: Option<u32>,
    /// Higher is faster, and needs more power. Only Windows tells.
    class: Option<u32>,
}

/// As plugins get them, by their `id`.
pub fn processors() -> Json {
    let mut found = read();
    found.sort_by_key(|processor| processor.id);
    let json = |Processor { id, core, max_mhz, base_mhz, class }| {
        let known = [("id", Some(id)), ("core", core), ("maxMhz", max_mhz), ("baseMhz", base_mhz), ("class", class)];
        Json::Object(
            known.into_iter().filter_map(|(key, value)| Some((key.into(), value?.into()))).collect::<Map<_, _>>(),
        )
    };
    found.into_iter().map(json).collect()
}

#[cfg(target_os = "linux")]
fn read() -> Vec<Processor> {
    read_from(std::path::Path::new("/sys/devices/system/cpu"))
}

#[cfg(target_os = "linux")]
fn read_from(folder: &std::path::Path) -> Vec<Processor> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let processor = |entry: std::fs::DirEntry| {
        let id = entry.file_name().to_str()?.strip_prefix("cpu")?.parse().ok()?;
        let text = |file: &str| std::fs::read_to_string(entry.path().join(file)).ok();
        // Only those that are turned on have it: `0,8` or `0-1`.
        let siblings = text("topology/thread_siblings_list")?;
        let core = siblings.split([',', '-']).next().and_then(|first| first.trim().parse().ok());
        let khz: Option<u32> = text("cpufreq/cpuinfo_max_freq").and_then(|khz| khz.trim().parse().ok());
        let max_mhz = khz.map(|khz| khz / 1000).filter(|mhz| *mhz > 0);
        Some(Processor { id, core, max_mhz, ..Processor::default() })
    };
    entries.filter_map(processor).collect()
}

#[cfg(windows)]
fn read() -> Vec<Processor> {
    use std::collections::HashMap;
    use windows_sys::Win32::System::Power::{
        CallNtPowerInformation, PROCESSOR_POWER_INFORMATION, ProcessorInformation,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemCpuSetInformation;
    use windows_sys::Win32::System::SystemInformation::{CpuSetInformation, SYSTEM_CPU_SET_INFORMATION};

    let count = std::thread::available_parallelism().map_or(64, |count| count.get().max(64));
    let mut powers = vec![PROCESSOR_POWER_INFORMATION::default(); count];
    let bytes = (powers.len() * size_of::<PROCESSOR_POWER_INFORMATION>()) as u32;
    // SAFETY: writes at most `bytes` to `powers`, plain numbers.
    let status =
        unsafe { CallNtPowerInformation(ProcessorInformation, std::ptr::null(), 0, powers.as_mut_ptr().cast(), bytes) };
    let speeds = powers.iter().filter(|power| status == 0 && power.MaxMhz > 0);
    let speeds: HashMap<u32, u32> = speeds.map(|power| (power.Number, power.MaxMhz)).collect();

    const ENTRY: usize = size_of::<SYSTEM_CPU_SET_INFORMATION>();
    let mut needed = 0;
    // SAFETY: without a buffer it only says how large one has to be.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut needed, std::ptr::null_mut(), 0) };
    let mut sets = vec![SYSTEM_CPU_SET_INFORMATION::default(); (needed as usize).div_ceil(ENTRY)];
    let bytes = (sets.len() * ENTRY) as u32;
    // SAFETY: writes at most `bytes` to `sets`.
    let known = unsafe { GetSystemCpuSetInformation(sets.as_mut_ptr(), bytes, &mut needed, std::ptr::null_mut(), 0) };
    let mut processors = Vec::new();
    for set in sets.iter().filter(|set| known != 0 && set.Size as usize == ENTRY && set.Type == CpuSetInformation) {
        // SAFETY: the type says that it is this one.
        let set = unsafe { set.Anonymous.CpuSet };
        let first = u32::from(set.Group) * 64;
        let id = first + u32::from(set.LogicalProcessorIndex);
        let core = Some(first + u32::from(set.CoreIndex));
        let class = Some(set.EfficiencyClass.into());
        processors.push(Processor { id, core, class, ..Processor::default() });
    }
    if processors.is_empty() {
        processors = speeds.keys().map(|id| Processor { id: *id, ..Processor::default() }).collect();
    }
    for processor in &mut processors {
        processor.base_mhz = speeds.get(&processor.id).copied();
    }
    let ids: Vec<_> = processors.iter().map(|processor| processor.id).collect();
    // On a thread that ends: where it may run is changed.
    let highest = std::thread::spawn(move || ids.into_iter().map(highest).collect::<Vec<_>>());
    with_highest(processors, &highest.join().unwrap_or_default())
}

/// What the processor itself says is its highest frequency.
#[cfg(all(windows, target_arch = "x86_64"))]
fn highest(id: u32) -> Option<u32> {
    use std::arch::x86_64::__cpuid;
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadGroupAffinity};
    const FREQUENCIES: u32 = 0x16;
    let place = GROUP_AFFINITY { Mask: 1 << (id % 64), Group: (id / 64) as u16, Reserved: [0; 3] };
    // SAFETY: only says where this thread runs: on that processor when it returns.
    if unsafe { SetThreadGroupAffinity(GetCurrentThread(), &place, std::ptr::null_mut()) } == 0 {
        return None;
    }
    #[allow(unused_unsafe, reason = "safe in newer compilers")]
    // SAFETY: every x86-64 processor has the instruction.
    let leaf = |number| unsafe { __cpuid(number) };
    let known = leaf(0).eax >= FREQUENCIES;
    known.then(|| leaf(FREQUENCIES).ebx & 0xFFFF).filter(|mhz| *mhz > 0)
}

#[cfg(all(windows, not(target_arch = "x86_64")))]
fn highest(_id: u32) -> Option<u32> {
    None
}

/// Takes the frequencies that the processors say are their highest, for all or
/// for none. A virtual machine may make them up: they have to differ where the
/// processors do, and be no lower than without a boost.
#[cfg(any(windows, test))]
fn with_highest(mut processors: Vec<Processor>, highest: &[Option<u32>]) -> Vec<Processor> {
    let Some(highest) = highest.iter().copied().collect::<Option<Vec<_>>>() else { return processors };
    let kinds = processors.windows(2).any(|two| two[0].class != two[1].class);
    let too_low = processors.iter().zip(&highest).any(|(processor, mhz)| processor.base_mhz > Some(*mhz));
    let all_equal = highest.windows(2).all(|two| two[0] == two[1]);
    if highest.len() != processors.len() || too_low || (kinds && all_equal) {
        return processors;
    }
    for (processor, mhz) in processors.iter_mut().zip(highest) {
        (processor.max_mhz, processor.base_mhz) = (Some(mhz), None);
    }
    processors
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read() -> Vec<Processor> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{Processor, with_highest};

    /// With each class and frequency without a boost.
    fn processors(each: &[(u32, u32)]) -> Vec<Processor> {
        let processor = |(id, (class, base)): (usize, &(u32, u32))| Processor {
            id: id as u32,
            class: Some(*class),
            base_mhz: Some(*base),
            ..Processor::default()
        };
        each.iter().enumerate().map(processor).collect()
    }

    #[test]
    fn the_highest_frequency_is_taken_for_all_processors() {
        // Core i9-13900K.
        let found = with_highest(processors(&[(1, 3000), (1, 3000), (0, 2200)]), &[Some(5800), Some(5800), Some(4300)]);
        assert_eq!(found.iter().map(|one| one.max_mhz).collect::<Vec<_>>(), [Some(5800), Some(5800), Some(4300)]);
        assert!(found.iter().all(|one| one.base_mhz.is_none()));
        let equal = with_highest(processors(&[(0, 3600), (0, 3600)]), &[Some(4900), Some(4900)]);
        assert!(equal.iter().all(|one| one.max_mhz == Some(4900)));
    }

    #[test]
    fn what_cannot_be_true_is_not_taken() {
        let two = || processors(&[(1, 3000), (0, 2200)]);
        for highest in [
            // Nothing from one, two kinds that are equal, lower than without a boost, one is missing.
            &[Some(5800), None][..],
            &[Some(5800), Some(5800)],
            &[Some(2900), Some(2400)],
            &[Some(5800)],
            &[],
        ] {
            assert_eq!(with_highest(two(), highest), two(), "{highest:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn processors_say_what_is_known_of_them() {
        use super::read_from;
        let folder = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = folder.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("cpu0/topology/thread_siblings_list", "0,8\n");
        write("cpu0/cpufreq/cpuinfo_max_freq", "5053377\n");
        write("cpu8/topology/thread_siblings_list", "0,8\n");
        write("cpu9/topology/thread_siblings_list", "9\n");
        // Turned off, and not a processor.
        write("cpu10/online", "0\n");
        write("cpufreq/policy0/x", "");
        let mut found = read_from(folder.path());
        found.sort_by_key(|processor| processor.id);
        let processor = |id, core, max_mhz| Processor { id, core: Some(core), max_mhz, ..Processor::default() };
        assert_eq!(found, [processor(0, 0, Some(5053)), processor(8, 0, None), processor(9, 9, None)]);
    }
}
