//! ScreenSearch's own CPU load and private bytes, for the throttle's self-load discount
//! (`03 §5`, `06` #161).
//!
//! The pids come from [`traits::OwnProcessIds`] on **every** sample (the app process and the
//! inference supervisor's current `llama-server` child): the sidecar is recycled every 100 to
//! 120 vision frames, so a pid captured once would go stale.
//!
//! Own busy % is `Δ(process kernel + user) / Δ(system kernel + user)` over the same interval
//! the machine figure uses. Both numerators and the denominator are summed over every logical
//! CPU (`GetSystemTimes` and `GetProcessTimes` report total CPU time), so the ratio is already
//! normalised to the whole machine and directly comparable to the machine busy %, with no
//! processor count or wall clock involved.
//!
//! A process is identified by `(pid, creation time)`, so a reused pid is a different process.
//! The figure is `None` whenever the identity set differs from the previous sample's: a new
//! sidecar has no baseline, and a vanished one took its CPU time with it. `None` means "use
//! the machine figure", the conservative reading.

/// One own process's cumulative CPU time at a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcCpu {
    pub pid: u32,
    /// Creation `FILETIME` as 100-ns ticks; with `pid` it names one process instance.
    pub created: u64,
    /// Cumulative kernel + user CPU time, 100-ns ticks, summed over all its threads.
    pub cpu: u64,
}

/// Own busy % (`0..=100`) between two readings of the own-process set, given the machine's
/// total (kernel + user) tick delta over the same interval. `None` on the first sample (no
/// `prev`), when the set of process identities changed, or when no machine time elapsed.
pub(crate) fn own_busy_pct(
    prev: Option<&[ProcCpu]>,
    now: &[ProcCpu],
    system_total_delta: u64,
) -> Option<f32> {
    let prev = prev?;
    if system_total_delta == 0 || !same_identities(prev, now) {
        return None;
    }
    let used: u64 = now
        .iter()
        .map(|current| {
            let before = prev
                .iter()
                .find(|p| p.pid == current.pid && p.created == current.created)
                .map_or(current.cpu, |p| p.cpu);
            current.cpu.saturating_sub(before)
        })
        .fold(0u64, u64::saturating_add);
    let pct = (used as f64 / system_total_delta as f64) * 100.0;
    Some((pct as f32).clamp(0.0, 100.0))
}

fn same_identities(a: &[ProcCpu], b: &[ProcCpu]) -> bool {
    let key = |set: &[ProcCpu]| {
        let mut ids: Vec<(u32, u64)> = set.iter().map(|p| (p.pid, p.created)).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    key(a) == key(b)
}

/// The own processes read at one instant: their CPU times (`None` if any listed pid could not
/// be read, so a partial set is never compared) and their summed private bytes.
pub(crate) struct OwnReading {
    pub cpu: Option<Vec<ProcCpu>>,
    pub private_bytes: u64,
}

/// Reads every pid in `pids`. Pid `0` and duplicates are ignored.
#[cfg(windows)]
pub(crate) fn read(pids: &[u32]) -> OwnReading {
    let mut unique: Vec<u32> = pids.iter().copied().filter(|pid| *pid != 0).collect();
    unique.sort_unstable();
    unique.dedup();
    let mut cpu = Some(Vec::with_capacity(unique.len()));
    let mut private_bytes = 0u64;
    for pid in unique {
        match imp::read_process(pid) {
            Some((times, private)) => {
                if let Some(list) = cpu.as_mut() {
                    list.push(times);
                }
                private_bytes = private_bytes.saturating_add(private);
            }
            None => cpu = None,
        }
    }
    OwnReading { cpu, private_bytes }
}

#[cfg(not(windows))]
pub(crate) fn read(_pids: &[u32]) -> OwnReading {
    OwnReading {
        cpu: None,
        private_bytes: 0,
    }
}

#[cfg(windows)]
mod imp {
    use super::ProcCpu;
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn ticks(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    /// CPU times and private bytes of one process, or `None` if it is gone or unqueryable.
    /// The private-bytes read is best-effort (`0` on failure); the CPU read is not.
    pub(super) fn read_process(pid: u32) -> Option<(ProcCpu, u64)> {
        // SAFETY: returns an owned handle or an error; nothing is dereferenced unsafely.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `handle` is a valid process handle with query rights; four distinct stack
        // out-pointers that are not retained past the call.
        let times =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        // SAFETY: `handle` is valid; `counters`/`cb` are a valid out-param and its size. The
        // EX struct is layout-compatible with the base counters the API writes into.
        let memory = unsafe {
            GetProcessMemoryInfo(
                handle,
                &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
                cb,
            )
        };
        // SAFETY: close the handle opened above; it is not used afterwards.
        unsafe {
            let _ = CloseHandle(handle);
        }
        times.ok()?;
        let private = if memory.is_ok() {
            counters.PrivateUsage as u64
        } else {
            0
        };
        Some((
            ProcCpu {
                pid,
                created: ticks(created),
                cpu: ticks(kernel).saturating_add(ticks(user)),
            },
            private,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, created: u64, cpu: u64) -> ProcCpu {
        ProcCpu { pid, created, cpu }
    }

    #[test]
    fn own_cpu_is_none_on_the_first_sample_and_after_a_pid_change() {
        let app = proc(10, 1, 1_000);
        // First sample: no baseline, so no figure (the arm uses the machine reading).
        assert_eq!(own_busy_pct(None, &[app], 4_000), None);
        // A stable set measures.
        let later = [proc(10, 1, 2_000)];
        assert_eq!(own_busy_pct(Some(&[app]), &later, 4_000), Some(25.0));
        // The sidecar appears: the set changed, so this interval is not measured.
        let with_sidecar = [proc(10, 1, 3_000), proc(77, 5, 50)];
        assert_eq!(own_busy_pct(Some(&later), &with_sidecar, 4_000), None);
        // The sidecar is recycled under a new pid: changed again.
        let recycled = [proc(10, 1, 3_500), proc(78, 9, 10)];
        assert_eq!(own_busy_pct(Some(&with_sidecar), &recycled, 4_000), None);
        // A reused pid with a new creation time is a different process, not a continuation.
        let reused = [proc(10, 1, 4_000), proc(78, 12, 10)];
        assert_eq!(own_busy_pct(Some(&recycled), &reused, 4_000), None);
        // Once stable again it measures the pair together.
        let stable = [proc(10, 1, 4_500), proc(78, 12, 1_510)];
        assert_eq!(own_busy_pct(Some(&reused), &stable, 4_000), Some(50.0));
    }

    #[test]
    fn own_cpu_is_normalised_to_all_logical_cpus() {
        // An 8-CPU machine over 1 000 ticks of wall time accrues 8 000 system ticks. One own
        // process pinning one core for the whole interval is 1/8 of the machine: 12.5 %, the
        // same scale as the machine busy % it is subtracted from.
        let prev = [proc(1, 1, 0)];
        let now = [proc(1, 1, 1_000)];
        assert_eq!(own_busy_pct(Some(&prev), &now, 8_000), Some(12.5));
        // Four busy threads on that machine: half of it.
        let now = [proc(1, 1, 4_000)];
        assert_eq!(own_busy_pct(Some(&prev), &now, 8_000), Some(50.0));
        // Clock-granularity overshoot cannot exceed the whole machine.
        let now = [proc(1, 1, 9_000)];
        assert_eq!(own_busy_pct(Some(&prev), &now, 8_000), Some(100.0));
    }

    #[test]
    fn no_elapsed_machine_time_is_not_a_reading() {
        let prev = [proc(1, 1, 0)];
        assert_eq!(own_busy_pct(Some(&prev), &[proc(1, 1, 10)], 0), None);
    }

    #[cfg(windows)]
    #[test]
    fn reads_this_process() {
        let reading = read(&[std::process::id(), 0, std::process::id()]);
        let cpu = reading.cpu.expect("this process is readable");
        assert_eq!(cpu.len(), 1, "pid 0 and duplicates are ignored");
        assert_eq!(cpu[0].pid, std::process::id());
        assert!(cpu[0].created > 0);
        assert!(reading.private_bytes > 0);
    }

    #[cfg(windows)]
    #[test]
    fn an_unreadable_pid_makes_the_set_unmeasurable() {
        // u32::MAX is never a live pid; a partial set must not be compared.
        let reading = read(&[std::process::id(), u32::MAX - 1]);
        assert!(reading.cpu.is_none());
    }
}
