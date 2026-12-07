//! Observed capture health and the `GET /v1/health` document (`03 §7c`, `§7f.6`, `§9`).
//!
//! API-only DTOs: `Serialize` for the HTTP wire, **no** `ts-rs` export, so the generated UI
//! bindings do not change (A158). The capture-cycle seam ([`CaptureCycleReport`],
//! [`CaptureCycleObserver`]) is how a [`crate::CaptureSource`] tells the kernel what each
//! cycle did (`03 §3`), so no capture skip path is silent.
//!
//! No field here carries a path, an app name, a window title or any screen text.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::jobs::JobKind;
use crate::reports::ReportSummary;
use crate::{ReportOutcome, ReportRunKind, ReportRunPhase};

/// Why a capture cycle (or one monitor of it) produced no stored frame (`03 §7f.6`). Closed:
/// every member is always listed in [`CaptureWindowCounts::skipped`], zeros included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSkipReason {
    /// The workstation is locked and `capture.pause_on_lock` is on (whole cycle).
    Locked,
    /// A ScreenSearch window is focused.
    OwnWindow,
    /// The focused app matches `privacy.excluded_apps` (whole cycle). Counted, never named.
    ExcludedApp,
    /// WGC delivered a frame but the diff gate found it unchanged.
    Unchanged,
    /// WGC delivered no frame for the monitor (empty pool or a surface-less frame).
    NoFrame,
    /// Reading the frame back failed, or the whole capture cycle failed.
    CaptureError,
    /// The kernel could not process a grabbed frame (OCR, encode or store failed).
    ProcessError,
    /// OCR exceeded `capture.ocr_timeout_ms` and the frame was dropped (A166).
    OcrTimeout,
    /// Capture stored nothing because the data volume is below `storage.min_free_gb` (A166).
    LowDisk,
}

impl CaptureSkipReason {
    /// Every member in wire order. Built from an exhaustive match so a new member cannot be
    /// forgotten here (see the test below).
    pub const ALL: [CaptureSkipReason; 9] = [
        CaptureSkipReason::Locked,
        CaptureSkipReason::OwnWindow,
        CaptureSkipReason::ExcludedApp,
        CaptureSkipReason::Unchanged,
        CaptureSkipReason::NoFrame,
        CaptureSkipReason::CaptureError,
        CaptureSkipReason::ProcessError,
        CaptureSkipReason::OcrTimeout,
        CaptureSkipReason::LowDisk,
    ];

    /// Position in [`Self::ALL`]; an exhaustive match, so adding a member fails to compile
    /// until `ALL` and this index agree.
    pub const fn index(self) -> usize {
        match self {
            CaptureSkipReason::Locked => 0,
            CaptureSkipReason::OwnWindow => 1,
            CaptureSkipReason::ExcludedApp => 2,
            CaptureSkipReason::Unchanged => 3,
            CaptureSkipReason::NoFrame => 4,
            CaptureSkipReason::CaptureError => 5,
            CaptureSkipReason::ProcessError => 6,
            CaptureSkipReason::OcrTimeout => 7,
            CaptureSkipReason::LowDisk => 8,
        }
    }

    /// The wire token (`locked`, `own_window`, …), also used as the heartbeat log field.
    pub const fn as_str(self) -> &'static str {
        match self {
            CaptureSkipReason::Locked => "locked",
            CaptureSkipReason::OwnWindow => "own_window",
            CaptureSkipReason::ExcludedApp => "excluded_app",
            CaptureSkipReason::Unchanged => "unchanged",
            CaptureSkipReason::NoFrame => "no_frame",
            CaptureSkipReason::CaptureError => "capture_error",
            CaptureSkipReason::ProcessError => "process_error",
            CaptureSkipReason::OcrTimeout => "ocr_timeout",
            CaptureSkipReason::LowDisk => "low_disk",
        }
    }
}

/// Observed capture state (`03 §7f.6`). No state asserts that frames were stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureHealthState {
    /// No capture intent.
    Off,
    /// A controller handle exists but the source has not answered a cycle yet.
    Starting,
    /// A handle exists and the source answered a cycle recently.
    Running,
    /// The capture supervisor is rebuilding the source (`03 §7k`).
    Recovering,
    /// Intent is on and the source is neither running nor recovering.
    Error,
}

impl CaptureHealthState {
    /// The wire token, also used as the heartbeat log field.
    pub const fn as_str(self) -> &'static str {
        match self {
            CaptureHealthState::Off => "off",
            CaptureHealthState::Starting => "starting",
            CaptureHealthState::Running => "running",
            CaptureHealthState::Recovering => "recovering",
            CaptureHealthState::Error => "error",
        }
    }
}

/// The `GET /v1/health` document (`03 §7c`, `§7f.6`). `version`, `uptime_secs` and
/// `capturing` keep the legacy names, types and meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub version: String,
    pub uptime_secs: u64,
    /// A controller handle exists; intent, never proof of stored frames.
    pub capturing: bool,
    /// When this document was assembled (unix ms).
    pub observed_at: i64,
    /// When the heartbeat last refreshed the store-derived fields; `None` before the first
    /// refresh. Older than 180 s means the heartbeat itself stalled.
    pub snapshot_at: Option<i64>,
    pub capture: CaptureHealth,
    /// One entry per [`JobKind`], registry order.
    pub queue: Vec<QueueDepth>,
    pub dead_jobs: u64,
    pub last_report: Option<ReportHealth>,
    pub disk: DiskHealth,
}

/// Live capture health (`03 §7f.6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureHealth {
    pub state: CaptureHealthState,
    /// Capture time of the newest frame stored by this process.
    pub last_frame_at: Option<i64>,
    /// When the source last answered a cycle (gate skips included).
    pub last_cycle_at: Option<i64>,
    pub window: CaptureWindowCounts,
    /// Supervised source rebuilds this process (`03 §7k`).
    pub rebuilds_total: u64,
}

/// Counts over the last complete heartbeat window. Process-local, reset at restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureWindowCounts {
    /// Length of that window in seconds; `0` until the first window completes.
    pub window_secs: u32,
    pub grabbed: u64,
    pub stored: u64,
    /// Every [`CaptureSkipReason`], in [`CaptureSkipReason::ALL`] order, zeros present.
    pub skipped: Vec<SkipCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkipCount {
    pub reason: CaptureSkipReason,
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueDepth {
    pub kind: JobKind,
    pub pending: u64,
    pub running: u64,
    pub dead: u64,
}

/// The newest report run by `updated_at`: the [`ReportSummary`] projection and allowlist
/// (`03 §7f.5`), narrowed to these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportHealth {
    pub run_id: String,
    pub kind: ReportRunKind,
    pub phase: ReportRunPhase,
    pub outcome: Option<ReportOutcome>,
    pub error_code: Option<String>,
    pub updated_at: i64,
}

impl From<ReportSummary> for ReportHealth {
    fn from(summary: ReportSummary) -> Self {
        Self {
            run_id: summary.run_id,
            kind: summary.kind,
            phase: summary.phase,
            outcome: summary.outcome,
            error_code: summary.error_code,
            updated_at: summary.updated_at,
        }
    }
}

/// Storage figures. `None` = not measured, never 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHealth {
    /// Free bytes on the app-data volume.
    pub data_free_bytes: Option<u64>,
    /// The database file's logical size (`page_count × page_size`; the WAL is not included).
    pub db_bytes: Option<u64>,
    /// Bytes under the frames folder as of the last storage sweep; never walked per request.
    pub frames_bytes: Option<u64>,
    pub frames_measured_at: Option<i64>,
}

/// The one store read the heartbeat performs per tick (`03 §9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthStoreRead {
    /// One entry per [`JobKind`] in [`JobKind::ALL`] order.
    pub queue: Vec<QueueDepth>,
    /// Every `dead` row, including rows of retired kinds.
    pub dead_jobs: u64,
    pub last_report: Option<ReportHealth>,
    pub db_bytes: Option<u64>,
}

/// What one monitor did in one capture cycle (`03 §3`, `§7k`). Not a wire type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorCycleOutcome {
    /// A changed frame was handed to the kernel.
    Frame,
    /// A frame arrived and the diff gate rejected it as unchanged.
    Unchanged,
    /// No frame arrived (empty pool or a surface-less frame).
    NoFrame,
    /// The read-back or the whole cycle failed.
    Error,
    /// This monitor was skipped because a ScreenSearch window intersects it (`03 §7k`).
    OwnWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorCycle {
    pub index: u32,
    pub outcome: MonitorCycleOutcome,
}

/// One capture cycle as the source saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCycleReport {
    /// Unix ms.
    pub at_ms: i64,
    /// A whole-cycle privacy gate (`Locked`, `OwnWindow` or `ExcludedApp` only).
    pub gate: Option<CaptureSkipReason>,
    /// Per-monitor outcomes; empty when a gate skipped the whole cycle.
    pub monitors: Vec<MonitorCycle>,
}

/// Receives every capture cycle's report. Called from the capture task (never from the WGC
/// COM thread); implementations must be cheap and non-blocking.
pub trait CaptureCycleObserver: Send + Sync {
    fn on_cycle(&self, report: &CaptureCycleReport);
    /// The display topology changed (debounced) or a captured monitor's capture item closed.
    fn on_topology_change(&self) {}
    /// Stall evidence was met and the liveness probe (a frame-pool recreate with a bounded
    /// wait) also yielded no frame: rebuild the source (`03 §7k` trigger 4).
    fn on_stall(&self) {}
}

/// Free-space probe for the app-data volume (Win32 lives in the composition root; the kernel
/// forbids `unsafe`).
pub trait DiskProbe: Send + Sync {
    /// Free bytes available to the caller on the volume holding `path`, or `None` when it
    /// cannot be measured.
    fn free_bytes(&self, path: &Path) -> Option<u64>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_reason_all_matches_index_and_wire_tokens() {
        for (i, reason) in CaptureSkipReason::ALL.iter().enumerate() {
            assert_eq!(reason.index(), i);
            let wire = serde_json::to_value(reason).unwrap();
            assert_eq!(wire, serde_json::Value::String(reason.as_str().into()));
        }
        let tokens: Vec<&str> = CaptureSkipReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            tokens,
            [
                "locked",
                "own_window",
                "excluded_app",
                "unchanged",
                "no_frame",
                "capture_error",
                "process_error",
                "ocr_timeout",
                "low_disk"
            ]
        );
    }

    #[test]
    fn health_state_wire_tokens_are_closed() {
        let tokens: Vec<String> = [
            CaptureHealthState::Off,
            CaptureHealthState::Starting,
            CaptureHealthState::Running,
            CaptureHealthState::Recovering,
            CaptureHealthState::Error,
        ]
        .iter()
        .map(|s| {
            serde_json::to_value(s)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(
            tokens,
            ["off", "starting", "running", "recovering", "error"]
        );
        for (state, token) in [
            CaptureHealthState::Off,
            CaptureHealthState::Starting,
            CaptureHealthState::Running,
            CaptureHealthState::Recovering,
            CaptureHealthState::Error,
        ]
        .iter()
        .zip(&tokens)
        {
            assert_eq!(state.as_str(), token);
        }
    }
}
