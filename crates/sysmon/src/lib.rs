//! `sysmon` — the Windows-native system-pressure probe for the smart enrichment throttle
//! (`03 §5/§8`, `docs/0.2.0.md` former PR5).
//!
//! Reads whole-machine CPU busy % (`GetSystemTimes`), GPU utilization (PDH
//! `\GPU Engine(*)\Utilization Percentage`) and memory pressure (`GlobalMemoryStatusEx`
//! physical usage + `GetPerformanceInfo` host commit charge) and exposes them through
//! [`traits::PressureProbe`]. The kernel forbids `unsafe`, so this crate owns the only
//! Win32 here and the composition root injects it as `dyn PressureProbe` — the same seam
//! as `capture`'s `IdleSource` (`03 §2`).
//!
//! It also reports ScreenSearch's own CPU busy % and private bytes (`own`): the app process and
//! its current `llama-server` child, whose pids come from an injected
//! [`traits::OwnProcessIds`] on every sample. The throttle's CPU arm discounts that own load
//! (`03 §5`, `06` #161); the memory arms stay whole-machine.
//!
//! The probe is **stateful** (CPU busy % is a delta between two `GetSystemTimes` readings;
//! GPU is a PDH rate counter needing repeated collects on one open query) and
//! **infallible by contract** — a failed read degrades to a truthful sample, never an
//! error.

use std::sync::{Arc, Mutex};

use traits::{OwnProcessIds, PressureProbe, PressureSample};

mod cpu;
mod gpu;
mod mem;
mod own;

use cpu::CpuTimes;
use gpu::GpuProbe;

/// The native CPU+GPU+memory pressure probe. Construct once via [`native_probe`]; sampling
/// is cheap (system counters, no allocations) and serialized behind a `Mutex` since the
/// trait samples through `&self` while the CPU and GPU readings are stateful.
struct NativeProbe {
    state: Mutex<ProbeState>,
    /// Cached so [`PressureProbe::gpu_monitored`] answers without locking or sampling.
    gpu_monitored: bool,
    /// Who counts as "own load"; read on every sample (the sidecar pid changes).
    own: Arc<dyn OwnProcessIds>,
}

struct ProbeState {
    prev_cpu: Option<CpuTimes>,
    /// Last good CPU %, returned when a single `GetSystemTimes` delta can't be formed.
    last_cpu_pct: f32,
    gpu: GpuProbe,
    /// The own-process CPU times read with `prev_cpu`, or `None` when that read was partial.
    prev_own: Option<Vec<own::ProcCpu>>,
}

impl NativeProbe {
    fn new(own: Arc<dyn OwnProcessIds>) -> Self {
        let gpu = GpuProbe::new();
        let gpu_monitored = gpu.monitored();
        // Prime the CPU baselines (machine and own processes, read together) so the first
        // real sample can form both deltas.
        let prev_cpu = cpu::read_times();
        let prev_own = own::read(&own.pids()).cpu;
        NativeProbe {
            state: Mutex::new(ProbeState {
                prev_cpu,
                last_cpu_pct: 0.0,
                gpu,
                prev_own,
            }),
            gpu_monitored,
            own,
        }
    }
}

impl PressureProbe for NativeProbe {
    fn sample(&self) -> PressureSample {
        let mut st = self.state.lock().expect("sysmon probe lock poisoned");
        // The pid list is re-read every sample (trap 17: the sidecar is recycled), and the own
        // processes are read right beside the machine counters so both deltas cover the same
        // interval.
        let pids = self.own.pids();
        let machine_now = cpu::read_times();
        let own_now = own::read(&pids);
        let (cpu_pct, machine_delta) = match machine_now {
            Some(now) => {
                let pct = st
                    .prev_cpu
                    .and_then(|prev| cpu::busy_pct(prev, now))
                    .unwrap_or(st.last_cpu_pct);
                let delta = st.prev_cpu.map_or(0, |prev| cpu::total_delta(prev, now));
                st.prev_cpu = Some(now);
                st.last_cpu_pct = pct;
                (pct, delta)
            }
            None => (st.last_cpu_pct, 0),
        };
        let self_cpu_pct = match &own_now.cpu {
            Some(current) => own::own_busy_pct(st.prev_own.as_deref(), current, machine_delta),
            None => None,
        };
        st.prev_own = own_now.cpu;
        let gpu_pct = st.gpu.sample();
        let gpu_monitored = st.gpu.monitored();
        // Memory readings are stateless (two cheap syscalls), so they are read fresh every
        // tick. A failure reports the honest "not monitored" state instead of a zero.
        let memory = mem::read();
        PressureSample {
            cpu_pct,
            gpu_pct,
            gpu_monitored,
            mem_used_pct: memory.map_or(0.0, |m| m.used_pct),
            commit_pct: memory.map_or(0.0, |m| m.commit_pct),
            avail_phys_mb: memory.map_or(0, |m| m.avail_phys_mb),
            commit_charge_mb: memory.map_or(0, |m| m.commit_charge_mb),
            commit_limit_mb: memory.map_or(0, |m| m.commit_limit_mb),
            mem_monitored: memory.is_some(),
            self_cpu_pct,
            self_private_mb: own_now.private_bytes / (1024 * 1024),
            sampled_at: now_ms(),
        }
    }

    fn gpu_monitored(&self) -> bool {
        self.gpu_monitored
    }

    fn mem_monitored(&self) -> bool {
        // No latch: the memory counters are either readable right now or they are not.
        mem::read().is_some()
    }
}

/// Builds the native pressure probe (opens PDH + primes the CPU baselines) and returns it
/// as a `dyn PressureProbe` for the kernel. `own` names ScreenSearch's own processes for the
/// self-load figures and is consulted on every sample. Logs once whether the GPU is
/// monitored.
pub fn native_probe(own: Arc<dyn OwnProcessIds>) -> Arc<dyn PressureProbe> {
    let probe = NativeProbe::new(own);
    tracing::info!(
        gpu_monitored = probe.gpu_monitored,
        "sysmon pressure probe initialized"
    );
    Arc::new(probe)
}

/// Current unix time in milliseconds (the kernel's clock unit, `03 §4`).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ThisProcess;
    impl OwnProcessIds for ThisProcess {
        fn pids(&self) -> Vec<u32> {
            vec![std::process::id()]
        }
    }

    #[test]
    fn sample_is_well_formed() {
        // The probe is infallible: a sample always lands with CPU in range and a
        // gpu_monitored flag consistent with gpu_pct (Some iff monitored is plausible).
        let probe = native_probe(Arc::new(ThisProcess));
        // Let the system clock tick past its ~15.6 ms granularity, so the machine delta the
        // own figure is divided by is non-zero (a zero delta is "no reading", by design).
        std::thread::sleep(std::time::Duration::from_millis(200));
        let s = probe.sample();
        assert!(
            (0.0..=100.0).contains(&s.cpu_pct),
            "cpu out of range: {s:?}"
        );
        if let Some(g) = s.gpu_pct {
            assert!((0.0..=100.0).contains(&g), "gpu out of range: {s:?}");
        }
        // The memory arm is infallible too: either a plausible reading or the honest
        // "not monitored" state with zeroed fields, never a partial one.
        assert!(
            (0.0..=100.0).contains(&s.mem_used_pct),
            "mem out of range: {s:?}"
        );
        assert!(
            (0.0..=100.0).contains(&s.commit_pct),
            "commit out of range: {s:?}"
        );
        if s.mem_monitored {
            assert!(s.commit_limit_mb > 0, "monitored with no limit: {s:?}");
            assert!(
                s.commit_charge_mb <= s.commit_limit_mb,
                "charge exceeds limit: {s:?}"
            );
        } else {
            assert_eq!(s.commit_limit_mb, 0, "unmonitored with a limit: {s:?}");
        }
        // gpu_monitored() must agree with the per-sample flag.
        assert_eq!(probe.gpu_monitored(), s.gpu_monitored);
        // The own process set (this test process) is stable since the primed baseline, so
        // the self-load figure is measured, in range, and private bytes are reported.
        let own = s
            .self_cpu_pct
            .expect("a stable own-process set is measured");
        assert!((0.0..=100.0).contains(&own), "own cpu out of range: {s:?}");
        assert!(s.self_private_mb > 0, "own private bytes missing: {s:?}");
    }
}
