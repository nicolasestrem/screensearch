//! The smart enrichment throttle (`docs/0.2.0.md` former PR5, `07` #49): a pure,
//! testable level state machine plus the kernel governor loop that drives it.
//!
//! Under sustained CPU/GPU/**memory** pressure the throttle steps the worker pool down a
//! level at a time — L1 pauses `vision_tag`, L2 additionally floors `embed_text`
//! concurrency — and steps back up as pressure recovers. Capture / OCR / storage are
//! structurally outside the worker pool and never throttle (`03 §5`).
//!
//! CPU/GPU pressure sees a busy machine; host memory additionally sees a machine
//! short of RAM while ScreenSearch itself is idle. The probe combines physical
//! usage from `GlobalMemoryStatusEx` with system commit from `GetPerformanceInfo`.
//! An unavailable memory reading contributes nothing (`mem_monitored = false`).
//!
//! **Self-load (`03 §5`, `06` #161).** The CPU arm compares *external* busy % — the machine
//! figure minus ScreenSearch's own processes (the app and its `llama-server` child) over the
//! same interval, floored at 0 — so the app's own vision batches cannot throttle themselves.
//! An unmeasured own figure (`self_cpu_pct = None`) falls back to the machine figure. The GPU
//! arm has no per-process attribution and is unchanged; the memory arms stay whole-machine,
//! because memory the sidecar keeps resident is real pressure on the user's machine.
//!
//! Level 2 can additionally ask the [`PressureRelief`] hook to free the resident inference
//! model — VRAM and committed RAM are the resources a memory-starved machine actually needs
//! back. Relief comes from the **memory arm only**: on the transition into L2 when the memory
//! arm is hot in that sample, or, while L2 holds without relief, on the first sample in which
//! the memory arm turns hot. At most one relief per level-2 episode (entry into L2 until the
//! level leaves L2), so a long starvation window cannot become a kill/reload loop. After a
//! relief that released a model, background `vision_tag` and `session_summarize` claims stay
//! closed for [`RELIEF_COOLDOWN_MS`] (the worker pool reads the shared deadline).
//!
//! Like `capture::trigger`, the [`ThrottleMachine`] is the testable core: **no Win32, no
//! `unsafe`, no real clock** — the [`PressureSample`] and `now_ms` are passed in. The
//! [`PressureProbe`] (Win32 in `sysmon`) and the timer live in the governor loop.

use std::sync::atomic::{AtomicI64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use traits::{PressureProbe, PressureRelief, PressureSample, ThrottleAdvanced, ThrottleStatus};

use crate::events::KernelEvent;

/// How long background `vision_tag` and `session_summarize` claims stay closed after a
/// relief that released a model (`03 §5`, `06` #161), so a self-inflicted
/// load → relief → reload cycle cannot repeat faster than this. A named kernel constant, not
/// a setting. It never delays a relief and never gates Ask or report generation.
pub const RELIEF_COOLDOWN_MS: i64 = 600_000;

/// How throttled enrichment currently is. The `u8` value is what the worker pool reads
/// from the shared atomic: `0` claims everything, `>= 1` pauses `vision_tag`, `2` also
/// floors `embed_text` concurrency.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThrottleLevel {
    Normal = 0,
    High = 1,
    Sustained = 2,
}

impl ThrottleLevel {
    fn up(self) -> Self {
        match self {
            ThrottleLevel::Normal => ThrottleLevel::High,
            ThrottleLevel::High | ThrottleLevel::Sustained => ThrottleLevel::Sustained,
        }
    }
    fn down(self) -> Self {
        match self {
            ThrottleLevel::Sustained => ThrottleLevel::High,
            ThrottleLevel::High | ThrottleLevel::Normal => ThrottleLevel::Normal,
        }
    }
}

/// Hysteresis band + dwell timing for [`ThrottleMachine`]. `*_exit_pct` are kept strictly
/// below `*_enter_pct` by `AdvancedConfig::sanitized`, so a value between the two holds
/// the current level instead of flapping.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ThrottleConfig {
    pub cpu_enter_pct: f32,
    pub cpu_exit_pct: f32,
    pub gpu_enter_pct: f32,
    pub gpu_exit_pct: f32,
    pub mem_enter_pct: f32,
    pub mem_exit_pct: f32,
    pub commit_enter_pct: f32,
    pub commit_exit_pct: f32,
    pub enter_after_ms: i64,
    pub exit_after_ms: i64,
}

/// The pure throttle level machine. See the module docs for the policy it enforces.
pub(crate) struct ThrottleMachine {
    cfg: ThrottleConfig,
    level: ThrottleLevel,
    /// Pressure has been "above enter" continuously since this time (`None` otherwise).
    over_since: Option<i64>,
    /// Pressure has been "below exit" continuously since this time (`None` otherwise).
    under_since: Option<i64>,
}

impl ThrottleMachine {
    pub(crate) fn new(cfg: ThrottleConfig) -> Self {
        Self {
            cfg,
            level: ThrottleLevel::Normal,
            over_since: None,
            under_since: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn level(&self) -> ThrottleLevel {
        self.level
    }

    /// Which arms are at/above their enter threshold in `s` (an unmonitored arm never
    /// contributes — the truthful CPU/GPU-only path on a machine that reports no memory). The
    /// CPU arm reads [`external_cpu_pct`].
    pub(crate) fn hot_arms(&self, s: &PressureSample) -> HotArms {
        HotArms {
            cpu: external_cpu_pct(s) >= self.cfg.cpu_enter_pct,
            gpu: s.gpu_monitored && s.gpu_pct.is_some_and(|g| g >= self.cfg.gpu_enter_pct),
            mem: s.mem_monitored
                && (s.mem_used_pct >= self.cfg.mem_enter_pct
                    || s.commit_pct >= self.cfg.commit_enter_pct),
        }
    }

    /// `true` when **any** arm is at/above its enter threshold.
    fn over_enter(&self, s: &PressureSample) -> bool {
        self.hot_arms(s).any()
    }

    /// `true` only when **every** arm is below its exit threshold (an unmonitored arm
    /// counts as cool, so CPU recovery alone can lower the level when nothing else is
    /// monitored). Both memory readings must cool: physical usage and commit charge
    /// describe the same exhausted resource, and either one staying hot means the machine
    /// is still short.
    fn under_exit(&self, s: &PressureSample) -> bool {
        let cpu_cool = external_cpu_pct(s) < self.cfg.cpu_exit_pct;
        let gpu_cool = !s.gpu_monitored || s.gpu_pct.is_none_or(|g| g < self.cfg.gpu_exit_pct);
        let mem_cool = !s.mem_monitored
            || (s.mem_used_pct < self.cfg.mem_exit_pct && s.commit_pct < self.cfg.commit_exit_pct);
        cpu_cool && gpu_cool && mem_cool
    }

    /// Feeds one pressure sample and returns the (possibly unchanged) level. Raising
    /// requires "above enter" held for `enter_after_ms`; lowering requires "below exit"
    /// held for `exit_after_ms`; a value in the hysteresis band holds the level and clears
    /// both dwell timers (so flapping never accumulates a dwell). Steps one level per
    /// dwell, so L0→L1→L2 and back are each gated.
    pub(crate) fn observe(&mut self, s: &PressureSample, now_ms: i64) -> ThrottleLevel {
        if self.over_enter(s) {
            self.under_since = None;
            let since = *self.over_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.cfg.enter_after_ms
                && self.level != ThrottleLevel::Sustained
            {
                self.level = self.level.up();
                // Reset the dwell so the next step needs another full window.
                self.over_since = Some(now_ms);
            }
        } else if self.under_exit(s) {
            self.over_since = None;
            let since = *self.under_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.cfg.exit_after_ms
                && self.level != ThrottleLevel::Normal
            {
                self.level = self.level.down();
                self.under_since = Some(now_ms);
            }
        } else {
            // Hysteresis band: hold the level; both dwell windows must re-accumulate.
            self.over_since = None;
            self.under_since = None;
        }
        self.level
    }
}

/// The CPU figure the CPU arm compares (`03 §5` self-load): machine busy % minus the busy % of
/// ScreenSearch's own processes over the same interval, floored at 0. When the own figure was
/// not measured this sample, the machine figure is used (the conservative reading).
pub(crate) fn external_cpu_pct(s: &PressureSample) -> f32 {
    match s.self_cpu_pct {
        Some(own) => (s.cpu_pct - own).max(0.0),
        None => s.cpu_pct,
    }
}

/// Which arms were at/above their enter threshold in one sample. Logged on every level change
/// so the line names the arm that drove it; the memory arm alone decides relief.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HotArms {
    pub cpu: bool,
    pub gpu: bool,
    pub mem: bool,
}

impl HotArms {
    fn any(self) -> bool {
        self.cpu || self.gpu || self.mem
    }

    /// A fixed label for the log line (`"none"` on a step down, where every arm is cool or
    /// inside its band).
    pub(crate) fn label(self) -> &'static str {
        match (self.cpu, self.gpu, self.mem) {
            (false, false, false) => "none",
            (true, false, false) => "cpu",
            (false, true, false) => "gpu",
            (false, false, true) => "memory",
            (true, true, false) => "cpu+gpu",
            (true, false, true) => "cpu+memory",
            (false, true, true) => "gpu+memory",
            (true, true, true) => "cpu+gpu+memory",
        }
    }
}

/// What fired a level-2 relief (logged with the relief line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReliefTrigger {
    /// The sample that moved the level into 2 had the memory arm hot.
    Transition,
    /// Level 2 was held without relief and the memory arm turned hot.
    MemoryEscalation,
}

impl ReliefTrigger {
    fn label(self) -> &'static str {
        match self {
            ReliefTrigger::Transition => "level-2 transition",
            ReliefTrigger::MemoryEscalation => "memory hot while level 2 held",
        }
    }
}

/// Per-episode relief bookkeeping (`03 §5`, `06` #161). An episode runs from entry into
/// level 2 until the level leaves 2. Relief is due at most once per episode, and only in a
/// sample where the memory arm is hot: on the transition itself, or on the first later sample
/// in which memory turns hot while level 2 holds. Reaching level 2 through CPU or GPU alone
/// pauses lanes and floors `embed_text`, and does not unload: unloading frees memory, not
/// compute. An attempted relief spends the episode whatever the hook reports, so holding level
/// 2 never retries.
#[derive(Debug, Default)]
pub(crate) struct ReliefEpisode {
    relieved: bool,
}

impl ReliefEpisode {
    /// Feeds one governor tick (`prev` is the level before this sample, `lvl` after it) and
    /// returns the trigger when relief is due now.
    pub(crate) fn due(
        &mut self,
        prev: u8,
        lvl: ThrottleLevel,
        mem_hot: bool,
    ) -> Option<ReliefTrigger> {
        if lvl != ThrottleLevel::Sustained {
            self.relieved = false;
            return None;
        }
        if self.relieved || !mem_hot {
            return None;
        }
        self.relieved = true;
        Some(if prev == ThrottleLevel::Sustained as u8 {
            ReliefTrigger::MemoryEscalation
        } else {
            ReliefTrigger::Transition
        })
    }
}

/// Builds a [`ThrottleConfig`] from the `file-only` advanced settings.
pub(crate) fn config_from_advanced(s: &ThrottleAdvanced) -> ThrottleConfig {
    ThrottleConfig {
        cpu_enter_pct: s.cpu_enter_pct,
        cpu_exit_pct: s.cpu_exit_pct,
        gpu_enter_pct: s.gpu_enter_pct,
        gpu_exit_pct: s.gpu_exit_pct,
        mem_enter_pct: s.mem_enter_pct,
        mem_exit_pct: s.mem_exit_pct,
        commit_enter_pct: s.commit_enter_pct,
        commit_exit_pct: s.commit_exit_pct,
        enter_after_ms: i64::from(s.enter_after_ms),
        exit_after_ms: i64::from(s.exit_after_ms),
    }
}

/// Handle to the running governor task; stop it via [`ThrottleHandle::stop`].
pub(crate) struct ThrottleHandle {
    stop: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

impl ThrottleHandle {
    pub(crate) async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for ThrottleHandle {
    fn drop(&mut self) {
        // Safety net: end the loop if the handle is dropped without an explicit stop.
        let _ = self.stop.send(true);
    }
}

/// The live handles the governor writes through, plus the relief hook. Grouped so the loop
/// signature stays legible and the set has one owner (the kernel), which builds it in
/// [`Kernel::reconfigure_throttle`](crate::Kernel::reconfigure_throttle).
pub(crate) struct GovernorIo {
    /// Shared with the worker pool: the pool reads `0/1/2` from it.
    pub level: Arc<AtomicU8>,
    /// The level-2 `embed_text` concurrency floor, rewritten when the governor starts.
    pub embed_text_floor: Arc<AtomicUsize>,
    /// Cached status read by the `get_throttle_status` command and the event.
    pub status: Arc<RwLock<ThrottleStatus>>,
    /// Kernel event bus, for `throttle_changed`.
    pub events: broadcast::Sender<KernelEvent>,
    /// The level-2 relief hook. Held as a slot rather than a value because the governor may
    /// be started by `throttle.enabled` before inference finishes attaching (`03 §5/§6`).
    pub relief: Arc<RwLock<Option<Arc<dyn PressureRelief>>>>,
    /// Unix ms until which background `vision_tag` and `session_summarize` claims stay closed
    /// after a relief that released a model; written here, read by the worker pool and the
    /// summary producer (`03 §5`, `06` #161).
    pub relief_cooldown_until_ms: Arc<AtomicI64>,
}

/// Spawns the governor loop: sample the probe on the configured cadence, drive the
/// machine, publish the level into `io.level` (read by the worker pool) and the latest
/// status into `io.status` (read by the IPC query), seed `io.embed_text_floor` from the
/// `file-only` advanced settings, broadcast `ThrottleChanged`, and ask `io.relief` to free
/// the resident model on the transition into L2.
pub(crate) fn spawn(
    probe: Arc<dyn PressureProbe>,
    advanced: ThrottleAdvanced,
    io: GovernorIo,
) -> ThrottleHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let join = tokio::spawn(governor_loop(probe, advanced, io, stop_rx));
    ThrottleHandle {
        stop: stop_tx,
        join: Some(join),
    }
}

/// Floor on the sample cadence, mirroring `AdvancedConfig::sanitized`, so a bad file value
/// can't busy-loop the probe.
const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

async fn governor_loop(
    probe: Arc<dyn PressureProbe>,
    advanced: ThrottleAdvanced,
    io: GovernorIo,
    mut stop: watch::Receiver<bool>,
) {
    let GovernorIo {
        level,
        embed_text_floor,
        status,
        events,
        relief,
        relief_cooldown_until_ms,
    } = io;
    // The thresholds are `file-only` (`03 §8`, 0.4.5 D6), so they are resolved once when the
    // governor starts; a changed `advanced.toml` applies on app restart.
    let interval =
        Duration::from_millis(u64::from(advanced.sample_interval_ms)).max(MIN_SAMPLE_INTERVAL);
    embed_text_floor.store(advanced.embed_text_floor.max(1) as usize, Ordering::Relaxed);
    let mut machine = ThrottleMachine::new(config_from_advanced(&advanced));
    let mut episode = ReliefEpisode::default();
    loop {
        if wait_or_stop(&mut stop, interval).await {
            break;
        }
        let sample = probe.sample();
        let lvl = machine.observe(&sample, sample.sampled_at);
        let prev = level.swap(lvl as u8, Ordering::Relaxed);
        let hot = machine.hot_arms(&sample);

        let snapshot = {
            let mut st = status.write().expect("throttle status lock poisoned");
            st.enabled = true;
            st.level = lvl as u8;
            st.gpu_monitored = sample.gpu_monitored;
            st.mem_monitored = sample.mem_monitored;
            st.sample = Some(sample);
            *st
        };
        // Emit each tick so the Settings pressure readout stays live; a level change is
        // additionally observable via the level field consumers compare.
        let _ = events.send(KernelEvent::ThrottleChanged(snapshot));
        if prev != lvl as u8 {
            // The sample that drove the decision is the cause. An unmonitored arm is logged
            // as absent (an empty `Option` records no field), never as its `0.0` sentinel.
            // `arms` names the arms at/above enter in that sample (`none` on a step down); the
            // CPU arm decides on `external_cpu_pct`, the machine figure minus own load.
            tracing::info!(
                from = prev,
                to = lvl as u8,
                arms = hot.label(),
                cpu_pct = f64::from(sample.cpu_pct),
                external_cpu_pct = f64::from(external_cpu_pct(&sample)),
                self_cpu_pct = sample.self_cpu_pct.map(f64::from),
                self_private_mb = sample.self_private_mb,
                gpu_pct = sample.gpu_pct.map(f64::from),
                mem_used_pct = sample.mem_monitored.then(|| f64::from(sample.mem_used_pct)),
                commit_pct = sample.mem_monitored.then(|| f64::from(sample.commit_pct)),
                gpu_monitored = sample.gpu_monitored,
                mem_monitored = sample.mem_monitored,
                "enrichment throttle level changed"
            );
        }
        // Free the resident model when the memory arm is hot at level 2, once per episode.
        // Awaited inline: the release drains an in-flight request and kills the child before
        // returning, and letting the loop sample through it would only publish levels for a
        // machine that is mid-release.
        if let Some(trigger) = episode.due(prev, lvl, hot.mem) {
            let hook = relief
                .read()
                .expect("pressure relief lock poisoned")
                .clone();
            match hook {
                Some(relief) => {
                    let released = relief.release_memory().await;
                    if released {
                        // Stamped after the release returns, on the clock the worker pool
                        // compares against.
                        relief_cooldown_until_ms.store(
                            crate::worker_pool::now_ms().saturating_add(RELIEF_COOLDOWN_MS),
                            Ordering::Relaxed,
                        );
                    }
                    tracing::info!(
                        released,
                        trigger = trigger.label(),
                        cooldown_ms = if released { RELIEF_COOLDOWN_MS } else { 0 },
                        "level-2 memory relief requested"
                    );
                }
                None => tracing::warn!(
                    trigger = trigger.label(),
                    "level-2 memory relief unavailable: no relief hook attached (nothing to release)"
                ),
            }
        }
    }
}

/// Sleeps `dur`, returning `true` early if a stop was signalled (so the caller breaks).
async fn wait_or_stop(stop: &mut watch::Receiver<bool>, dur: Duration) -> bool {
    tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = tokio::time::sleep(dur) => *stop.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ThrottleConfig {
        ThrottleConfig {
            cpu_enter_pct: 85.0,
            cpu_exit_pct: 65.0,
            gpu_enter_pct: 90.0,
            gpu_exit_pct: 70.0,
            mem_enter_pct: 90.0,
            mem_exit_pct: 80.0,
            commit_enter_pct: 90.0,
            commit_exit_pct: 80.0,
            enter_after_ms: 5000,
            exit_after_ms: 8000,
        }
    }

    /// A sample with the memory arm **absent** — the pre-memory-arm probe behaviour, which
    /// every CPU/GPU hysteresis test above is written against.
    fn memory_off(sampled_at: i64) -> PressureSample {
        PressureSample {
            cpu_pct: 0.0,
            gpu_pct: None,
            gpu_monitored: false,
            mem_used_pct: 0.0,
            commit_pct: 0.0,
            avail_phys_mb: 0,
            commit_charge_mb: 0,
            commit_limit_mb: 0,
            mem_monitored: false,
            self_cpu_pct: None,
            self_private_mb: 0,
            sampled_at,
        }
    }

    /// A CPU-only sample whose machine figure includes `own` busy % from ScreenSearch itself.
    fn with_own(cpu: f32, own: Option<f32>, sampled_at: i64) -> PressureSample {
        PressureSample {
            self_cpu_pct: own,
            ..sample(cpu, None, sampled_at)
        }
    }

    /// CPU pinned (external) with the memory arm monitored at `(physical, commit)` %.
    fn cpu_and_mem(cpu: f32, mem: f32, sampled_at: i64) -> PressureSample {
        PressureSample {
            cpu_pct: cpu,
            ..mem_sample(mem, mem, sampled_at)
        }
    }

    /// Replays the governor's per-tick decision (observe → publish → relief rule) without a
    /// clock or a tokio runtime, returning the per-tick levels and the trigger of each relief.
    fn replay(script: &[PressureSample]) -> (Vec<u8>, Vec<(usize, ReliefTrigger)>) {
        let mut m = ThrottleMachine::new(cfg());
        let mut episode = ReliefEpisode::default();
        let mut prev = 0u8;
        let mut levels = Vec::new();
        let mut reliefs = Vec::new();
        for (i, s) in script.iter().enumerate() {
            let lvl = m.observe(s, s.sampled_at);
            if let Some(trigger) = episode.due(prev, lvl, m.hot_arms(s).mem) {
                reliefs.push((i, trigger));
            }
            prev = lvl as u8;
            levels.push(prev);
        }
        (levels, reliefs)
    }

    fn sample(cpu: f32, gpu: Option<f32>, sampled_at: i64) -> PressureSample {
        PressureSample {
            cpu_pct: cpu,
            gpu_pct: gpu,
            gpu_monitored: gpu.is_some(),
            ..memory_off(sampled_at)
        }
    }

    /// A cool-CPU, cool-GPU sample whose memory arm reports `(physical, commit)` usage %.
    fn mem_sample(mem_used_pct: f32, commit_pct: f32, sampled_at: i64) -> PressureSample {
        PressureSample {
            cpu_pct: 10.0,
            mem_used_pct,
            commit_pct,
            avail_phys_mb: 512,
            commit_charge_mb: 40_000,
            commit_limit_mb: 53_000,
            mem_monitored: true,
            ..memory_off(sampled_at)
        }
    }

    #[test]
    fn normal_stays_normal_below_enter() {
        let mut m = ThrottleMachine::new(cfg());
        for t in (0..20000).step_by(1000) {
            assert_eq!(
                m.observe(&sample(50.0, Some(40.0), t), t),
                ThrottleLevel::Normal
            );
        }
    }

    #[test]
    fn enters_high_only_after_sustained_dwell() {
        let mut m = ThrottleMachine::new(cfg());
        // Above enter, but for less than the 5 s dwell → still Normal.
        assert_eq!(m.observe(&sample(95.0, None, 0), 0), ThrottleLevel::Normal);
        assert_eq!(
            m.observe(&sample(95.0, None, 4000), 4000),
            ThrottleLevel::Normal
        );
        // Dwell elapsed → High.
        assert_eq!(
            m.observe(&sample(95.0, None, 5000), 5000),
            ThrottleLevel::High
        );
    }

    #[test]
    fn escalates_to_sustained_after_continued_pressure() {
        let mut m = ThrottleMachine::new(cfg());
        assert_eq!(m.observe(&sample(95.0, None, 0), 0), ThrottleLevel::Normal);
        assert_eq!(
            m.observe(&sample(95.0, None, 5000), 5000),
            ThrottleLevel::High
        );
        // Another full dwell of continued pressure → Sustained (one level per dwell).
        assert_eq!(
            m.observe(&sample(95.0, None, 9000), 9000),
            ThrottleLevel::High
        );
        assert_eq!(
            m.observe(&sample(95.0, None, 10000), 10000),
            ThrottleLevel::Sustained
        );
        // Capped — never exceeds Sustained.
        assert_eq!(
            m.observe(&sample(95.0, None, 20000), 20000),
            ThrottleLevel::Sustained
        );
    }

    #[test]
    fn exits_one_level_at_a_time_after_recovery_dwell() {
        let mut m = ThrottleMachine::new(cfg());
        // Drive up to Sustained.
        m.observe(&sample(95.0, None, 0), 0);
        m.observe(&sample(95.0, None, 5000), 5000);
        m.observe(&sample(95.0, None, 10000), 10000);
        assert_eq!(m.level(), ThrottleLevel::Sustained);
        // Recover below exit; needs the 8 s dwell to step down one level.
        assert_eq!(
            m.observe(&sample(40.0, None, 11000), 11000),
            ThrottleLevel::Sustained
        );
        assert_eq!(
            m.observe(&sample(40.0, None, 19000), 19000),
            ThrottleLevel::High
        );
        assert_eq!(
            m.observe(&sample(40.0, None, 27000), 27000),
            ThrottleLevel::Normal
        );
    }

    #[test]
    fn hysteresis_band_holds_level() {
        let mut m = ThrottleMachine::new(cfg());
        // Get to High.
        m.observe(&sample(95.0, None, 0), 0);
        m.observe(&sample(95.0, None, 5000), 5000);
        assert_eq!(m.level(), ThrottleLevel::High);
        // 75% is between exit (65) and enter (85) → neither raises nor lowers, ever.
        for t in (6000..60000).step_by(1000) {
            assert_eq!(m.observe(&sample(75.0, None, t), t), ThrottleLevel::High);
        }
    }

    #[test]
    fn flapping_spike_does_not_trip() {
        let mut m = ThrottleMachine::new(cfg());
        // Alternating clearly-over / clearly-under samples never accumulate a dwell.
        for t in (0..60000).step_by(1000) {
            let cpu = if (t / 1000) % 2 == 0 { 95.0 } else { 40.0 };
            assert_eq!(m.observe(&sample(cpu, None, t), t), ThrottleLevel::Normal);
        }
    }

    #[test]
    fn gpu_unmonitored_is_cpu_only() {
        let mut m = ThrottleMachine::new(cfg());
        // gpu_monitored=false: even a (stale) high gpu_pct can't raise; only CPU does.
        let unmon = PressureSample {
            cpu_pct: 40.0,
            gpu_pct: Some(99.0),
            gpu_monitored: false,
            ..memory_off(0)
        };
        for t in (0..30000).step_by(1000) {
            let s = PressureSample {
                sampled_at: t,
                ..unmon
            };
            assert_eq!(m.observe(&s, t), ThrottleLevel::Normal);
        }
        // High CPU alone still throttles on the unmonitored-GPU path.
        let hot = PressureSample {
            cpu_pct: 95.0,
            gpu_pct: None,
            gpu_monitored: false,
            ..memory_off(31000)
        };
        m.observe(&hot, 31000);
        let hot2 = PressureSample {
            sampled_at: 36000,
            ..hot
        };
        assert_eq!(m.observe(&hot2, 36000), ThrottleLevel::High);
    }

    #[test]
    fn gpu_pressure_alone_can_throttle() {
        let mut m = ThrottleMachine::new(cfg());
        // Low CPU, high GPU → raises after the dwell (either resource hot trips enter).
        assert_eq!(
            m.observe(&sample(30.0, Some(95.0), 0), 0),
            ThrottleLevel::Normal
        );
        assert_eq!(
            m.observe(&sample(30.0, Some(95.0), 5000), 5000),
            ThrottleLevel::High
        );
    }

    #[test]
    fn gpu_hot_blocks_exit_even_when_cpu_cool() {
        let mut m = ThrottleMachine::new(cfg());
        // Reach High via GPU.
        m.observe(&sample(30.0, Some(95.0), 0), 0);
        m.observe(&sample(30.0, Some(95.0), 5000), 5000);
        assert_eq!(m.level(), ThrottleLevel::High);
        // CPU cools but GPU stays at 80% (above the 70% exit) → exit is blocked (held).
        for t in (6000..60000).step_by(1000) {
            assert_eq!(
                m.observe(&sample(20.0, Some(80.0), t), t),
                ThrottleLevel::High
            );
        }
    }

    #[test]
    fn memory_pressure_alone_can_throttle() {
        let mut m = ThrottleMachine::new(cfg());
        // Cool CPU, cool GPU, and only physical memory above 90 % — this is the case the
        // arm exists for: another application exhausting RAM while ScreenSearch is idle.
        assert_eq!(
            m.observe(&mem_sample(95.0, 10.0, 0), 0),
            ThrottleLevel::Normal
        );
        assert_eq!(
            m.observe(&mem_sample(95.0, 10.0, 5000), 5000),
            ThrottleLevel::High
        );
    }

    #[test]
    fn commit_pressure_alone_can_throttle() {
        let mut m = ThrottleMachine::new(cfg());
        // Committed pages need not be resident yet, so a process can exhaust system
        // commit while physical usage remains low.
        assert_eq!(
            m.observe(&mem_sample(40.0, 93.0, 0), 0),
            ThrottleLevel::Normal
        );
        assert_eq!(
            m.observe(&mem_sample(40.0, 93.0, 5000), 5000),
            ThrottleLevel::High
        );
    }

    #[test]
    fn memory_hot_blocks_exit_even_when_cpu_cool() {
        let mut m = ThrottleMachine::new(cfg());
        // Reach High on memory alone.
        m.observe(&mem_sample(95.0, 95.0, 0), 0);
        m.observe(&mem_sample(95.0, 95.0, 5000), 5000);
        assert_eq!(m.level(), ThrottleLevel::High);
        // CPU recovers but memory stays inside the band (85 %: above the 80 % exit) →
        // the level holds; the machine is still short of RAM.
        for t in (6000..60000).step_by(1000) {
            assert_eq!(
                m.observe(&mem_sample(85.0, 85.0, t), t),
                ThrottleLevel::High
            );
        }
        // Both readings then cool below exit, so the normal exit dwell lowers it.
        assert_eq!(
            m.observe(&mem_sample(50.0, 50.0, 61000), 61000),
            ThrottleLevel::High
        );
        assert_eq!(
            m.observe(&mem_sample(50.0, 50.0, 69000), 69000),
            ThrottleLevel::Normal
        );
    }

    #[test]
    fn memory_unmonitored_is_cpu_only() {
        let mut m = ThrottleMachine::new(cfg());
        // `mem_monitored = false` with absurd percentages (a stale struct, or a platform that
        // cannot report memory): the arm must contribute nothing at all.
        let unmonitored = PressureSample {
            cpu_pct: 10.0,
            mem_used_pct: 100.0,
            commit_pct: 100.0,
            mem_monitored: false,
            ..memory_off(0)
        };
        for t in (0..30000).step_by(1000) {
            let s = PressureSample {
                sampled_at: t,
                ..unmonitored
            };
            assert_eq!(m.observe(&s, t), ThrottleLevel::Normal);
        }
    }

    #[test]
    fn own_load_is_discounted_from_the_cpu_arm() {
        // Machine 95 % of which ScreenSearch's own processes are 40 %: external 55 %, which
        // is below the 85 % enter threshold, so the app's own batch does not throttle itself.
        let mut m = ThrottleMachine::new(cfg());
        for t in (0..30_000).step_by(1000) {
            assert_eq!(
                m.observe(&with_own(95.0, Some(40.0), t), t),
                ThrottleLevel::Normal
            );
        }
        assert_eq!(external_cpu_pct(&with_own(95.0, Some(40.0), 0)), 55.0);
        // Own load above the machine figure (counter granularity) floors at 0, never negative.
        assert_eq!(external_cpu_pct(&with_own(10.0, Some(12.0), 0)), 0.0);
    }

    #[test]
    fn external_load_at_enter_held_for_the_dwell_reaches_level_one() {
        // Machine 99 %, own 10 %: external 89 % ≥ 85 %, held for the 5 s dwell → L1.
        let mut m = ThrottleMachine::new(cfg());
        assert_eq!(
            m.observe(&with_own(99.0, Some(10.0), 0), 0),
            ThrottleLevel::Normal
        );
        assert_eq!(
            m.observe(&with_own(99.0, Some(10.0), 5_000), 5_000),
            ThrottleLevel::High
        );
        // External load inside the band blocks the exit dwell just as machine load did.
        for t in (6_000..30_000).step_by(1000) {
            assert_eq!(
                m.observe(&with_own(95.0, Some(20.0), t), t),
                ThrottleLevel::High,
                "external 75 % sits in the 65..85 band"
            );
        }
    }

    #[test]
    fn an_unmeasured_own_figure_uses_the_machine_reading() {
        // `None` (first sample, a changed pid set, a failed read) is the conservative
        // reading: the whole machine figure counts.
        let mut m = ThrottleMachine::new(cfg());
        m.observe(&with_own(90.0, None, 0), 0);
        assert_eq!(
            m.observe(&with_own(90.0, None, 5_000), 5_000),
            ThrottleLevel::High
        );
    }

    #[test]
    fn level_two_through_cpu_alone_is_not_relieved() {
        let script: Vec<_> = (0..12)
            .map(|i| cpu_and_mem(99.0, 40.0, i * 5_000))
            .collect();
        let (levels, reliefs) = replay(&script);
        assert_eq!(levels[2], 2, "CPU alone reaches level 2: {levels:?}");
        assert!(
            reliefs.is_empty(),
            "CPU pressure frees no memory by unloading: {reliefs:?}"
        );
    }

    #[test]
    fn level_two_with_the_memory_arm_hot_is_relieved_on_the_transition() {
        let script: Vec<_> = (0..6).map(|i| mem_sample(95.0, 95.0, i * 5_000)).collect();
        let (levels, reliefs) = replay(&script);
        assert_eq!(levels[2], 2);
        assert_eq!(
            reliefs,
            vec![(2, ReliefTrigger::Transition)],
            "exactly one relief, on the sample that entered level 2"
        );
    }

    #[test]
    fn memory_turning_hot_while_level_two_holds_relieves_exactly_once() {
        let mut script: Vec<_> = (0..4).map(|i| cpu_and_mem(99.0, 40.0, i * 5_000)).collect();
        // Level 2 holds on CPU; then memory climbs past its enter threshold and stays there.
        script.extend((4..12).map(|i| cpu_and_mem(99.0, 95.0, i * 5_000)));
        let (levels, reliefs) = replay(&script);
        assert!(levels[2..].iter().all(|l| *l == 2), "{levels:?}");
        assert_eq!(
            reliefs,
            vec![(4, ReliefTrigger::MemoryEscalation)],
            "the first hot-memory sample relieves, and holding it never retries"
        );
    }

    #[test]
    fn leaving_level_two_and_reentering_starts_a_new_episode() {
        let mut script = Vec::new();
        let mut t = 0;
        let mut push = |s: fn(f32, f32, i64) -> PressureSample, a: f32, b: f32, n: usize| {
            for _ in 0..n {
                script.push(s(a, b, t));
                t += 5_000;
            }
        };
        push(mem_sample, 95.0, 95.0, 5); // escalate to 2 on memory and hold
        push(mem_sample, 10.0, 10.0, 6); // full recovery (exit dwell 8 s per step)
        push(mem_sample, 95.0, 95.0, 5); // a fresh escalation
        let (levels, reliefs) = replay(&script);
        assert!(
            levels.contains(&0),
            "the machine recovered between: {levels:?}"
        );
        assert_eq!(
            reliefs.len(),
            2,
            "one relief per episode, and a new episode may relieve again: {reliefs:?}"
        );
        assert!(reliefs
            .iter()
            .all(|(_, trigger)| *trigger == ReliefTrigger::Transition));
    }

    #[test]
    fn stepping_down_from_two_to_one_ends_the_episode() {
        // 2 → 1 → 2 is a new episode even without reaching 0: the episode ends when the level
        // leaves 2.
        let mut e = ReliefEpisode::default();
        assert_eq!(
            e.due(1, ThrottleLevel::Sustained, true),
            Some(ReliefTrigger::Transition)
        );
        assert_eq!(e.due(2, ThrottleLevel::Sustained, true), None);
        assert_eq!(e.due(2, ThrottleLevel::High, true), None);
        assert_eq!(
            e.due(1, ThrottleLevel::Sustained, true),
            Some(ReliefTrigger::Transition)
        );
        // Below level 2 relief is never due, whatever memory does.
        let mut e = ReliefEpisode::default();
        assert_eq!(e.due(0, ThrottleLevel::High, true), None);
        assert_eq!(e.due(0, ThrottleLevel::Normal, true), None);
    }

    #[test]
    fn hot_arm_labels_name_the_cause() {
        let m = ThrottleMachine::new(cfg());
        assert_eq!(m.hot_arms(&with_own(99.0, Some(40.0), 0)).label(), "none");
        assert_eq!(m.hot_arms(&with_own(99.0, Some(5.0), 0)).label(), "cpu");
        assert_eq!(m.hot_arms(&mem_sample(95.0, 10.0, 0)).label(), "memory");
        assert_eq!(
            m.hot_arms(&cpu_and_mem(99.0, 95.0, 0)).label(),
            "cpu+memory"
        );
        assert_eq!(m.hot_arms(&sample(10.0, Some(95.0), 0)).label(), "gpu");
    }
}
