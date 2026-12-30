//! Durable daily memory orchestration. This composition root wires the shared
//! report service, local files and the optional outbound adapter to persisted runs.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::memory_files::{
    heading_title, is_removed_lines_sentence, native_path, path_string, COUNTS_LINE_END,
    IN_PROGRESS_LEAD, PARTIAL_LEAD, UNTRACED_CAUSE,
};
use crate::{now_ms, AppState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use store::SqliteStore;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{Mutex, Notify};
use traits::*;
use uuid::Uuid;

#[path = "memory_retry.rs"]
mod auto_retry;
#[path = "memory_weekly.rs"]
mod weekly;

const SCHEDULE_STATE: &str = "memory.schedule.state";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1000;

pub struct MemoryRuntime {
    control: Mutex<()>,
    wake: Notify,
    stopping: AtomicBool,
    cancel: Arc<AtomicBool>,
    /// Set when the claimed run reached `reports.run_deadline_secs` (`03 §8b` Bounds).
    /// Distinct from `cancel`/`stopping`: a deadline settles FAILED and never requeues;
    /// cleared at every claim by [`arm_cancel_for_claim`].
    deadline_hit: AtomicBool,
    active: AtomicBool,
    inference_settled: AtomicBool,
    join: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    last_error: StdMutex<Option<ReportError>>,
}
impl MemoryRuntime {
    pub fn new() -> Self {
        Self {
            control: Mutex::new(()),
            wake: Notify::new(),
            stopping: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline_hit: AtomicBool::new(false),
            active: AtomicBool::new(false),
            inference_settled: AtomicBool::new(false),
            join: StdMutex::new(None),
            last_error: StdMutex::new(None),
        }
    }
    /// True once `init_inference` has finished wiring (or failing to wire) the
    /// inference slots at startup. Generation claims stay deferred until then so a
    /// transient `answer=None` at launch cannot persist a permanent BLOCKED run.
    pub fn inference_settled(&self) -> bool {
        self.inference_settled.load(Ordering::Acquire)
    }
    /// Called by the `init_inference` task after it completes — on success and
    /// failure alike — and wakes the worker so deferred claims proceed at once.
    pub fn mark_inference_settled(&self) {
        self.inference_settled.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

fn fail(code: &str, message: &str) -> ReportError {
    ReportError {
        code: code.into(),
        message: message.into(),
    }
}
fn storage(_: impl std::fmt::Display) -> ReportError {
    fail("STORE_ERROR", "Could not read or save memory report state.")
}
fn uuid() -> String {
    Uuid::new_v4().to_string()
}
fn notify(app: &AppHandle) {
    let _ = app.emit("memory_status_changed", ());
}
fn db(state: &AppState) -> Result<Arc<SqliteStore>, ReportError> {
    state
        .store
        .clone()
        .ok_or_else(|| fail("STORE_ERROR", "Database unavailable."))
}
fn check_open(runtime: &MemoryRuntime) -> Result<(), ReportError> {
    if runtime.stopping.load(Ordering::Acquire) {
        Err(fail("BUSY", "ScreenSearch is shutting down."))
    } else {
        Ok(())
    }
}
/// True once `stop()` has begun. `stopping` is set before `cancel` and is never cleared while
/// the worker runs, so it also covers a `stop()` that lands between the worker's stopping check
/// and its per-claim `cancel` reset.
fn shutdown_requested(runtime: &MemoryRuntime) -> bool {
    runtime.cancel.load(Ordering::Acquire) || runtime.stopping.load(Ordering::Acquire)
}
/// Clears `cancel` for a newly claimed run, then re-asserts it if a shutdown already began, so
/// the reset cannot erase a `stop()` that raced the claim and generation still stops
/// cooperatively.
fn arm_cancel_for_claim(runtime: &MemoryRuntime) {
    runtime.deadline_hit.store(false, Ordering::Release);
    runtime.cancel.store(false, Ordering::Release);
    if runtime.stopping.load(Ordering::Acquire) {
        runtime.cancel.store(true, Ordering::Release);
    }
}
/// Startup race guard (`03 §8c`): a queued run that still needs generation must
/// not be claimed before inference initialization settles, or a transient
/// `answer=None` at launch would persist a permanent `MODEL_UNAVAILABLE` block.
/// Runs with saved output only need delivery rework and may proceed at any time.
fn claim_allowed(run: &ReportRun, inference_settled: bool) -> bool {
    run.result.is_some() || inference_settled
}

async fn setting<T: serde::de::DeserializeOwned + Default>(
    store: &dyn Store,
    key: &str,
) -> Result<T, ReportError> {
    match store.get_setting(key).await.map_err(storage)? {
        Some(value) => serde_json::from_str(&value).map_err(storage),
        None => Ok(T::default()),
    }
}
async fn settings(store: &dyn Store) -> Result<MemorySettings, ReportError> {
    Ok(MemorySettings {
        enabled: setting(store, "memory.schedule.enabled").await?,
        local_time: setting(store, "memory.schedule.local_time").await?,
        timezone: setting(store, "memory.schedule.timezone").await?,
        output_folder: setting::<Option<String>>(store, "memory.schedule.output_folder")
            .await?
            .map(|folder| path_string(Path::new(&folder))),
        telegram_enabled: setting(store, "memory.telegram.enabled").await?,
        telegram_chat_id: setting(store, "memory.telegram.chat_id").await?,
        weekly_enabled: setting(store, "memory.weekly.enabled").await?,
        weekly_local_time: setting(store, "memory.weekly.local_time").await?,
        weekly_timezone: setting(store, "memory.weekly.timezone").await?,
        weekly_telegram_enabled: setting(store, "memory.telegram.weekly_enabled").await?,
    })
}
fn validate(config: &MemorySettings, manual: bool) -> Result<(), ReportError> {
    if let Some(zone) = &config.timezone {
        if zone.parse::<chrono_tz::Tz>().is_err() {
            return Err(fail("INVALID_CONFIG", "Select a valid IANA time zone."));
        }
    }
    if let Some(time) = &config.local_time {
        kernel::memory_schedule::validate(config.timezone.as_deref().unwrap_or("UTC"), time)
            .map_err(|_| {
                fail(
                    "INVALID_CONFIG",
                    "Schedule time must be HH:mm in a valid time zone.",
                )
            })?;
    }
    if let Some(folder) = &config.output_folder {
        if !native_path(Path::new(folder)).is_absolute() {
            return Err(fail("INVALID_CONFIG", "Select an absolute output folder."));
        }
    }
    if (config.enabled || manual) && (config.timezone.is_none() || config.output_folder.is_none()) {
        return Err(fail(
            "INVALID_CONFIG",
            "Select a time zone and output folder first.",
        ));
    }
    if config.enabled && config.local_time.is_none() {
        return Err(fail("INVALID_CONFIG", "Select a daily report time."));
    }
    if (config.telegram_enabled || config.weekly_telegram_enabled)
        && config
            .telegram_chat_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
    {
        return Err(fail(
            "INVALID_CONFIG",
            "Select a Telegram chat before enabling delivery.",
        ));
    }
    Ok(())
}
async fn source(store: &dyn Store) -> Result<String, ReportError> {
    store
        .ensure_report_source_id(&uuid())
        .await
        .map_err(storage)
}
async fn status(state: &AppState) -> Result<MemoryStatus, ReportError> {
    let store = db(state)?;
    let mut worker_error = state
        .memory_runtime
        .last_error
        .lock()
        .expect("memory error")
        .clone();
    let config = settings(store.as_ref()).await?;
    let schedule: Option<ReportScheduleState> = setting(store.as_ref(), SCHEDULE_STATE).await?;
    let (weekly_latest_run, weekly_missed_windows) = weekly::status(store.as_ref()).await?;
    let missed_windows = schedule
        .and_then(|s| s.gap_start.zip(s.gap_end))
        .map(|(start, end)| vec![TimeRange { start, end }])
        .unwrap_or_default();
    let source_id = source(store.as_ref()).await?;
    let telegram_credential_available = match crate::memory_telegram::credential_read(&source_id) {
        Ok(token) => token.is_some(),
        Err(_) => {
            worker_error = Some(fail(
                "CREDENTIAL_UNAVAILABLE",
                "Windows Credential Manager is unavailable.",
            ));
            false
        }
    };
    Ok(MemoryStatus {
        settings: config,
        source_id: source_id.clone(),
        latest_run: store
            .list_report_runs(1, Some(ReportRunKind::Daily))
            .await
            .map_err(storage)?
            .into_iter()
            .next(),
        weekly_latest_run,
        weekly_missed_windows,
        missed_windows,
        worker_running: state.memory_runtime.active.load(Ordering::Acquire),
        telegram_credential_available,
        worker_error,
    })
}

#[tauri::command]
pub async fn get_memory_status(state: State<'_, AppState>) -> Result<MemoryStatus, ReportError> {
    status(&state).await
}

#[tauri::command]
pub async fn preview_memory_schedule(
    settings: MemorySettings,
) -> Result<Option<MemorySchedulePreview>, ReportError> {
    validate(&settings, false)?;
    let (Some(zone), Some(time)) = (settings.timezone.as_deref(), settings.local_time.as_deref())
    else {
        return Ok(None);
    };
    let window = kernel::memory_schedule::first_window(zone, time, now_ms())
        .map_err(|_| fail("INVALID_CONFIG", "The schedule date could not be resolved."))?;
    Ok(Some(MemorySchedulePreview {
        local_date: window.local_date,
        window_start: window.start,
        window_end: window.end,
        due_at: window.due_at,
    }))
}

#[tauri::command]
pub async fn preview_weekly_memory_schedule(
    settings: MemorySettings,
) -> Result<Option<MemorySchedulePreview>, ReportError> {
    weekly::preview(&settings, now_ms())
}

#[tauri::command]
pub async fn set_memory_settings(
    mut settings: MemorySettings,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<MemoryStatus, ReportError> {
    settings.output_folder = settings
        .output_folder
        .map(|folder| path_string(Path::new(&folder)));
    validate(&settings, false)?;
    weekly::validate(&settings, false)?;
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    let old = self::settings(store.as_ref()).await?;
    if settings.telegram_enabled || settings.weekly_telegram_enabled {
        let profile = source(store.as_ref()).await?;
        if crate::memory_telegram::credential_read(&profile)
            .map_err(|_| {
                fail(
                    "CREDENTIAL_UNAVAILABLE",
                    "Windows Credential Manager is unavailable.",
                )
            })?
            .is_none()
        {
            return Err(fail(
                "CREDENTIAL_UNAVAILABLE",
                "Save a Telegram bot token before enabling delivery.",
            ));
        }
    }
    let mut values = vec![
        (
            "memory.schedule.enabled".into(),
            serde_json::to_string(&settings.enabled).map_err(storage)?,
        ),
        (
            "memory.schedule.local_time".into(),
            serde_json::to_string(&settings.local_time).map_err(storage)?,
        ),
        (
            "memory.schedule.timezone".into(),
            serde_json::to_string(&settings.timezone).map_err(storage)?,
        ),
        (
            "memory.schedule.output_folder".into(),
            serde_json::to_string(&settings.output_folder).map_err(storage)?,
        ),
        (
            "memory.telegram.enabled".into(),
            serde_json::to_string(&settings.telegram_enabled).map_err(storage)?,
        ),
        (
            "memory.telegram.chat_id".into(),
            serde_json::to_string(&settings.telegram_chat_id).map_err(storage)?,
        ),
    ];
    values.extend(weekly::settings_values(&settings)?);
    values.extend(weekly::activation_values(store.as_ref(), &old, &settings, now_ms()).await?);
    if settings.enabled
        && (!old.enabled
            || old.local_time != settings.local_time
            || old.timezone != settings.timezone)
    {
        let schedule = ReportScheduleState {
            schedule_id: uuid(),
            activated_at: now_ms(),
            last_window_end: None,
            gap_start: None,
            gap_end: None,
        };
        values.push((
            SCHEDULE_STATE.into(),
            serde_json::to_string(&schedule).map_err(storage)?,
        ));
    }
    store.set_settings_batch(&values).await.map_err(storage)?;
    *runtime.last_error.lock().expect("memory error") = None;
    runtime.wake.notify_one();
    notify(&app);
    status(&state).await
}

#[derive(Clone, Serialize, Deserialize)]
struct RunSnapshot {
    version: u32,
    memory: MemorySettings,
    report_settings: Settings,
    model_at_enqueue: Option<String>,
    /// The `file-only` report and sidecar configuration at enqueue (`03 §8c`). Absent in
    /// snapshots written before settings v2 moved these keys out of the typed `Settings`;
    /// `generate` recovers those legacy fields and otherwise falls back to the startup
    /// configuration.
    #[serde(default)]
    advanced: Option<RunAdvancedSnapshot>,
    /// The coverage rule the run is generated under (`03 §8c` Coverage outcome): `2` since
    /// sampling stopped counting as loss, `3` since PARTIAL also covers untraced activity.
    /// Absent in older snapshots; the saved note's frontmatter carries it when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coverage_rule: Option<u32>,
}

/// The `03 §8c` coverage rule stamped on new runs: PARTIAL means real loss, never sampling,
/// or a written part that names no activity traceable to a capture.
pub(crate) const COVERAGE_RULE: u32 = 3;

/// The `file-only` slice a saved report depends on (`03 §8`, 0.4.5 D6): report depth and
/// the answer sidecar launch parameters. Captured at enqueue so Retry/restart keeps the
/// configuration the run was created with, while Regenerate takes a fresh snapshot
/// (`03 §8c`). Every field is optional because a pre-settings-v2 snapshot only carries the
/// ones the old typed `Settings` held.
#[derive(Clone, Default, Serialize, Deserialize)]
struct RunAdvancedSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly_top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    map_reduce_min_frames: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_token_timeout_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_deadline_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dwell_cap_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group_min_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    windows_per_app: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ngl: Option<u32>,
    /// Captured device selector. The outer option is "was it captured", the inner one is
    /// the llama.cpp `--device` value (`None` = no explicit device). The custom
    /// deserializer keeps "captured as null" distinct from "field absent".
    #[serde(
        default,
        deserialize_with = "deserialize_present_device",
        skip_serializing_if = "Option::is_none"
    )]
    device: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctx_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kv_cache_type: Option<KvCacheType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flash_attn: Option<FlashAttnSetting>,
}

/// Deserializes a present `device` field, mapping JSON `null` to `Some(None)` so a run
/// whose captured configuration had no explicit device keeps that value.
fn deserialize_present_device<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

impl RunAdvancedSnapshot {
    /// The startup configuration of the moment the run is enqueued.
    fn capture(advanced: &AdvancedConfig) -> Self {
        Self {
            weekly_top_k: Some(advanced.reports.weekly_top_k),
            map_reduce_min_frames: Some(advanced.reports.map_reduce_min_frames),
            reply_budget: Some(advanced.reports.reply_budget),
            first_token_timeout_secs: Some(advanced.reports.first_token_timeout_secs),
            run_deadline_secs: Some(advanced.reports.run_deadline_secs),
            dwell_cap_secs: Some(advanced.reports.dwell_cap_secs),
            group_min_secs: Some(advanced.reports.group_min_secs),
            windows_per_app: Some(advanced.reports.windows_per_app),
            ngl: Some(advanced.sidecar.ngl),
            device: Some(advanced.sidecar.device.clone()),
            ctx_size: Some(advanced.sidecar.ctx_size),
            kv_cache_type: Some(advanced.sidecar.kv_cache_type),
            flash_attn: Some(advanced.sidecar.flash_attn),
        }
    }

    /// The startup configuration with this run's captured values applied. Only the keys a
    /// report actually reads are overridden, so unrelated file edits still apply.
    fn resolve(&self, startup: &AdvancedConfig) -> AdvancedConfig {
        let mut effective = startup.clone();
        if let Some(value) = self.weekly_top_k {
            effective.reports.weekly_top_k = value;
        }
        if let Some(value) = self.map_reduce_min_frames {
            effective.reports.map_reduce_min_frames = value;
        }
        if let Some(value) = self.reply_budget {
            effective.reports.reply_budget = value;
        }
        if let Some(value) = self.first_token_timeout_secs {
            effective.reports.first_token_timeout_secs = value;
        }
        if let Some(value) = self.run_deadline_secs {
            effective.reports.run_deadline_secs = value;
        }
        if let Some(value) = self.dwell_cap_secs {
            effective.reports.dwell_cap_secs = value;
        }
        if let Some(value) = self.group_min_secs {
            effective.reports.group_min_secs = value;
        }
        if let Some(value) = self.windows_per_app {
            effective.reports.windows_per_app = value;
        }
        if let Some(value) = self.ngl {
            effective.sidecar.ngl = value;
        }
        if let Some(device) = &self.device {
            effective.sidecar.device = device.clone();
        }
        if let Some(value) = self.ctx_size {
            effective.sidecar.ctx_size = value;
        }
        if let Some(value) = self.kv_cache_type {
            effective.sidecar.kv_cache_type = value;
        }
        if let Some(value) = self.flash_attn {
            effective.sidecar.flash_attn = value;
        }
        effective
    }
}

/// Recovers the moved `file-only` keys from a report snapshot written before settings v2.
///
/// Those snapshots carried `reports_weekly_top_k`, `reports_map_reduce_min_frames`,
/// `sidecar_ngl`, `sidecar_device`, `sidecar_ctx_size`, `sidecar_kv_cache_type` and
/// `sidecar_flash_attn` as typed members of the old `Settings`. Recovering them keeps the
/// Retry/restart-preserves-configuration rule (`03 §8c`) for runs enqueued before the
/// upgrade. Returns `None` when the snapshot has none of them (newer snapshots without the
/// `advanced` section), where the startup configuration applies.
fn legacy_advanced(snapshot: &str) -> Option<RunAdvancedSnapshot> {
    #[derive(Deserialize)]
    struct LegacySettings {
        #[serde(default)]
        reports_weekly_top_k: Option<u32>,
        #[serde(default)]
        reports_map_reduce_min_frames: Option<u32>,
        #[serde(default)]
        sidecar_ngl: Option<u32>,
        #[serde(default)]
        sidecar_ctx_size: Option<u32>,
        #[serde(default)]
        sidecar_kv_cache_type: Option<KvCacheType>,
        #[serde(default)]
        sidecar_flash_attn: Option<FlashAttnSetting>,
    }
    let root: serde_json::Value = serde_json::from_str(snapshot).ok()?;
    let report_settings = root.get("report_settings")?.as_object()?.clone();
    let legacy: LegacySettings = match serde_json::from_value(serde_json::Value::Object(
        report_settings.clone(),
    )) {
        Ok(legacy) => legacy,
        Err(error) => {
            // Never hide the fallback: one unparsable legacy field means every moved
            // key falls back to the startup configuration for this run (PR #153 review).
            tracing::warn!(
                error = %error,
                "report snapshot: unparsable legacy advanced fields; falling back to the startup configuration"
            );
            return None;
        }
    };
    // `sidecar_device` is read from the raw object because JSON `null` means "captured
    // without an explicit device", which Option<Value> would erase into "absent".
    let device = report_settings
        .get("sidecar_device")
        .map(|value| value.as_str().map(str::to_string));
    if legacy.reports_weekly_top_k.is_none()
        && legacy.reports_map_reduce_min_frames.is_none()
        && legacy.sidecar_ngl.is_none()
        && device.is_none()
        && legacy.sidecar_ctx_size.is_none()
        && legacy.sidecar_kv_cache_type.is_none()
        && legacy.sidecar_flash_attn.is_none()
    {
        return None;
    }
    Some(RunAdvancedSnapshot {
        weekly_top_k: legacy.reports_weekly_top_k,
        map_reduce_min_frames: legacy.reports_map_reduce_min_frames,
        // Keys that never lived in the typed settings: the startup values apply.
        reply_budget: None,
        first_token_timeout_secs: None,
        run_deadline_secs: None,
        dwell_cap_secs: None,
        group_min_secs: None,
        windows_per_app: None,
        ngl: legacy.sidecar_ngl,
        device,
        ctx_size: legacy.sidecar_ctx_size,
        kv_cache_type: legacy.sidecar_kv_cache_type,
        flash_attn: legacy.sidecar_flash_attn,
    })
}

async fn snapshot(state: &AppState, config: MemorySettings) -> Result<String, ReportError> {
    let store = db(state)?;
    let report_settings = kernel::settings::load_settings(store.as_ref()).await;
    let answer = state.answer.lock().expect("answer slot").clone();
    let model_at_enqueue = match answer {
        Some(answer) => answer.answer_model_label().await,
        None => None,
    };
    serde_json::to_string(&RunSnapshot {
        version: 1,
        memory: config,
        report_settings,
        model_at_enqueue,
        advanced: Some(RunAdvancedSnapshot::capture(&state.advanced)),
        coverage_rule: Some(COVERAGE_RULE),
    })
    .map_err(storage)
}
/// Creates a run of the given persisted kind (`03 §8e`), letting the store reuse an
/// existing `(schedule_id, window)` identity; `kind` is not a deduplication dimension.
async fn enqueue(
    state: &AppState,
    config: MemorySettings,
    window: kernel::memory_schedule::DailyWindow,
    kind: ReportRunKind,
    schedule_id: Option<String>,
    prior: Option<&ReportRun>,
    requested_range: Option<MemoryReportRange>,
) -> Result<ReportRun, ReportError> {
    let store = db(state)?;
    let now = now_ms();
    let run = ReportRun {
        requested_range,
        run_id: uuid(),
        source_id: match prior {
            Some(p) => p.source_id.clone(),
            None => source(store.as_ref()).await?,
        },
        kind,
        schedule_id,
        revision_of: prior.map(|p| p.run_id.clone()),
        window_start: window.start,
        window_end: window.end,
        timezone: match kind {
            ReportRunKind::Daily => &config.timezone,
            ReportRunKind::WeeklySynthesis => &config.weekly_timezone,
        }
        .clone()
        .ok_or_else(|| fail("INVALID_CONFIG", "Select a time zone."))?,
        local_date: window.local_date,
        phase: ReportRunPhase::Queued,
        outcome: None,
        error: None,
        result: None,
        config_snapshot: snapshot(state, config).await?,
        created_at: now,
        updated_at: now,
        auto_retry: None,
    };
    let run = store.create_report_run(run).await.map_err(storage)?;
    tracing::info!(run_id=%run.run_id, window_start=run.window_start, window_end=run.window_end, explicit_range=run.requested_range.is_some(), "memory report enqueued");
    Ok(run)
}

#[tauri::command]
pub async fn run_memory_report(
    range: Option<MemoryReportRange>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<ReportRun, ReportError> {
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    let config = settings(store.as_ref()).await?;
    validate(&config, true)?;
    let timezone = config.timezone.as_deref().unwrap();
    let now = now_ms();
    let window = match &range {
        Some(range) => kernel::memory_schedule::selected_range(
            timezone,
            &range.start_date,
            &range.end_date,
            now,
        ),
        None => kernel::memory_schedule::previous_day(timezone, now),
    }
    .map_err(|error| fail("INVALID_CONFIG", &error.to_string()))?;
    // Durable store uniqueness handles scheduled requests; manual base requests reuse
    // an already-active identical window under this enqueue lock.
    for run in store.list_pending_report_runs().await.map_err(storage)? {
        if range.is_none()
            && run.requested_range.is_none()
            && run.schedule_id.is_none()
            && run.revision_of.is_none()
            && run.window_start == window.start
            && run.window_end == window.end
            && matches!(run.phase, ReportRunPhase::Queued | ReportRunPhase::Running)
        {
            return Ok(run);
        }
    }
    let run = enqueue(
        &state,
        config,
        window,
        ReportRunKind::Daily,
        None,
        None,
        range,
    )
    .await?;
    runtime.wake.notify_one();
    notify(&app);
    Ok(run)
}
#[tauri::command]
pub async fn run_weekly_memory_report(
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<ReportRun, ReportError> {
    weekly::run_now(state.inner(), &app).await
}

async fn lookup(store: &dyn Store, id: &str) -> Result<ReportRun, ReportError> {
    store
        .get_report_run(id)
        .await
        .map_err(storage)?
        .ok_or_else(|| fail("NOT_FOUND", "Report run not found."))
}
#[tauri::command]
pub async fn list_memory_runs(
    limit: Option<u32>,
    state: State<'_, AppState>,
) -> Result<Vec<ReportRun>, ReportError> {
    // Kind-agnostic: the run list keeps weekly syntheses visible for G4 promotion.
    db(&state)?
        .list_report_runs(limit.unwrap_or(20).clamp(1, 100), None)
        .await
        .map_err(storage)
}
#[tauri::command]
pub async fn get_memory_run(
    run_id: String,
    state: State<'_, AppState>,
) -> Result<ReportRun, ReportError> {
    let store = db(&state)?;
    let mut run = lookup(store.as_ref(), &run_id).await?;
    if let Some(result) = &run.result {
        if !store
            .report_evidence(result.frame_ids.clone())
            .await
            .map_err(storage)?
            .missing_frame_ids
            .is_empty()
        {
            run.error=Some(fail("SOURCE_UNAVAILABLE","Some original evidence has been deleted; the saved report retains its original provenance."));
        }
    }
    Ok(run)
}
#[tauri::command]
pub async fn get_memory_deliveries(
    run_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<ReportDelivery>, ReportError> {
    let mut items = db(&state)?
        .list_report_deliveries(&run_id)
        .await
        .map_err(storage)?;
    for item in &mut items {
        normalize_delivery_paths(item);
    }
    Ok(items)
}
/// `03 §8d` explicit recovery for a changed Telegram recipient: an attempt whose
/// immutable destination snapshot no longer matches the selected chat can never
/// dispatch, and changing settings must not redirect it silently. An explicit
/// retry is the user action that links a fresh attempt targeting the currently
/// selected chat while preserving the old attempt as reviewed. Creation happens
/// before the review so a crash between the two steps re-runs without loss.
///
/// The linked replacement set must cover the **complete** digest: cloning only
/// the unfinished chunks after an earlier chunk was confirmed would send the
/// new chat a broken `[i/N]` sequence missing its earlier parts. A chunk
/// confirmed to the old chat keeps its `Succeeded` receipt and is never re-sent
/// there, while its linked replacement delivers that chunk to the new chat for
/// the first time; a chunk already confirmed to the selected chat is skipped so
/// an explicit retry never repeats a confirmed delivery. `UnknownDelivery`
/// attempts are never auto-retargeted — `03 §8d` requires the user to review
/// them first, and they keep blocking dispatch until resolved.
async fn redirect_stale_telegram_deliveries(
    store: &dyn Store,
    run_id: &str,
    target_chat: Option<&str>,
) -> Result<(), ReportError> {
    let Some(target) = target_chat.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    let receipts = store
        .list_report_deliveries(run_id)
        .await
        .map_err(storage)?;
    for mut item in receipts
        .iter()
        .filter(|d| {
            d.destination == ReportDestination::Telegram
                && matches!(
                    d.state,
                    ReportDeliveryState::Pending
                        | ReportDeliveryState::Failed
                        | ReportDeliveryState::Succeeded
                )
        })
        .cloned()
        .collect::<Vec<_>>()
    {
        let Ok(snapshot) = serde_json::from_str::<TelegramSnapshot>(&item.destination_snapshot)
        else {
            continue;
        };
        if snapshot.chat_id == target {
            continue;
        }
        let target_confirmed = item.chunk_index.is_some()
            && receipts.iter().any(|d| {
                d.destination == ReportDestination::Telegram
                    && d.state == ReportDeliveryState::Succeeded
                    && d.chunk_index == item.chunk_index
                    && serde_json::from_str::<TelegramSnapshot>(&d.destination_snapshot)
                        .is_ok_and(|other| other.chat_id == target)
            });
        let replacement_live = receipts.iter().any(|d| {
            d.revision_of.as_deref() == Some(item.id.as_str())
                && d.destination == ReportDestination::Telegram
                && !matches!(
                    d.state,
                    ReportDeliveryState::Reviewed | ReportDeliveryState::Skipped
                )
        });
        if !replacement_live && !target_confirmed {
            let mut replacement = item.clone();
            replacement.id = uuid();
            replacement.revision_of = Some(item.id.clone());
            replacement.state = ReportDeliveryState::Pending;
            replacement.destination_snapshot = serde_json::to_string(&TelegramSnapshot {
                chat_id: target.to_owned(),
                text: snapshot.text,
            })
            .map_err(storage)?;
            replacement.message_id = None;
            replacement.error = None;
            replacement.next_attempt_at = None;
            replacement.attempt = 0;
            replacement.created_at = now_ms();
            replacement.updated_at = replacement.created_at;
            store
                .create_report_delivery(replacement)
                .await
                .map_err(storage)?;
            tracing::info!(run_id=%run_id, attempt_id=%item.id, "stale telegram destination redirected to the currently selected chat");
        }
        if item.state != ReportDeliveryState::Succeeded {
            let prior = item.state;
            item.state = ReportDeliveryState::Reviewed;
            update_delivery(store, &mut item, prior).await?;
        }
    }
    Ok(())
}
#[tauri::command]
pub async fn retry_memory_report(
    run_id: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<ReportRun, ReportError> {
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    if runtime.active.load(Ordering::Acquire) {
        return Err(fail(
            "BUSY",
            "A report or delivery is active; wait before retrying or regenerating.",
        ));
    }
    let mut run = lookup(store.as_ref(), &run_id).await?;
    if matches!(run.phase, ReportRunPhase::Queued | ReportRunPhase::Running) {
        return Err(fail("BUSY", "This report is already queued or running."));
    }
    // `03 §8d` explicit retargeting: attempts whose immutable destination snapshot
    // no longer matches the selected chat can never dispatch, and changing settings
    // must not redirect them silently. Retry links fresh attempts to the currently
    // selected recipient while preserving the old ones as reviewed.
    let current = settings(store.as_ref()).await?;
    redirect_stale_telegram_deliveries(
        store.as_ref(),
        &run_id,
        current.telegram_chat_id.as_deref(),
    )
    .await?;
    for mut item in store
        .list_report_deliveries(&run_id)
        .await
        .map_err(storage)?
    {
        if item.destination != ReportDestination::Telegram
            && item.state == ReportDeliveryState::Conflict
        {
            item.state = ReportDeliveryState::Reviewed;
            update_delivery(store.as_ref(), &mut item, ReportDeliveryState::Conflict).await?;
        }
        if item.destination == ReportDestination::Telegram
            && item.state == ReportDeliveryState::Failed
        {
            item.state = ReportDeliveryState::Pending;
            item.next_attempt_at = None;
            item.error = None;
            update_delivery(store.as_ref(), &mut item, ReportDeliveryState::Failed).await?;
        }
    }
    reopen_for_manual_retry(&mut run, now_ms());
    store
        .update_report_run(run.clone())
        .await
        .map_err(storage)?;
    runtime.wake.notify_one();
    notify(&app);
    Ok(run)
}

/// The `03 §8c` Retry transition: the same run back to queued with the failure cleared.
/// Manual Retry requeues immediately, so it clears a pending automatic retry and keeps
/// its attempt count.
fn reopen_for_manual_retry(run: &mut ReportRun, now: i64) {
    run.phase = ReportRunPhase::Queued;
    run.error = None;
    if run.result.is_none() {
        run.outcome = None;
    }
    auto_retry::clear_pending(run);
    run.updated_at = now;
}
#[tauri::command]
pub async fn regenerate_memory_report(
    run_id: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<ReportRun, ReportError> {
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    if runtime.active.load(Ordering::Acquire) {
        return Err(fail(
            "BUSY",
            "A report or delivery is active; wait before retrying or regenerating.",
        ));
    }
    let prior = lookup(store.as_ref(), &run_id).await?;
    if matches!(
        prior.phase,
        ReportRunPhase::Queued | ReportRunPhase::Running
    ) {
        return Err(fail("BUSY", "This report is already active."));
    }
    let mut config = settings(store.as_ref()).await?;
    match prior.kind {
        ReportRunKind::Daily => {
            config.timezone = Some(prior.timezone.clone());
            validate(&config, true)?;
        }
        ReportRunKind::WeeklySynthesis => {
            config.weekly_timezone = Some(prior.timezone.clone());
            weekly::validate(&config, true)?;
        }
    }
    let window = kernel::memory_schedule::DailyWindow {
        start: prior.window_start,
        end: prior.window_end,
        local_date: prior.local_date.clone(),
        due_at: now_ms(),
    };
    // Regenerate mirrors `§8c` (`03 §8e`): the linked revision keeps the prior run's
    // kind, schedule identity and explicit UTC `[start, end)` window.
    let run = enqueue(
        &state,
        config,
        window,
        prior.kind,
        prior.schedule_id.clone(),
        Some(&prior),
        prior.requested_range.clone(),
    )
    .await?;
    // `03 §8c`: Regenerate cancels the base run's pending automatic retry.
    auto_retry::cancel_for_regenerate(store.as_ref(), &prior, now_ms()).await?;
    runtime.wake.notify_one();
    notify(&app);
    Ok(run)
}
#[tauri::command]
pub async fn reset_memory_source_identity(
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<MemoryStatus, ReportError> {
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    let config = settings(store.as_ref()).await?;
    if config.enabled
        || config.telegram_enabled
        || weekly::identity_blocked(&config)
        || runtime.active.load(Ordering::Acquire)
        || store
            .list_pending_report_runs()
            .await
            .map_err(storage)?
            .iter()
            .any(|r| matches!(r.phase, ReportRunPhase::Queued | ReportRunPhase::Running))
    {
        return Err(fail(
            "BUSY",
            "Disable schedules and Telegram and finish active runs before resetting identity.",
        ));
    }
    store
        .reset_report_source_id(&uuid())
        .await
        .map_err(storage)?;
    notify(&app);
    status(&state).await
}

async fn schedule_due(state: &AppState) -> Result<(), ReportError> {
    let store = db(state)?;
    let _guard = state.memory_runtime.control.lock().await;
    check_open(&state.memory_runtime)?;
    let config = settings(store.as_ref()).await?;
    if !config.enabled {
        return Ok(());
    }
    validate(&config, false)?;
    let mut schedule: ReportScheduleState =
        setting::<Option<ReportScheduleState>>(store.as_ref(), SCHEDULE_STATE)
            .await?
            .ok_or_else(|| {
                fail(
                    "INVALID_CONFIG",
                    "Schedule activation state is missing; disable and enable the schedule again.",
                )
            })?;
    let due = kernel::memory_schedule::due_windows(
        config.timezone.as_deref().unwrap(),
        config.local_time.as_deref().unwrap(),
        schedule.activated_at,
        schedule.last_window_end,
        now_ms(),
    )
    .map_err(|_| {
        fail(
            "INVALID_CONFIG",
            "The schedule window could not be resolved.",
        )
    })?;
    if let Some((start, end)) = due.gap {
        schedule.gap_start = Some(schedule.gap_start.map_or(start, |old| old.min(start)));
        schedule.gap_end = Some(end);
        schedule.last_window_end = Some(end);
    }
    for window in due.windows {
        let end = window.end;
        enqueue(
            state,
            config.clone(),
            window,
            ReportRunKind::Daily,
            Some(schedule.schedule_id.clone()),
            None,
            None,
        )
        .await?;
        schedule.last_window_end = Some(end);
        store
            .set_setting(
                SCHEDULE_STATE,
                &serde_json::to_string(&schedule).map_err(storage)?,
            )
            .await
            .map_err(storage)?;
    }
    store
        .set_setting(
            SCHEDULE_STATE,
            &serde_json::to_string(&schedule).map_err(storage)?,
        )
        .await
        .map_err(storage)?;
    Ok(())
}

fn requested_range_in_progress(run: &ReportRun) -> Result<bool, ReportError> {
    run.requested_range
        .as_ref()
        .map(|range| {
            kernel::memory_schedule::range_is_in_progress(
                &run.timezone,
                &range.end_date,
                run.window_end,
            )
            .map_err(|_| fail("INVALID_CONFIG", "Invalid saved report range."))
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

/// Resolves the shared answer provider for daily and weekly runs (`03 §8c`/`§8e`):
/// an unsettled or uninstalled model is a visible `MODEL_UNAVAILABLE`, never a
/// silently empty report.
fn resolve_answer(
    answer: Option<Arc<inference::AnswerSidecar>>,
    settings: &Settings,
    advanced: &AdvancedConfig,
) -> Result<Arc<dyn AnswerProvider>, ReportError> {
    answer
        .ok_or_else(|| fail("MODEL_UNAVAILABLE", "Local answer model is not ready."))?
        .installed_provider_for(settings.models_answer_tier, SidecarParams::from(advanced))
        .map_err(|_| {
            fail(
                "MODEL_UNAVAILABLE",
                "The selected answer model is not installed. Download it explicitly in Models, then retry.",
            )
        })
}

/// The effective `file-only` configuration for a durable run (`03 §8c`): the snapshot's
/// captured values first, then the pre-settings-v2 legacy typed fields, and only then the
/// startup configuration. Kept as one function so the resolution order `generate` uses is
/// directly unit-tested.
fn run_advanced(
    state_advanced: &AdvancedConfig,
    config: &RunSnapshot,
    raw_snapshot: &str,
) -> AdvancedConfig {
    config
        .advanced
        .clone()
        .or_else(|| legacy_advanced(raw_snapshot))
        .map(|captured| captured.resolve(state_advanced))
        .unwrap_or_else(|| state_advanced.clone())
}

/// The `03 §8b` run deadline message: no new error code, the deadline named in the text.
fn run_deadline_error(deadline_secs: u32) -> ReportError {
    fail(
        "GENERATION_FAILED",
        &format!(
            "Report generation did not finish within its {deadline_secs} s run deadline (reports.run_deadline_secs); retry after checking the local model."
        ),
    )
}

/// Bounds one claimed daily or weekly generation by its run deadline (`03 §8b` Bounds).
/// On expiry the generation future is dropped — which aborts the in-flight report pass
/// and its sidecar stream — `deadline_hit` is set and the run fails with
/// [`run_deadline_error`]. The shared `cancel` flag is left alone, so a deadline is never
/// mistaken for shutdown and never requeues; a `stop()` that races it still wins.
async fn with_run_deadline<T>(
    runtime: &MemoryRuntime,
    deadline: tokio::time::Instant,
    deadline_secs: u32,
    generation: impl std::future::Future<Output = Result<T, ReportError>>,
) -> Result<T, ReportError> {
    match tokio::time::timeout_at(deadline, generation).await {
        Ok(result) => result,
        Err(_) => {
            runtime.deadline_hit.store(true, Ordering::Release);
            tracing::warn!(
                deadline_secs,
                "memory report run reached its run deadline; the generation was stopped"
            );
            Err(run_deadline_error(deadline_secs))
        }
    }
}

async fn generate(
    state: &AppState,
    run: &mut ReportRun,
    claimed_at: tokio::time::Instant,
) -> Result<(), ReportError> {
    if run.result.is_some() {
        return Ok(());
    }
    let store = db(state)?;
    let config: RunSnapshot = serde_json::from_str(&run.config_snapshot).map_err(storage)?;
    let settings = &config.report_settings;
    // The report depth beyond the daily UI knob is `file-only` (`03 §8`, 0.4.5 D6). It is
    // captured per run so Retry/restart preserves the configuration the run was created
    // with, while Regenerate takes a fresh snapshot (`03 §8c`). A snapshot written before
    // the move has no `advanced` section; its legacy typed fields are recovered, and only
    // when neither is present does the startup configuration apply.
    let advanced = run_advanced(&state.advanced, &config, &run.config_snapshot);
    let answer = state.answer.lock().expect("answer slot").clone();
    let report_config =
        ReportConfig::from_settings(settings.reports_daily_top_k, &advanced.reports);
    let deadline_secs = advanced.reports.run_deadline_secs;
    let deadline = claimed_at + Duration::from_secs(u64::from(deadline_secs));
    let runtime = &state.memory_runtime;
    let resolve = move || {
        let advanced = advanced.clone();
        async move { resolve_answer(answer.clone(), settings, &advanced) }
    };
    match run.kind {
        ReportRunKind::Daily => {
            let execution = with_run_deadline(
                runtime,
                deadline,
                deadline_secs,
                kernel::report_service::execute(
                    store.as_ref(),
                    kernel::report_service::ReportExecutionRequest {
                        range: ReportRange::MemoryDaily,
                        start: run.window_start,
                        end: run.window_end,
                        prompt: None,
                        timezone: Some(run.timezone.as_str()),
                        config: report_config,
                    },
                    resolve,
                    None,
                    &state.memory_runtime.cancel,
                ),
            )
            .await?;
            let evidence = store
                .report_evidence(execution.output.frame_ids.clone())
                .await
                .map_err(storage)?;
            save_execution(run, execution, evidence)
        }
        ReportRunKind::WeeklySynthesis => {
            let execution = with_run_deadline(
                runtime,
                deadline,
                deadline_secs,
                kernel::report_service::execute_weekly(
                    store.as_ref(),
                    kernel::report_service::WeeklyExecutionRequest {
                        start: run.window_start,
                        end: run.window_end,
                        timezone: run.timezone.as_str(),
                        config: report_config,
                    },
                    resolve,
                    None,
                    &state.memory_runtime.cancel,
                ),
            )
            .await?;
            let evidence = store
                .report_evidence(execution.output.frame_ids.clone())
                .await
                .map_err(storage)?;
            save_weekly_execution(run, execution, evidence)
        }
    }
}

fn save_execution(
    run: &mut ReportRun,
    execution: kernel::report_service::ReportExecution,
    evidence: ReportEvidence,
) -> Result<(), ReportError> {
    let out = execution.output;
    let in_progress = requested_range_in_progress(run)?;
    let missing_evidence = !evidence.missing_frame_ids.is_empty();
    let partial = out.truncated
        || missing_evidence
        || activity_untraced(&out)
        || (in_progress && out.mode != ReportMode::Empty);
    let as_of = if in_progress {
        format!("{IN_PROGRESS_LEAD}Selected dates are covered only as of {} (UTC); the final selected day was still in progress at enqueue time.\n\n", chrono::DateTime::<chrono::Utc>::from_timestamp_millis(run.window_end).ok_or_else(||fail("INVALID_CONFIG","Invalid saved cutoff."))?.to_rfc3339())
    } else {
        String::new()
    };
    run.outcome = Some(if out.mode == ReportMode::Empty {
        ReportOutcome::NoData
    } else if partial {
        ReportOutcome::Partial
    } else {
        ReportOutcome::Ok
    });
    run.result = Some(SavedReport {
        markdown: format!(
            "{as_of}{}{}",
            if partial {
                partial_banner(partial_causes(&out, missing_evidence))
            } else {
                String::new()
            },
            out.markdown
        ),
        model: execution.model,
        frame_ids: out.frame_ids,
        session_ids: evidence.session_ids,
        cited_frame_ids: out.cited_frame_ids,
        frames_sampled: out.frames_sampled,
        frames_summarized: out.frames_summarized,
        periods_total: out.periods_total,
        periods_covered: out.periods_covered,
        passes: out.passes,
        // `truncated` carries the report engine's own truncation flag. The other
        // PARTIAL causes (in-progress range, deleted retained evidence, untraced
        // activity) stay framed by the run outcome and coverage fields, never by this
        // metadata (`03 §8c`).
        truncated: out.truncated,
        daily_run_ids: Vec::new(),
    });
    Ok(())
}

/// The losses a PARTIAL report names (`03 §8c` Coverage outcome): sampled frames left
/// unsummarized, the pass limit, a pass still blank after its retry and recorded evidence no
/// longer retained. Sampling is never named — it is not loss. A `truncated` output with no
/// specific engine cause still names a loss rather than an empty banner.
fn engine_loss_causes(out: &ReportOutput, missing_evidence: bool) -> Vec<String> {
    let mut causes: Vec<String> = Vec::new();
    if out.frames_unsummarized > 0 {
        causes.push(format!(
            "{} of {} sampled frames could not be summarized",
            out.frames_unsummarized, out.frames_sampled
        ));
    }
    if out.pass_ceiling_reached {
        causes.push("the pass limit was reached".into());
    }
    if out.blank_passes > 0 {
        causes.push("a summary pass returned no text".into());
    }
    if missing_evidence || out.evidence_unreadable {
        causes.push("some recorded evidence is no longer retained".into());
    }
    if out.truncated && causes.is_empty() {
        causes.push("some planned evidence could not be summarized".into());
    }
    causes
}

/// Frames were summarized, but the written part names no activity traceable to one (`03 §8c`
/// Coverage outcome). An empty window has nothing to trace and stays NO_DATA.
fn activity_untraced(out: &ReportOutput) -> bool {
    out.no_cited_line && out.mode != ReportMode::Empty
}

/// Every cause a PARTIAL report names: the losses, then untraced activity, which is not a
/// loss (`03 §8c` Coverage outcome) and so never stands in for the generic loss cause.
fn partial_causes(out: &ReportOutput, missing_evidence: bool) -> Vec<String> {
    let mut causes = engine_loss_causes(out, missing_evidence);
    if activity_untraced(out) {
        causes.push(UNTRACED_CAUSE.into());
    }
    causes
}

/// `**Partial coverage:** cause; cause.`, empty when no cause is named (an in-progress
/// range is explained by its own as-of lead).
fn partial_banner(causes: Vec<String>) -> String {
    if causes.is_empty() {
        String::new()
    } else {
        format!("{PARTIAL_LEAD}{}.\n\n", causes.join("; "))
    }
}

/// The weekly PARTIAL lead names the concrete gaps (`03 §8e`): days without complete saved
/// daily coverage, then the engine's own losses and untraced activity (`03 §8c` Coverage
/// outcome). Sampling is never named. The days stay first: the weekly digest reads them.
fn weekly_partial_banner(
    out: &ReportOutput,
    missing_evidence: bool,
    missing_local_dates: &[String],
) -> String {
    let mut causes: Vec<String> = Vec::new();
    if !missing_local_dates.is_empty() {
        causes.push(format!(
            "the week is missing complete saved daily coverage for {}",
            missing_local_dates.join(", ")
        ));
    }
    causes.extend(partial_causes(out, missing_evidence));
    partial_banner(causes)
}

/// Saves a weekly synthesis with the `03 §8e` truthful statuses: `NO_DATA` for a week
/// with no saved dailies and no evidence, `PARTIAL` whenever a day lacks its saved
/// daily report, the output is truncated, recorded evidence is missing or no activity can
/// be traced to a capture, and `OK` only with complete measured coverage. Blocked and
/// failed runs never reach this save; `process_run` classifies them.
fn save_weekly_execution(
    run: &mut ReportRun,
    execution: kernel::report_service::WeeklyExecution,
    evidence: ReportEvidence,
) -> Result<(), ReportError> {
    let out = execution.output;
    let missing_local_dates = execution.missing_local_dates;
    let missing_evidence = !evidence.missing_frame_ids.is_empty();
    let partial = out.truncated
        || missing_evidence
        || activity_untraced(&out)
        || !missing_local_dates.is_empty();
    run.outcome = Some(if out.mode == ReportMode::Empty {
        ReportOutcome::NoData
    } else if partial {
        ReportOutcome::Partial
    } else {
        ReportOutcome::Ok
    });
    let banner = if partial && out.mode != ReportMode::Empty {
        weekly_partial_banner(&out, missing_evidence, &missing_local_dates)
    } else {
        String::new()
    };
    run.result = Some(SavedReport {
        markdown: format!("{banner}{}", out.markdown),
        model: execution.model,
        frame_ids: out.frame_ids,
        session_ids: evidence.session_ids,
        cited_frame_ids: out.cited_frame_ids,
        frames_sampled: out.frames_sampled,
        frames_summarized: out.frames_summarized,
        periods_total: out.periods_total,
        periods_covered: out.periods_covered,
        passes: out.passes,
        truncated: out.truncated,
        daily_run_ids: execution.daily_run_ids,
    });
    Ok(())
}

fn delivery(run: &ReportRun, destination: ReportDestination, snapshot: String) -> ReportDelivery {
    let now = now_ms();
    ReportDelivery {
        id: uuid(),
        run_id: run.run_id.clone(),
        destination,
        state: ReportDeliveryState::Pending,
        revision_of: None,
        destination_snapshot: snapshot,
        path: None,
        hash: None,
        recovery_path: None,
        chunk_index: None,
        chunk_count: None,
        message_id: None,
        error: None,
        next_attempt_at: None,
        attempt: 0,
        created_at: now,
        updated_at: now,
    }
}
async fn update_delivery(
    store: &dyn Store,
    item: &mut ReportDelivery,
    expected: ReportDeliveryState,
) -> Result<(), ReportError> {
    normalize_delivery_paths(item);
    item.updated_at = now_ms();
    if !store
        .update_report_delivery(item.clone(), expected)
        .await
        .map_err(storage)?
    {
        return Err(fail(
            "BUSY",
            "The delivery state changed; refresh before retrying.",
        ));
    }
    tracing::info!(run_id=%item.run_id, destination=?item.destination, state=?item.state, error_code=item.error.as_ref().map(|e|e.code.as_str()), "memory delivery transitioned");
    Ok(())
}

fn normalize_delivery_paths(item: &mut ReportDelivery) {
    for value in [&mut item.path, &mut item.recovery_path]
        .into_iter()
        .flatten()
    {
        *value = path_string(Path::new(value));
    }
}
/// Keep potentially blocking native reads off the cancellable report worker.
/// The closure owns only a path; cancelling its await cannot retain DB/model state.
async fn read_owned(path: &Path) -> Result<Option<Vec<u8>>, crate::memory_files::WriteFailure> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::memory_files::safe_read_owned(&path))
        .await
        .map_err(|_| crate::memory_files::WriteFailure {
            message: "The file reader stopped unexpectedly.".into(),
            conflict: false,
            recovery_path: None,
        })?
}

async fn file_delivery(
    store: &dyn Store,
    run: &ReportRun,
    destination: ReportDestination,
    path: PathBuf,
    content: String,
) -> Result<ReportDelivery, ReportError> {
    let existing = store
        .list_report_deliveries(&run.run_id)
        .await
        .map_err(storage)?;
    let superseded: std::collections::HashSet<_> = existing
        .iter()
        .filter_map(|d| d.revision_of.clone())
        .collect();
    let candidate = existing
        .into_iter()
        .filter(|d| d.destination == destination && !superseded.contains(&d.id))
        .max_by_key(|d| d.created_at);
    let mut item = match candidate {
        Some(item)
            if matches!(
                item.state,
                ReportDeliveryState::Succeeded | ReportDeliveryState::Conflict
            ) =>
        {
            return Ok(item)
        }
        Some(item)
            if !matches!(
                item.state,
                ReportDeliveryState::Skipped
                    | ReportDeliveryState::Conflict
                    | ReportDeliveryState::Reviewed
            ) =>
        {
            item
        }
        previous => {
            let mut item = delivery(
                run,
                destination,
                serde_json::to_string(&path_string(&path)).map_err(storage)?,
            );
            item.revision_of = previous.map(|p| p.id);
            item.path = Some(path_string(&path));
            item.hash = Some(format!("{:x}", Sha256::digest(content.as_bytes())));
            store.create_report_delivery(item).await.map_err(storage)?
        }
    };
    let prior = item.state;
    let ownership = store
        .get_report_file(&path_string(&path))
        .await
        .map_err(storage)?;
    if ownership
        .as_ref()
        .is_some_and(|owner| owner.source_id != run.source_id)
    {
        item.state = ReportDeliveryState::Conflict;
        item.error = Some(fail(
            "FILE_CONFLICT",
            "Another source owns this generated file.",
        ));
        update_delivery(store, &mut item, prior).await?;
        return Ok(item);
    }
    // Reconcile the persisted write intent after a crash. Matching bytes alone do
    // not prove arbitrary ownership: the intent and same-source owner must agree.
    if item.attempt > 0 && item.hash.is_some() {
        let recovered = match read_owned(&path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                item.state = if error.conflict {
                    ReportDeliveryState::Conflict
                } else {
                    ReportDeliveryState::Failed
                };
                item.error = Some(fail(
                    if error.conflict {
                        "FILE_CONFLICT"
                    } else {
                        "WRITE_FAILED"
                    },
                    &error.message,
                ));
                item.recovery_path = error.recovery_path;
                update_delivery(store, &mut item, prior).await?;
                return Ok(item);
            }
        };
        if let Some(bytes) = recovered {
            if Some(format!("{:x}", Sha256::digest(&bytes))) == item.hash {
                store
                    .save_report_file(ReportFileOwnership {
                        path: path_string(&path),
                        source_id: run.source_id.clone(),
                        run_id: run.run_id.clone(),
                        hash: item.hash.clone().unwrap(),
                        updated_at: now_ms(),
                    })
                    .await
                    .map_err(storage)?;
                item.state = ReportDeliveryState::Succeeded;
                item.error = None;
                update_delivery(store, &mut item, prior).await?;
                return Ok(item);
            }
        }
    }
    // Refresh an index's intended hash before a new write; a previous interrupted
    // intent was reconciled above before considering a different current index.
    item.hash = Some(format!("{:x}", Sha256::digest(content.as_bytes())));
    item.state = ReportDeliveryState::Sending;
    item.attempt += 1;
    item.error = None;
    update_delivery(store, &mut item, prior).await?;
    let expected = ownership.map(|owner| owner.hash);
    let write_path = path.clone();
    // Native filesystem I/O is not cancellable. If shutdown aborts this await,
    // the path/content-only writer may finish; its persisted Sending/hash intent
    // remains recoverable on restart. This is not an inference task.
    let receipt = tokio::task::spawn_blocking(move || {
        crate::memory_files::write_owned(&write_path, &content, expected.as_deref())
    })
    .await
    .map_err(|_| fail("WRITE_FAILED", "The file writer stopped unexpectedly."))?;
    match receipt {
        Ok(receipt) => {
            store
                .save_report_file(ReportFileOwnership {
                    path: path_string(&path),
                    source_id: run.source_id.clone(),
                    run_id: run.run_id.clone(),
                    hash: receipt.hash.clone(),
                    updated_at: now_ms(),
                })
                .await
                .map_err(storage)?;
            item.hash = Some(receipt.hash);
            item.state = ReportDeliveryState::Succeeded;
            item.error = None;
        }
        Err(error) => {
            item.state = if error.conflict {
                ReportDeliveryState::Conflict
            } else {
                ReportDeliveryState::Failed
            };
            item.error = Some(fail(
                if error.conflict {
                    "FILE_CONFLICT"
                } else {
                    "WRITE_FAILED"
                },
                &error.message,
            ));
            item.recovery_path = error.recovery_path;
        }
    }
    update_delivery(store, &mut item, ReportDeliveryState::Sending).await?;
    Ok(item)
}
/// The first real line of a note's report, as its index topic (`03 §8c`/`§8e`). The computed
/// section (`03 §8b`) is skipped whole, and so are the sentences code writes around the
/// report: they say nothing about what the day held.
fn index_topic(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let body = text
        .split_once("\n---\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    let mut computed = false;
    let line = body.lines().map(str::trim).find(|line| {
        if let Some(title) = heading_title(line) {
            computed = title.trim().eq_ignore_ascii_case(REPORT_TIME_HEADING);
        }
        !computed
            && !line.is_empty()
            && !line.starts_with('#')
            && !line.starts_with('>')
            && !line.starts_with("Evidence IDs")
            && !line.starts_with("**Partial")
            && !line.starts_with(IN_PROGRESS_LEAD.trim_end())
            && !line.ends_with(COUNTS_LINE_END)
            && !is_removed_lines_sentence(line)
            && *line != REPORT_NO_ACTIVITY
            && *line != REPORT_NO_ITEMS
    });
    line.map(|line| {
        format!(
            " — {}",
            line.strip_prefix("- ")
                .unwrap_or(line)
                .chars()
                .filter(|c| !matches!(c, '[' | ']' | '(' | ')' | '<' | '>' | '`' | '*' | '_'))
                .take(100)
                .collect::<String>()
        )
    })
    .unwrap_or_default()
}

async fn base_report_id(store: &dyn Store, run: &ReportRun) -> Result<Option<String>, ReportError> {
    if run.requested_range.is_none() {
        return Ok(None);
    }
    let mut current = run.clone();
    let mut seen = std::collections::HashSet::new();
    while let Some(parent_id) = current.revision_of.clone() {
        if !seen.insert(parent_id.clone()) {
            return Err(fail(
                "SOURCE_UNAVAILABLE",
                "Report revision chain is invalid.",
            ));
        }
        current = store
            .get_report_run(&parent_id)
            .await
            .map_err(storage)?
            .ok_or_else(|| {
                fail(
                    "SOURCE_UNAVAILABLE",
                    "The original range report is unavailable.",
                )
            })?;
        if current.source_id != run.source_id
            || current.requested_range != run.requested_range
            || current.window_start != run.window_start
            || current.window_end != run.window_end
        {
            return Err(fail(
                "SOURCE_UNAVAILABLE",
                "The original range report does not match this revision.",
            ));
        }
    }
    Ok(Some(current.run_id))
}

/// The path a file receipt names: the index always points at `Index.md`; a vault
/// skip names the report root, because a skipped run wrote no note file. Only the
/// file destinations (`Vault`, `Index`) reach here.
fn file_destination_path(root: &Path, destination: ReportDestination) -> PathBuf {
    if destination == ReportDestination::Index {
        root.join("Index.md")
    } else {
        root.to_path_buf()
    }
}

async fn write_files(
    store: &dyn Store,
    run: &ReportRun,
    config: &RunSnapshot,
) -> Result<(), ReportError> {
    let folder = config
        .memory
        .output_folder
        .as_deref()
        .ok_or_else(|| fail("INVALID_CONFIG", "The saved output folder is unavailable."))?;
    let root = native_path(Path::new(folder)).join("ScreenSearch");
    if run.result.is_none() {
        for dest in [ReportDestination::Vault, ReportDestination::Index] {
            if !store
                .list_report_deliveries(&run.run_id)
                .await
                .map_err(storage)?
                .iter()
                .any(|d| d.destination == dest)
            {
                let mut item = delivery(
                    run,
                    dest,
                    serde_json::to_string(&path_string(&file_destination_path(&root, dest)))
                        .map_err(storage)?,
                );
                item.state = ReportDeliveryState::Skipped;
                item.error = run.error.clone();
                store.create_report_delivery(item).await.map_err(storage)?;
                tracing::info!(run_id=%run.run_id, destination=?dest, state="skipped", outcome=?run.outcome, reason="the report has no saved result", "memory delivery skipped");
            }
        }
        return Ok(());
    }
    if run.kind == ReportRunKind::WeeklySynthesis {
        // `03 §8e`: a week with no saved daily evidence has nothing truthful to
        // synthesize, so it writes neither note nor index and records why.
        if run.outcome == Some(ReportOutcome::NoData) {
            for dest in [ReportDestination::Vault, ReportDestination::Index] {
                let path = file_destination_path(&root, dest);
                skip_delivery(
                    store,
                    run,
                    dest,
                    &path,
                    "A week without saved daily evidence writes no weekly note (NO_DATA).",
                )
                .await?;
            }
            return Ok(());
        }
        let relative = crate::memory_files::weekly_note_relative_path(run).map_err(|_| {
            fail(
                "WRITE_FAILED",
                "The saved weekly report filename is invalid.",
            )
        })?;
        let note = crate::memory_files::weekly_note(run).map_err(|_| {
            fail(
                "WRITE_FAILED",
                "Could not render the saved weekly report note.",
            )
        })?;
        let receipt = file_delivery(
            store,
            run,
            ReportDestination::Vault,
            root.join(relative),
            note,
        )
        .await?;
        if receipt.state != ReportDeliveryState::Succeeded {
            skip_delivery(
                store,
                run,
                ReportDestination::Index,
                &root.join("Index.md"),
                "The index waits for a successfully written weekly note.",
            )
            .await?;
            return Ok(());
        }
        return write_index(store, run, &root).await;
    }
    let base_id = base_report_id(store, run).await?;
    let relative = crate::memory_files::note_relative_path(
        &run.local_date,
        run.requested_range.as_ref(),
        base_id.as_deref(),
    )
    .map_err(|_| fail("WRITE_FAILED", "The saved report filename is invalid."))?;
    let note = crate::memory_files::daily_note(run, base_id.as_deref())
        .map_err(|_| fail("WRITE_FAILED", "Could not render the saved report note."))?;
    let receipt = file_delivery(
        store,
        run,
        ReportDestination::Vault,
        root.join(relative),
        note,
    )
    .await?;
    if receipt.state != ReportDeliveryState::Succeeded {
        skip_delivery(
            store,
            run,
            ReportDestination::Index,
            &root.join("Index.md"),
            "The index waits for a successfully written daily note.",
        )
        .await?;
        return Ok(());
    }
    write_index(store, run, &root).await
}

/// Records a skipped file receipt when the destination has none yet. A skipped
/// receipt is honest: it names why the destination did not run, and it is never
/// replaced by a later skip for the same destination.
async fn skip_delivery(
    store: &dyn Store,
    run: &ReportRun,
    destination: ReportDestination,
    path: &Path,
    message: &str,
) -> Result<(), ReportError> {
    if store
        .list_report_deliveries(&run.run_id)
        .await
        .map_err(storage)?
        .iter()
        .any(|d| d.destination == destination)
    {
        return Ok(());
    }
    let mut item = delivery(
        run,
        destination,
        serde_json::to_string(&path_string(path)).map_err(storage)?,
    );
    item.state = ReportDeliveryState::Skipped;
    item.error = Some(fail("WRITE_FAILED", message));
    store.create_report_delivery(item).await.map_err(storage)?;
    tracing::info!(run_id=%run.run_id, destination=?destination, state="skipped", outcome=?run.outcome, reason=message, "memory delivery skipped");
    Ok(())
}

/// The week label a weekly note's own provenance demands (`03 §8e`): the ISO week
/// of its `window_start` in its recorded IANA zone. A note that cannot name its
/// week is a conflict, never a silently skipped index row.
fn weekly_label(metadata: &crate::memory_files::Frontmatter) -> Result<String, ReportError> {
    let at = chrono::DateTime::parse_from_rfc3339(&metadata.window_start)
        .map(|value| value.timestamp_millis())
        .map_err(|_| {
            fail(
                "FILE_CONFLICT",
                "An owned weekly note has an invalid window.",
            )
        })?;
    kernel::week_label(&metadata.timezone, at).map_err(|_| {
        fail(
            "FILE_CONFLICT",
            "An owned weekly note has an invalid week label.",
        )
    })
}

/// The strict `YYYY-MM-DD` date of a verified owned daily note path. `daily_paths`
/// only contains paths this index pass hash-, source-, frontmatter- and filename-
/// verified, so its stem is a trustworthy date even after run retention deleted the
/// run record (`03 §8e`). Any other shape yields `None` rather than a guessed date.
fn verified_daily_date(relative: &str) -> Option<String> {
    let path = Path::new(relative);
    if path.parent() != Some(Path::new("Daily"))
        || path.extension().and_then(|value| value.to_str()) != Some("md")
    {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    kernel::memory_schedule::parse_date(stem).ok()?;
    Some(stem.to_owned())
}

/// The weekly entry's `days:` list (`03 §8e`): the consumed daily runs resolved to
/// local dates, oldest first, linked to their owned daily notes where one exists.
/// Pruned runs still stay in the note's frontmatter. Their surviving owned note can
/// still name and link the day; only a day with no owned note falls back to a plain
/// date from a surviving run record.
async fn weekly_day_list(
    store: &dyn Store,
    daily_run_ids: &[String],
    daily_paths: &std::collections::HashMap<String, String>,
) -> Result<String, ReportError> {
    let mut days: Vec<(String, Option<String>)> = Vec::new();
    for run_id in daily_run_ids {
        // A hash/provenance-verified owned note outlives the run record, so its
        // strictly parsed path date wins over the (possibly pruned) record.
        if let Some(day) = daily_paths.get(run_id).and_then(|relative| {
            verified_daily_date(relative).map(|date| (date, Some(relative.clone())))
        }) {
            days.push(day);
            continue;
        }
        // No verified owned note: a surviving record keeps its date as plain text,
        // never a link to a missing, edited or differently-owned note.
        if let Some(daily) = store.get_report_run(run_id).await.map_err(storage)? {
            days.push((daily.local_date, None));
        }
    }
    // Oldest first; at equal dates prefer the entry that can link so dedup keeps it.
    days.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.is_none().cmp(&b.1.is_none()))
    });
    days.dedup_by(|a, b| a.0 == b.0);
    Ok(days
        .into_iter()
        .map(|(date, path)| match path {
            Some(path) => format!("[{date}]({path})"),
            None => date,
        })
        .collect::<Vec<_>>()
        .join(", "))
}

/// Rebuild `ScreenSearch/Index.md` from the hash-verified owned notes (`03 §8e`).
/// Daily, range and weekly notes share the same provenance re-derivation; a note
/// whose filename, folder or kind does not match its frontmatter is a
/// `FILE_CONFLICT`, never an omitted row.
async fn write_index(store: &dyn Store, run: &ReportRun, root: &Path) -> Result<(), ReportError> {
    let daily_root = root.join("Daily");
    let reports_root = root.join("Reports");
    let weekly_root = root.join("Weekly");
    let mut entries = Vec::new();
    let mut daily_paths = std::collections::HashMap::new();
    let mut weekly_notes = Vec::new();
    for owned in store.list_report_files().await.map_err(storage)? {
        let native = native_path(Path::new(&owned.path));
        let path = native.as_path();
        if ![&daily_root, &reports_root, &weekly_root]
            .iter()
            .any(|folder| path.parent() == Some(folder.as_path()))
            || owned.source_id != run.source_id
        {
            continue;
        }
        let Some(bytes) = read_owned(path).await.map_err(|_| {
            fail(
                "FILE_CONFLICT",
                "An indexed output path cannot be read safely.",
            )
        })?
        else {
            continue;
        };
        if format!("{:x}", Sha256::digest(&bytes)) != owned.hash {
            continue;
        }
        let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        let note_text = String::from_utf8_lossy(&bytes);
        let metadata = crate::memory_files::parse_frontmatter(&note_text).map_err(|_| {
            fail(
                "FILE_CONFLICT",
                "An owned note has invalid provenance metadata.",
            )
        })?;
        if metadata.source_id != owned.source_id || metadata.run_id != owned.run_id {
            return Err(fail(
                "FILE_CONFLICT",
                "An owned note does not match its saved provenance.",
            ));
        }
        let label = serde_json::to_string(&metadata.status)
            .map_err(storage)?
            .trim_matches('"')
            .to_string();
        let topic = index_topic(&bytes);
        if metadata.kind == ReportRunKind::WeeklySynthesis {
            if path.parent() != Some(weekly_root.as_path()) {
                return Err(fail(
                    "FILE_CONFLICT",
                    "An owned weekly note is outside the Weekly folder.",
                ));
            }
            let Some(stem) = path.file_stem().and_then(|v| v.to_str()) else {
                return Err(fail(
                    "FILE_CONFLICT",
                    "An owned weekly note has an invalid filename.",
                ));
            };
            kernel::parse_week_label(stem).map_err(|_| {
                fail(
                    "FILE_CONFLICT",
                    "An owned weekly note has an invalid week label.",
                )
            })?;
            let week = weekly_label(&metadata)?;
            let expected = PathBuf::from("Weekly").join(format!("{week}.md"));
            if root.join(&expected) != path {
                return Err(fail(
                    "FILE_CONFLICT",
                    "An owned note filename does not match its provenance.",
                ));
            }
            weekly_notes.push((expected, week, label, topic, metadata));
            continue;
        }
        if path.parent() == Some(weekly_root.as_path()) {
            return Err(fail(
                "FILE_CONFLICT",
                "An owned daily note is inside the Weekly folder.",
            ));
        }
        let label_date = match &metadata.requested_range {
            Some(range) if range.start_date != range.end_date => {
                format!("{} to {}", range.start_date, range.end_date)
            }
            Some(range) => range.start_date.clone(),
            None => name.strip_suffix(".md").unwrap_or_default().to_owned(),
        };
        let expected = crate::memory_files::note_relative_path(
            &label_date,
            metadata.requested_range.as_ref(),
            metadata.base_run_id.as_deref(),
        )
        .map_err(|_| {
            fail(
                "FILE_CONFLICT",
                "An owned note has invalid date or filename metadata.",
            )
        })?;
        if root.join(&expected) != path {
            return Err(fail(
                "FILE_CONFLICT",
                "An owned note filename does not match its provenance.",
            ));
        }
        let relative = path_string(&expected);
        if path.parent() == Some(daily_root.as_path()) {
            daily_paths.insert(owned.run_id.clone(), relative.clone());
        }
        entries.push((
            format!("{label_date}/{relative}"),
            format!("- [{label_date}]({relative}) — {label}{topic}\n"),
        ));
    }
    for (expected, week, label, topic, metadata) in weekly_notes {
        let days = weekly_day_list(store, &metadata.daily_run_ids, &daily_paths).await?;
        let last = metadata.window_local_dates.last().ok_or_else(|| {
            fail(
                "FILE_CONFLICT",
                "An owned weekly note has no covered dates.",
            )
        })?;
        let relative = path_string(&expected);
        entries.push((
            format!("{last}/{relative}"),
            format!("- [{week}]({relative}) — {label}{topic} — days: {days}\n"),
        ));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    let content = format!(
        "# ScreenSearch memory\n\n{}",
        entries
            .into_iter()
            .map(|(_, line)| line)
            .collect::<String>()
    );
    file_delivery(
        store,
        run,
        ReportDestination::Index,
        root.join("Index.md"),
        content,
    )
    .await?;
    Ok(())
}

/// Settles a failed generation on the run (`03 §8c`/`§8e`): a missing prerequisite
/// (`MODEL_UNAVAILABLE`, `SOURCE_UNAVAILABLE`) is a visible BLOCKED; any other
/// execution error is FAILED. `process_run` is the only caller, keeping this the
/// single classification point for daily and weekly runs alike.
fn settle_generation_failure(run: &mut ReportRun, error: ReportError) {
    let blocked = error.code == "MODEL_UNAVAILABLE" || error.code == "SOURCE_UNAVAILABLE";
    run.phase = if blocked {
        ReportRunPhase::Blocked
    } else {
        ReportRunPhase::Finished
    };
    run.outcome = Some(if blocked {
        ReportOutcome::Blocked
    } else {
        ReportOutcome::Failed
    });
    run.error = Some(error);
}

/// What a failed generation does to its run.
#[derive(Debug, PartialEq, Eq)]
enum FailedGeneration {
    /// Settled BLOCKED or FAILED; file and Telegram receipts follow.
    Settled,
    /// Interrupted by shutdown and returned to queued; no receipts are recorded.
    Requeued,
}

/// Settles a failed generation (`03 §8c`). Shutdown cancellation is not an execution error:
/// shutdown "preserves recoverable durable state" and "restart changes interrupted running
/// generation to queued, preserving identity/config/window" (`03 §8c`), so an interrupted run
/// goes back to queued/null with no error, exactly as startup recovery would leave a run that
/// was still `running`. It is never persisted FAILED, so a weekly run is never recorded as a
/// missed week because the app quit (`memory_weekly::record_failed_weeks`). Every other
/// failure settles through [`settle_generation_failure`].
fn settle_failed_generation(
    run: &mut ReportRun,
    error: ReportError,
    interrupted: bool,
) -> FailedGeneration {
    if interrupted {
        // A queued base run carries no result (`03 §8c` retry "when no result exists").
        run.phase = ReportRunPhase::Queued;
        run.outcome = None;
        run.error = None;
        run.result = None;
        FailedGeneration::Requeued
    } else {
        settle_generation_failure(run, error);
        FailedGeneration::Settled
    }
}

/// The `03 §8c` automatic-retry step of a settle: only a settled FAILED run can schedule
/// one; a shutdown requeue is never an attempt and leaves `auto_retry` untouched.
fn auto_retry_on_settle(
    run: &mut ReportRun,
    settled: &FailedGeneration,
    now: i64,
) -> auto_retry::SettledRetry {
    match settled {
        FailedGeneration::Settled => auto_retry::after_settle(run, now),
        FailedGeneration::Requeued => auto_retry::SettledRetry::NotEligible,
    }
}

async fn process_run(
    state: &AppState,
    mut run: ReportRun,
    claimed_at: tokio::time::Instant,
) -> Result<(), ReportError> {
    let store = db(state)?;
    let config: RunSnapshot = serde_json::from_str(&run.config_snapshot).map_err(storage)?;
    let settled = match generate(state, &mut run, claimed_at).await {
        Err(error) => {
            // Only `stop()` sets these flags. A genuine failure (e.g. model unavailable) that
            // coincides with a quit is requeued too, on purpose: the next start retries the run
            // and settles BLOCKED/FAILED then if the cause persists, so nothing is lost.
            // A run deadline is not shutdown (`03 §8b`): it settles FAILED. A `stop()` that
            // lands during or after it still wins and requeues.
            let interrupted = shutdown_requested(&state.memory_runtime);
            settle_failed_generation(&mut run, error, interrupted)
        }
        Ok(()) => {
            run.phase = ReportRunPhase::Finished;
            run.error = None;
            FailedGeneration::Settled
        }
    };
    let settled_at = now_ms();
    // `03 §8c` automatic retry: the pending retry is written in the same store write as
    // the FAILED settle, so the weekly missed-week sweep never sees one without the other.
    // A shutdown requeue is not an attempt and never reaches this.
    let retry = auto_retry_on_settle(&mut run, &settled, settled_at);
    run.updated_at = settled_at;
    store
        .update_report_run(run.clone())
        .await
        .map_err(storage)?;
    auto_retry::log_settled(&run, retry);
    if settled == FailedGeneration::Requeued {
        tracing::info!(run_id=%run.run_id, kind=?run.kind, "memory report run interrupted by shutdown; requeued for the next start");
        return Ok(());
    }
    // Error codes and messages are product-authored (no report text, OCR or chat_id), `03 §8c`.
    tracing::info!(run_id=%run.run_id, kind=?run.kind, outcome=?run.outcome, frames_summarized=run.result.as_ref().map(|r|r.frames_summarized), run_deadline_hit=state.memory_runtime.deadline_hit.load(Ordering::Acquire), error_code=run.error.as_ref().map(|e|e.code.as_str()), error_message=run.error.as_ref().map(|e|e.message.as_str()), "memory report generation finished");
    let file_result = write_files(store.as_ref(), &run, &config).await;
    let telegram_result = deliver_telegram(state, &run, &config).await;
    file_result?;
    telegram_result?;
    Ok(())
}

/// Fires due `03 §8c` automatic retries under the control lock, like the schedulers.
async fn fire_due_auto_retries(state: &AppState) -> Result<(), ReportError> {
    let store = db(state)?;
    let _guard = state.memory_runtime.control.lock().await;
    check_open(&state.memory_runtime)?;
    auto_retry::fire_due(store.as_ref(), now_ms()).await?;
    Ok(())
}

fn order_pending_runs(runs: &mut [ReportRun]) {
    runs.sort_by_key(|run| {
        (
            run.kind == ReportRunKind::WeeklySynthesis,
            run.window_start,
            run.created_at,
        )
    });
}

pub fn start(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.store.is_none() {
        return;
    }
    let runtime = state.memory_runtime.clone();
    let handle = app.clone();
    let task=tauri::async_runtime::handle().inner().spawn(async move{
        let state=handle.state::<AppState>();
        let recovery=async{
            let store=db(&state)?;source(store.as_ref()).await?;
            store.recover_report_work(now_ms()).await.map_err(storage)?;
            Ok::<(),ReportError>(())
        }.await;
        if let Err(error)=recovery{
            tracing::error!(error_code=%error.code, error_message=%error.message, "memory report worker could not start: startup recovery failed; scheduled reports will not run");
            *runtime.last_error.lock().expect("memory error")=Some(error);notify(&handle);return;
        }
        tracing::info!("memory report worker started");
        // A failing pass repeats every 30 s; log it when the failure first appears or changes,
        // and once when it clears, not on every pass.
        let mut logged_pass_error:Option<(String,String)>=None;
        loop{
            if runtime.stopping.load(Ordering::Acquire){break;}
            let result=async{
                let mut batch_error = schedule_due(&state).await.err();
                if let Err(error) = weekly::schedule_due(&state).await { batch_error.get_or_insert(error); }
                // `03 §8c` automatic retry: after both cursors advanced (the catch-up cap
                // check reads them), before listing, so a requeued run is claimed this pass.
                if let Err(error) = fire_due_auto_retries(&state).await { batch_error.get_or_insert(error); }
                let store=db(&state)?;
                let mut runs=store.list_pending_report_runs().await.map_err(storage)?;
                order_pending_runs(&mut runs);
                for run in runs{
                    if runtime.stopping.load(Ordering::Acquire){break;}
                    let claimed={
                        let _guard=runtime.control.lock().await;
                        // Startup race guard: defer generation claims until inference
                        // init settles; a transient answer=None must not persist a
                        // permanent MODEL_UNAVAILABLE block (`03 §8c`).
                        if run.phase==ReportRunPhase::Queued&&claim_allowed(&run,runtime.inference_settled()) {
                            let claimed=store.claim_report_run(&run.run_id,now_ms()).await.map_err(storage)?;
                            if claimed{runtime.active.store(true,Ordering::Release);}claimed
                        }else{false}
                    };
                    if claimed{
                        arm_cancel_for_claim(&runtime);notify(&handle);
                        let claimed_at=tokio::time::Instant::now();
                        let result=process_run(&state,run,claimed_at).await;
                        runtime.active.store(false,Ordering::Release);notify(&handle);
                        if let Err(error) = result { batch_error.get_or_insert(error); }
                    }else if run.result.is_some(){
                        let receipts=store.list_report_deliveries(&run.run_id).await.map_err(storage)?;
                        let missing=|dest|!receipts.iter().any(|d|d.destination==dest);
                        let file_pending=receipts.iter().any(|d|d.destination!=ReportDestination::Telegram&&d.state==ReportDeliveryState::Pending);
                        let retry_telegram=receipts.iter().any(|d|d.destination==ReportDestination::Telegram&&
                            (d.state==ReportDeliveryState::Pending||d.state==ReportDeliveryState::Failed&&d.next_attempt_at.is_some_and(|at|at<=now_ms())));
                        let file_work=missing(ReportDestination::Vault)||missing(ReportDestination::Index)||file_pending;
                        if file_work||missing(ReportDestination::Telegram)||retry_telegram{
                            {let _guard=runtime.control.lock().await;check_open(&runtime)?;runtime.active.store(true,Ordering::Release);}
                            notify(&handle);
                            let recovered=async{
                                let config:RunSnapshot=serde_json::from_str(&run.config_snapshot).map_err(storage)?;
                                let file_result=if file_work{write_files(store.as_ref(),&run,&config).await}else{Ok(())};
                                let telegram_result=deliver_telegram(&state,&run,&config).await;
                                file_result?;telegram_result?;Ok::<(),ReportError>(())
                            }.await;
                            runtime.active.store(false,Ordering::Release);notify(&handle);
                            if let Err(error) = recovered { batch_error.get_or_insert(error); }
                        }
                    }
                }
                store.prune_report_runs(now_ms()-RETENTION_MS).await.map_err(storage)?;
                match batch_error { Some(error) => Err(error), None => Ok(()) }
            }.await;
            let pass_error=result.as_ref().err().map(|e|(e.code.clone(),e.message.clone()));
            if pass_error!=logged_pass_error{
                match &pass_error{
                    Some((code,message))=>tracing::warn!(error_code=%code, error_message=%message, "memory report pass failed; retrying every 30 s"),
                    None=>tracing::info!("memory report pass recovered"),
                }
                logged_pass_error=pass_error;
            }
            *runtime.last_error.lock().expect("memory error")=result.err();notify(&handle);
            tokio::select!{_=runtime.wake.notified()=>{},_=tokio::time::sleep(Duration::from_secs(30))=>{}}
        }
        tracing::info!("memory report worker stopped");
        runtime.active.store(false,Ordering::Release);notify(&handle);
    });
    *state.memory_runtime.join.lock().expect("memory worker") = Some(task);
}

async fn stop_join(mut task: tokio::task::JoinHandle<()>, timeout: Duration) {
    if tokio::time::timeout(timeout, &mut task).await.is_err() {
        task.abort();
        let _ = task.await;
    }
}
pub async fn stop(runtime: &MemoryRuntime) {
    runtime.stopping.store(true, Ordering::Release);
    runtime.cancel.store(true, Ordering::Release);
    runtime.wake.notify_one();
    let task = runtime.join.lock().expect("memory worker").take();
    if let Some(task) = task {
        stop_join(task, SHUTDOWN_TIMEOUT).await;
    }
    runtime.active.store(false, Ordering::Release);
}

#[derive(Serialize, Deserialize)]
struct TelegramSnapshot {
    chat_id: String,
    text: String,
}
fn retry_delay(attempt: u32, server_secs: u64) -> Option<Duration> {
    [30, 120, 600]
        .get(attempt.saturating_sub(1) as usize)
        .map(|base| Duration::from_secs((*base).max(server_secs)))
}
fn family_delivery_block(receipts: &[ReportDelivery], run_id: &str) -> Option<&'static str> {
    if receipts.iter().any(|d| {
        d.run_id != run_id
            && d.destination == ReportDestination::Telegram
            && d.state == ReportDeliveryState::Succeeded
    }) {
        Some("A related report revision already has confirmed Telegram delivery.")
    } else if receipts.iter().any(|d| {
        d.run_id != run_id
            && d.destination == ReportDestination::Telegram
            && d.state == ReportDeliveryState::UnknownDelivery
    }) {
        Some("A related report revision has unknown Telegram delivery; review it first.")
    } else {
        None
    }
}
async fn ancestor_delivery_block(
    store: &dyn Store,
    run: &ReportRun,
) -> Result<Option<&'static str>, ReportError> {
    let family = store
        .list_report_family_deliveries(&run.run_id)
        .await
        .map_err(storage)?;
    if let Some(reason) = family_delivery_block(&family, &run.run_id) {
        return Ok(Some(reason));
    }
    let mut ancestor = run.revision_of.clone();
    let mut visited = std::collections::HashSet::new();
    while let Some(id) = ancestor {
        if !visited.insert(id.clone()) {
            return Ok(Some(
                "Revision history is inconsistent; inspect earlier delivery before sending.",
            ));
        }
        let Some(previous) = store.get_report_run(&id).await.map_err(storage)? else {
            return Ok(Some(
                "Earlier revision history is unavailable; delivery cannot be safely repeated.",
            ));
        };
        let receipts = store.list_report_deliveries(&id).await.map_err(storage)?;
        if receipts.iter().any(|d| {
            d.destination == ReportDestination::Telegram
                && d.state == ReportDeliveryState::Succeeded
        }) {
            return Ok(Some(
                "An earlier revision already has confirmed Telegram delivery.",
            ));
        }
        if receipts.iter().any(|d| {
            d.destination == ReportDestination::Telegram
                && d.state == ReportDeliveryState::UnknownDelivery
        }) {
            return Ok(Some(
                "An earlier revision has unknown delivery; review that attempt first.",
            ));
        }
        if receipts.iter().any(|d| {
            d.destination == ReportDestination::Telegram
                && matches!(
                    d.state,
                    ReportDeliveryState::Pending | ReportDeliveryState::Sending
                )
        }) {
            return Ok(Some("An earlier revision still has pending delivery; resolve it before sending a new revision."));
        }
        ancestor = previous.revision_of;
    }
    Ok(None)
}
async fn saved_digest_chunks(
    store: &dyn Store,
    run: &ReportRun,
    chat_id: &str,
) -> Result<Option<Vec<String>>, ReportError> {
    match crate::memory_telegram::digest_chunks(run) {
        Ok(chunks) => Ok(Some(chunks)),
        Err(_) => {
            // Explicit Retry may have reopened a prior render-failure receipt.
            // Settle that same attempt rather than leaving it Pending forever.
            let receipts = store
                .list_report_deliveries(&run.run_id)
                .await
                .map_err(storage)?;
            if let Some(mut prior) = receipts.into_iter().find(|item| {
                item.destination == ReportDestination::Telegram
                    && item.chunk_index.is_none()
                    && item.state == ReportDeliveryState::Pending
            }) {
                prior.state = ReportDeliveryState::Failed;
                prior.next_attempt_at = None;
                prior.error = Some(fail(
                    "DELIVERY_FAILED",
                    "Could not render the saved report digest.",
                ));
                update_delivery(store, &mut prior, ReportDeliveryState::Pending).await?;
                return Ok(None);
            }
            let mut receipt = delivery(run, ReportDestination::Telegram, chat_id.to_owned());
            receipt.state = ReportDeliveryState::Failed;
            receipt.error = Some(fail(
                "DELIVERY_FAILED",
                "Could not render the saved report digest.",
            ));
            store
                .create_report_delivery(receipt)
                .await
                .map_err(storage)?;
            Ok(None)
        }
    }
}

fn telegram_enabled(config: &MemorySettings, kind: ReportRunKind) -> bool {
    match kind {
        ReportRunKind::Daily => config.telegram_enabled,
        ReportRunKind::WeeklySynthesis => config.weekly_telegram_enabled,
    }
}

/// Records the `03 §8d` Telegram receipts of a settled run without sending: a skip
/// receipt (disabled, not OK/PARTIAL, or blocked by an earlier revision) or the full
/// immutable chunk intents in one transaction. Returns the run's receipts when chunks
/// remain to send, `None` when there is nothing to send.
async fn record_telegram_intents(
    store: &dyn Store,
    run: &ReportRun,
    config: &RunSnapshot,
) -> Result<Option<Vec<ReportDelivery>>, ReportError> {
    let mut receipts = store
        .list_report_deliveries(&run.run_id)
        .await
        .map_err(storage)?;
    let has_chunks = receipts
        .iter()
        .any(|d| d.destination == ReportDestination::Telegram && d.chunk_index.is_some());
    let eligible = telegram_enabled(&config.memory, run.kind)
        && matches!(
            run.outcome,
            Some(ReportOutcome::Ok | ReportOutcome::Partial)
        );
    if !has_chunks
        && (eligible
            || !receipts
                .iter()
                .any(|d| d.destination == ReportDestination::Telegram))
    {
        let skip = if !telegram_enabled(&config.memory, run.kind) {
            Some(match run.kind {
                ReportRunKind::Daily => "Telegram was disabled for this report.",
                ReportRunKind::WeeklySynthesis => "Weekly Telegram was disabled for this report.",
            })
        } else if !matches!(
            run.outcome,
            Some(ReportOutcome::Ok | ReportOutcome::Partial)
        ) {
            Some("No digest is sent for a no-data, blocked or failed report.")
        } else {
            ancestor_delivery_block(store, run).await?
        };
        if let Some(reason) = skip {
            // A revisited run records its skip once, like `skip_delivery` does for files.
            if receipts.iter().any(|d| {
                d.destination == ReportDestination::Telegram
                    && d.chunk_index.is_none()
                    && d.state == ReportDeliveryState::Skipped
                    && d.error.as_ref().map(|error| error.message.as_str()) == Some(reason)
            }) {
                return Ok(None);
            }
            let mut item = delivery(
                run,
                ReportDestination::Telegram,
                serde_json::to_string(&config.memory.telegram_chat_id).map_err(storage)?,
            );
            item.state = ReportDeliveryState::Skipped;
            item.error = Some(fail("DELIVERY_FAILED", reason));
            store.create_report_delivery(item).await.map_err(storage)?;
            tracing::info!(run_id=%run.run_id, destination="telegram", state="skipped", outcome=?run.outcome, reason, "memory delivery skipped");
            return Ok(None);
        }
        let chat_id = config
            .memory
            .telegram_chat_id
            .clone()
            .ok_or_else(|| fail("INVALID_CONFIG", "Saved Telegram destination is missing."))?;
        let Some(chunks) = saved_digest_chunks(store, run, &chat_id).await? else {
            return Ok(None);
        };
        let count = chunks.len() as u32;
        // One transaction persists the full immutable digest before any send.
        let mut intents = Vec::new();
        for (index, text) in chunks.into_iter().enumerate() {
            let mut item = delivery(
                run,
                ReportDestination::Telegram,
                serde_json::to_string(&TelegramSnapshot {
                    chat_id: chat_id.clone(),
                    text,
                })
                .map_err(storage)?,
            );

            item.chunk_index = Some(index as u32);
            item.chunk_count = Some(count);
            intents.push(item);
        }
        store
            .create_report_deliveries(intents)
            .await
            .map_err(storage)?;
        receipts = store
            .list_report_deliveries(&run.run_id)
            .await
            .map_err(storage)?;
    }
    Ok(Some(receipts))
}

async fn deliver_telegram(
    state: &AppState,
    run: &ReportRun,
    config: &RunSnapshot,
) -> Result<(), ReportError> {
    let store = db(state)?;
    let Some(receipts) = record_telegram_intents(store.as_ref(), run, config).await? else {
        return Ok(());
    };
    let current = settings(store.as_ref()).await?;
    if !telegram_enabled(&current, run.kind)
        || state.memory_runtime.stopping.load(Ordering::Acquire)
    {
        return Ok(());
    }
    let mut telegram: Vec<_> = receipts
        .into_iter()
        .filter(|d| d.destination == ReportDestination::Telegram)
        .collect();
    telegram.sort_by_key(|d| (d.chunk_index, d.created_at));
    if telegram
        .iter()
        .any(|d| d.state == ReportDeliveryState::UnknownDelivery)
    {
        return Ok(());
    }
    for mut item in telegram {
        if matches!(
            item.state,
            ReportDeliveryState::Succeeded
                | ReportDeliveryState::Skipped
                | ReportDeliveryState::Reviewed
        ) {
            continue;
        }
        if item.state == ReportDeliveryState::Failed && item.next_attempt_at.is_none() {
            break;
        }
        if item.next_attempt_at.is_some_and(|at| at > now_ms()) {
            break;
        }
        // A chunk-less receipt (a skip or an unrenderable digest) snapshots only the
        // chat ID and carries no message to send; it must not abort the chunk loop.
        if item.chunk_index.is_none() {
            continue;
        }
        let payload: TelegramSnapshot =
            serde_json::from_str(&item.destination_snapshot).map_err(storage)?;
        // A changed recipient never redirects an old intent. Re-enabling the same
        // destination resumes only its previously pending immutable chunks.
        let current = settings(store.as_ref()).await?;
        if !telegram_enabled(&current, run.kind)
            || current.telegram_chat_id.as_deref() != Some(&payload.chat_id)
            || state.memory_runtime.stopping.load(Ordering::Acquire)
        {
            break;
        }
        if item.revision_of.is_none()
            && ancestor_delivery_block(store.as_ref(), run)
                .await?
                .is_some()
        {
            break;
        }
        let token = match crate::memory_telegram::credential_read(&run.source_id) {
            Ok(Some(token)) => token,
            _ => {
                let prior = item.state;
                item.state = ReportDeliveryState::Failed;
                item.next_attempt_at = None;
                item.error = Some(fail(
                    "CREDENTIAL_UNAVAILABLE",
                    "Configure an available Telegram credential, then retry.",
                ));
                update_delivery(store.as_ref(), &mut item, prior).await?;
                break;
            }
        };
        let dispatch_guard = state.memory_runtime.control.lock().await;
        let latest = settings(store.as_ref()).await?;
        if !telegram_enabled(&latest, run.kind)
            || latest.telegram_chat_id.as_deref() != Some(payload.chat_id.as_str())
            || state.memory_runtime.stopping.load(Ordering::Acquire)
        {
            break;
        }
        // In flight from `sending` until the outcome is written: a session end in that window
        // shows a shutdown block reason (`03 §7d`, `06` #168).
        let in_flight = crate::session_end::TelegramSendInFlight::begin();
        let prior = item.state;
        item.state = ReportDeliveryState::Sending;
        item.attempt += 1;
        item.next_attempt_at = None;
        item.error = None;
        update_delivery(store.as_ref(), &mut item, prior).await?;
        drop(dispatch_guard);
        let outcome =
            crate::memory_telegram::send_chunk(&token, &payload.chat_id, &payload.text).await;
        match outcome {
            crate::memory_telegram::SendOutcome::Confirmed(id) => {
                item.state = ReportDeliveryState::Succeeded;
                item.message_id = Some(id);
            }
            crate::memory_telegram::SendOutcome::Unknown => {
                item.state = ReportDeliveryState::UnknownDelivery;
                item.error=Some(fail("DELIVERY_FAILED","Telegram acceptance is unknown. Inspect the conversation before deciding whether to resend."));
            }
            crate::memory_telegram::SendOutcome::Permanent(message) => {
                item.state = ReportDeliveryState::Failed;
                item.error = Some(fail("DELIVERY_FAILED", &message));
            }
            crate::memory_telegram::SendOutcome::Retryable { after_secs } => {
                item.state = ReportDeliveryState::Failed;
                item.error = Some(fail(
                    "DELIVERY_FAILED",
                    "Telegram explicitly rejected the request temporarily.",
                ));
                item.next_attempt_at = retry_delay(item.attempt, after_secs).map(|delay| {
                    now_ms().saturating_add(i64::try_from(delay.as_millis()).unwrap_or(i64::MAX))
                });
            }
        }
        let succeeded = item.state == ReportDeliveryState::Succeeded;
        update_delivery(store.as_ref(), &mut item, ReportDeliveryState::Sending).await?;
        drop(in_flight);
        if !succeeded {
            break;
        }
    }
    Ok(())
}
#[tauri::command]
pub async fn set_telegram_token(
    token: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<MemoryStatus, ReportError> {
    if token.trim().is_empty() {
        return Err(fail("INVALID_CONFIG", "Enter a Telegram bot token."));
    }
    let store = db(&state)?;
    let source = source(store.as_ref()).await?;
    crate::memory_telegram::credential_write(&source, &token).map_err(|_| {
        fail(
            "CREDENTIAL_UNAVAILABLE",
            "Could not save the Telegram credential in Windows Credential Manager.",
        )
    })?;
    notify(&app);
    status(&state).await
}
#[tauri::command]
pub async fn clear_telegram_token(
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<MemoryStatus, ReportError> {
    let store = db(&state)?;
    let source = source(store.as_ref()).await?;
    crate::memory_telegram::credential_clear(&source).map_err(|_| {
        fail(
            "CREDENTIAL_UNAVAILABLE",
            "Could not clear the Telegram credential in Windows Credential Manager.",
        )
    })?;
    notify(&app);
    status(&state).await
}
#[tauri::command]
pub async fn resolve_telegram_delivery(
    attempt_id: String,
    resolution: TelegramDeliveryResolution,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<ReportRun, ReportError> {
    let store = db(&state)?;
    let runtime = &state.memory_runtime;
    let _guard = runtime.control.lock().await;
    check_open(runtime)?;
    let mut old = store
        .get_report_delivery(&attempt_id)
        .await
        .map_err(storage)?
        .ok_or_else(|| fail("NOT_FOUND", "Delivery attempt not found."))?;
    let run = lookup(store.as_ref(), &old.run_id).await?;
    if old.destination != ReportDestination::Telegram
        || old.state != ReportDeliveryState::UnknownDelivery
    {
        return Err(fail(
            "BUSY",
            "This attempt no longer needs an unknown-delivery decision.",
        ));
    }
    let replacement = if resolution == TelegramDeliveryResolution::Resend {
        let mut new = old.clone();
        new.id = uuid();
        new.revision_of = Some(old.id.clone());
        new.state = ReportDeliveryState::Pending;
        new.message_id = None;
        new.error = None;
        new.attempt = 0;
        new.next_attempt_at = None;
        new.created_at = now_ms();
        new.updated_at = new.created_at;
        Some(new)
    } else {
        None
    };
    old.state = ReportDeliveryState::Reviewed;
    old.updated_at = now_ms();
    if !store
        .resolve_report_delivery(old, replacement)
        .await
        .map_err(storage)?
    {
        return Err(fail(
            "BUSY",
            "Another action already resolved this delivery.",
        ));
    }
    runtime.wake.notify_one();
    notify(&app);
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn daily_work_precedes_weekly_catchup_and_weeks_remain_oldest_first() {
        let daily = run_fixture();
        let mut older = daily.clone();
        older.run_id = "older-week".into();
        older.kind = ReportRunKind::WeeklySynthesis;
        older.window_start = daily.window_start - 14;
        let mut newer = older.clone();
        newer.run_id = "newer-week".into();
        newer.window_start += 7;
        let mut runs = vec![newer, older, daily.clone()];
        order_pending_runs(&mut runs);
        let ids: Vec<_> = runs.iter().map(|run| run.run_id.as_str()).collect();
        assert_eq!(ids, [daily.run_id.as_str(), "older-week", "newer-week"]);
    }

    #[test]
    fn weekly_telegram_requires_its_own_consent_at_dispatch() {
        let mut config = MemorySettings::default();
        assert!(!telegram_enabled(&config, ReportRunKind::Daily));
        assert!(!telegram_enabled(&config, ReportRunKind::WeeklySynthesis));
        config.telegram_enabled = true;
        assert!(telegram_enabled(&config, ReportRunKind::Daily));
        assert!(!telegram_enabled(&config, ReportRunKind::WeeklySynthesis));
        config.weekly_telegram_enabled = true;
        config.telegram_enabled = false;
        assert!(!telegram_enabled(&config, ReportRunKind::Daily));
        assert!(telegram_enabled(&config, ReportRunKind::WeeklySynthesis));
        config.weekly_telegram_enabled = false;
        assert!(!telegram_enabled(&config, ReportRunKind::WeeklySynthesis));
    }

    #[test]
    fn transient_retries_are_bounded_and_honor_server_delay() {
        assert_eq!(retry_delay(1, 0), Some(Duration::from_secs(30)));
        assert_eq!(retry_delay(2, 200), Some(Duration::from_secs(200)));
        assert_eq!(retry_delay(3, 0), Some(Duration::from_secs(600)));
        assert_eq!(retry_delay(4, 0), None);
    }
    #[test]
    fn queued_generation_defers_until_inference_settles_and_delivery_resume_is_unaffected() {
        let mut run = run_fixture();
        run.phase = ReportRunPhase::Queued;
        run.result = None;
        assert!(
            !claim_allowed(&run, false),
            "a startup catch-up run must not be claimed before inference settles"
        );
        assert!(claim_allowed(&run, true));
        run.result = Some(run_fixture().result.expect("fixture result"));
        assert!(
            claim_allowed(&run, false),
            "a saved-output retry only needs delivery rework"
        );
    }
    #[tokio::test]
    async fn inference_settlement_opens_the_claim_gate_and_wakes_the_worker() {
        let runtime = MemoryRuntime::new();
        assert!(!runtime.inference_settled());
        runtime.mark_inference_settled();
        assert!(runtime.inference_settled());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), runtime.wake.notified())
                .await
                .is_ok(),
            "settlement must leave a stored wake permit for the worker loop"
        );
    }
    #[tokio::test]
    async fn retry_redirects_stale_telegram_attempts_to_the_selected_chat() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        let snapshot = |chat: &str, text: &str| {
            serde_json::to_string(&TelegramSnapshot {
                chat_id: chat.into(),
                text: text.into(),
            })
            .unwrap()
        };
        let mut first = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "chunk one"),
        );
        first.chunk_index = Some(0);
        first.chunk_count = Some(3);
        let mut second = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "chunk two"),
        );
        second.chunk_index = Some(1);
        second.chunk_count = Some(3);
        let mut failed = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "third chunk"),
        );
        failed.chunk_index = Some(2);
        failed.chunk_count = Some(3);
        failed.state = ReportDeliveryState::Failed;
        store
            .create_report_deliveries(vec![first.clone(), second.clone(), failed.clone()])
            .await
            .unwrap();
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        for old in [&first, &second, &failed] {
            let stored = items.iter().find(|d| d.id == old.id).unwrap();
            assert_eq!(
                stored.state,
                ReportDeliveryState::Reviewed,
                "the old attempt is preserved as reviewed, never retargeted in place"
            );
            assert_eq!(stored.destination_snapshot, old.destination_snapshot);
        }
        let expected = ["chunk one", "chunk two", "third chunk"];
        let linked: Vec<_> = items
            .iter()
            .filter(|d| d.state == ReportDeliveryState::Pending)
            .collect();
        assert_eq!(linked.len(), 3);
        for d in &linked {
            let snap: TelegramSnapshot = serde_json::from_str(&d.destination_snapshot).unwrap();
            assert_eq!(snap.chat_id, "new-chat");
            assert_eq!(snap.text, expected[d.chunk_index.unwrap() as usize]);
            assert!(d.revision_of.is_some());
            assert_eq!(d.attempt, 0);
        }
        // A second explicit retry creates no further attempts.
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        assert_eq!(
            store
                .list_report_deliveries(&run.run_id)
                .await
                .unwrap()
                .len(),
            6
        );
        // A matching-chat failure is left for the ordinary retry reset, and an
        // absent selected chat cannot redirect anything.
        let mut same = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("new-chat", "same chat"),
        );
        same.state = ReportDeliveryState::Failed;
        store.create_report_delivery(same.clone()).await.unwrap();
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_report_delivery(&same.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ReportDeliveryState::Failed
        );
        redirect_stale_telegram_deliveries(&store, &run.run_id, None)
            .await
            .unwrap();
        assert_eq!(
            store
                .list_report_deliveries(&run.run_id)
                .await
                .unwrap()
                .len(),
            7
        );
    }
    #[tokio::test]
    async fn retarget_after_confirmed_chunk_recreates_the_complete_digest_for_the_new_chat() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        let snapshot = |chat: &str, text: &str| {
            serde_json::to_string(&TelegramSnapshot {
                chat_id: chat.into(),
                text: text.into(),
            })
            .unwrap()
        };
        let mut confirmed = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "[1/3] chunk one"),
        );
        confirmed.chunk_index = Some(0);
        confirmed.chunk_count = Some(3);
        confirmed.state = ReportDeliveryState::Succeeded;
        confirmed.message_id = Some(41);
        confirmed.attempt = 1;
        let mut failed = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "[2/3] chunk two"),
        );
        failed.chunk_index = Some(1);
        failed.chunk_count = Some(3);
        failed.state = ReportDeliveryState::Failed;
        failed.attempt = 1;
        failed.error = Some(fail("DELIVERY_FAILED", "explicit rejection"));
        let mut leftover = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "[3/3] chunk three"),
        );
        leftover.chunk_index = Some(2);
        leftover.chunk_count = Some(3);
        store
            .create_report_deliveries(vec![confirmed.clone(), failed.clone(), leftover.clone()])
            .await
            .unwrap();
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        let stored = items.iter().find(|d| d.id == confirmed.id).unwrap();
        assert_eq!(
            stored.state,
            ReportDeliveryState::Succeeded,
            "a confirmed chunk keeps its receipt instead of being flagged reviewed"
        );
        assert_eq!(stored.message_id, Some(41));
        assert_eq!(stored.destination_snapshot, confirmed.destination_snapshot);
        for old in [&failed, &leftover] {
            assert_eq!(
                items.iter().find(|d| d.id == old.id).unwrap().state,
                ReportDeliveryState::Reviewed
            );
        }
        let texts = ["[1/3] chunk one", "[2/3] chunk two", "[3/3] chunk three"];
        let linked: Vec<_> = items
            .iter()
            .filter(|d| d.state == ReportDeliveryState::Pending)
            .collect();
        assert_eq!(
            linked.len(),
            3,
            "the new recipient must receive every digest chunk, including the confirmed one"
        );
        for d in &linked {
            let snap: TelegramSnapshot = serde_json::from_str(&d.destination_snapshot).unwrap();
            assert_eq!(snap.chat_id, "new-chat");
            assert_eq!(snap.text, texts[d.chunk_index.unwrap() as usize]);
            assert_eq!(d.chunk_count, Some(3));
            assert_eq!(d.attempt, 0);
            assert!(d.revision_of.is_some());
        }
        let first = linked
            .iter()
            .find(|d| d.chunk_index == Some(0))
            .expect("the confirmed chunk has a linked replacement");
        assert_eq!(first.revision_of.as_deref(), Some(confirmed.id.as_str()));
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(
            items.len(),
            6,
            "a repeated explicit retry adds no further replacements"
        );
        assert_eq!(
            items.iter().find(|d| d.id == confirmed.id).unwrap().state,
            ReportDeliveryState::Succeeded
        );
    }
    #[tokio::test]
    async fn retargeting_back_to_a_settled_chat_never_repeats_confirmed_chunks() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        let snapshot = |chat: &str, text: &str| {
            serde_json::to_string(&TelegramSnapshot {
                chat_id: chat.into(),
                text: text.into(),
            })
            .unwrap()
        };
        let mut settled = Vec::new();
        for index in 0..2u32 {
            let mut item = delivery(
                &run,
                ReportDestination::Telegram,
                snapshot("chat-a", &format!("chunk {index}")),
            );
            item.chunk_index = Some(index);
            item.chunk_count = Some(2);
            item.state = ReportDeliveryState::Succeeded;
            item.message_id = Some(i64::from(index) + 1);
            settled.push(item);
        }
        store
            .create_report_deliveries(settled.clone())
            .await
            .unwrap();
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("chat-b"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        for mut item in items
            .iter()
            .filter(|d| d.state == ReportDeliveryState::Pending)
            .cloned()
        {
            let prior = item.state;
            item.state = ReportDeliveryState::Succeeded;
            update_delivery(&store, &mut item, prior).await.unwrap();
        }
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("chat-a"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(
            items.len(),
            4,
            "a settled chat must not receive a second copy of its confirmed chunks"
        );
        assert!(items
            .iter()
            .all(|d| d.state == ReportDeliveryState::Succeeded));
        for item in &settled {
            let stored = items.iter().find(|d| d.id == item.id).unwrap();
            assert_eq!(stored.state, ReportDeliveryState::Succeeded);
            assert_eq!(stored.message_id, item.message_id);
        }
    }
    #[tokio::test]
    async fn retarget_never_touches_unknown_delivery_attempts() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        let snapshot = |chat: &str, text: &str| {
            serde_json::to_string(&TelegramSnapshot {
                chat_id: chat.into(),
                text: text.into(),
            })
            .unwrap()
        };
        let mut unknown = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "[1/2] chunk one"),
        );
        unknown.chunk_index = Some(0);
        unknown.chunk_count = Some(2);
        unknown.state = ReportDeliveryState::UnknownDelivery;
        unknown.attempt = 1;
        unknown.error = Some(fail("DELIVERY_FAILED", "acceptance unknown"));
        let mut failed = delivery(
            &run,
            ReportDestination::Telegram,
            snapshot("old-chat", "[2/2] chunk two"),
        );
        failed.chunk_index = Some(1);
        failed.chunk_count = Some(2);
        failed.state = ReportDeliveryState::Failed;
        store
            .create_report_deliveries(vec![unknown.clone(), failed.clone()])
            .await
            .unwrap();
        redirect_stale_telegram_deliveries(&store, &run.run_id, Some("new-chat"))
            .await
            .unwrap();
        let items = store.list_report_deliveries(&run.run_id).await.unwrap();
        let stored = items.iter().find(|d| d.id == unknown.id).unwrap();
        assert_eq!(stored.state, ReportDeliveryState::UnknownDelivery);
        assert_eq!(stored.destination_snapshot, unknown.destination_snapshot);
        assert!(
            items
                .iter()
                .all(|d| d.revision_of.as_deref() != Some(unknown.id.as_str())),
            "an unknown delivery is resolved by the user, never auto-retargeted"
        );
        assert_eq!(
            items.iter().find(|d| d.id == failed.id).unwrap().state,
            ReportDeliveryState::Reviewed
        );
        let retargeted: Vec<_> = items
            .iter()
            .filter(|d| d.state == ReportDeliveryState::Pending)
            .collect();
        assert_eq!(retargeted.len(), 1);
        assert_eq!(retargeted[0].chunk_index, Some(1));
    }
    #[tokio::test]
    async fn shutdown_cancels_active_report_and_joins_worker() {
        let runtime = MemoryRuntime::new();
        let cancel = runtime.cancel.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = started.send(());
            while !cancel.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        });
        *runtime.join.lock().unwrap() = Some(task);
        ready.await.unwrap();
        stop(&runtime).await;
        assert!(runtime.cancel.load(Ordering::Acquire));
        assert!(runtime.join.lock().unwrap().is_none());
        assert!(runtime.stopping.load(Ordering::Acquire));
    }
    #[test]
    fn shutdown_that_races_a_claim_still_reads_as_interrupted() {
        let runtime = MemoryRuntime::new();
        // Normal claim: nothing to interrupt.
        arm_cancel_for_claim(&runtime);
        assert!(!runtime.cancel.load(Ordering::Acquire));
        assert!(!shutdown_requested(&runtime));
        // `stop()` landed after the worker's stopping check but before its claim reset: the
        // reset must not erase the shutdown, and `process_run` must still requeue.
        runtime.stopping.store(true, Ordering::Release);
        runtime.cancel.store(true, Ordering::Release);
        arm_cancel_for_claim(&runtime);
        assert!(runtime.cancel.load(Ordering::Acquire));
        assert!(shutdown_requested(&runtime));
        // Even if `cancel` reads false, `stopping` alone marks the failure as an interruption.
        runtime.cancel.store(false, Ordering::Release);
        assert!(shutdown_requested(&runtime));
    }
    #[tokio::test]
    async fn shutdown_bound_aborts_and_joins_unresponsive_worker() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _sender = sender;
            std::future::pending::<()>().await;
        });
        stop_join(task, Duration::from_millis(10)).await;
        assert!(
            receiver.await.is_err(),
            "joined worker dropped its owned resources"
        );
    }
    fn run_fixture() -> ReportRun {
        ReportRun {
            requested_range: None,
            run_id: "report-fixture".into(),
            source_id: "source-fixture".into(),
            kind: ReportRunKind::Daily,
            schedule_id: None,
            revision_of: None,
            window_start: 0,
            window_end: 86400000,
            timezone: "UTC".into(),
            local_date: "1970-01-01".into(),
            phase: ReportRunPhase::Finished,
            outcome: Some(ReportOutcome::NoData),
            error: None,
            result: Some(SavedReport {
                markdown: "No captured content in this time range.".into(),
                model: None,
                frame_ids: vec![],
                session_ids: vec![],
                cited_frame_ids: vec![],
                frames_sampled: 0,
                frames_summarized: 0,
                periods_total: 0,
                periods_covered: 0,
                passes: 0,
                truncated: false,
                daily_run_ids: Vec::new(),
            }),
            config_snapshot: "{}".into(),
            created_at: 1,
            updated_at: 1,
            auto_retry: None,
        }
    }
    #[tokio::test]
    async fn interrupted_write_reconciles_durable_intent_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        let store = SqliteStore::open_in_memory().unwrap();
        let run = run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        let content = "Durable generated note";
        let mut item = delivery(
            &run,
            ReportDestination::Vault,
            serde_json::to_string(&path_string(&path)).unwrap(),
        );
        item.path = Some(path_string(&path));
        item.hash = Some(format!("{:x}", Sha256::digest(content.as_bytes())));
        item.state = ReportDeliveryState::Sending;
        item.attempt = 1;
        store.create_report_delivery(item.clone()).await.unwrap();
        crate::memory_files::write_owned(&path, content, None).unwrap();
        store.recover_report_work(now_ms()).await.unwrap();
        let recovered = file_delivery(
            &store,
            &run,
            ReportDestination::Vault,
            path.clone(),
            content.into(),
        )
        .await
        .unwrap();
        assert_eq!(recovered.state, ReportDeliveryState::Succeeded);
        assert_eq!(recovered.id, item.id);
        assert_eq!(std::fs::read_to_string(path).unwrap(), content);
        assert_eq!(
            store
                .list_report_deliveries(&run.run_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn confirmed_and_unknown_revision_deliveries_block_automatic_repeat() {
        let run = run_fixture();
        let mut receipt = delivery(&run, ReportDestination::Telegram, "{}".into());
        receipt.state = ReportDeliveryState::Succeeded;
        assert!(family_delivery_block(&[receipt.clone()], "other-revision").is_some());
        assert!(family_delivery_block(&[receipt.clone()], &run.run_id).is_none());
        receipt.state = ReportDeliveryState::UnknownDelivery;
        assert!(family_delivery_block(&[receipt.clone()], "other-revision").is_some());
        receipt.state = ReportDeliveryState::Reviewed;
        assert!(family_delivery_block(&[receipt], "other-revision").is_none());
    }
    #[test]
    fn current_day_real_evidence_is_partial_but_empty_is_still_no_data() {
        let mut run = run_fixture();
        run.requested_range = Some(MemoryReportRange {
            start_date: "1970-01-01".into(),
            end_date: "1970-01-01".into(),
        });
        run.window_end = 43_200_000;
        let output = |mode, truncated| kernel::report_service::ReportExecution {
            output: ReportOutput {
                markdown: "Observed activity".into(),
                frame_ids: vec![1],
                cited_frame_ids: vec![1],
                mode,
                periods_total: 1,
                periods_covered: 1,
                frames_sampled: 1,
                frames_summarized: 1,
                passes: 1,
                truncated,
                pass_ceiling_reached: false,
                blank_passes: 0,
                pass_retries: 0,
                frames_unsummarized: 0,
                evidence_unreadable: false,
                no_cited_line: false,
                items_removed: 0,
            },
            model: Some("local-model".into()),
        };
        save_execution(
            &mut run,
            output(ReportMode::SinglePass, false),
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        let saved = run.result.as_ref().unwrap();
        assert!(
            !saved.truncated,
            "complete elapsed coverage of an in-progress range is partial, not truncated"
        );
        assert!(saved.markdown.contains("1970-01-01T12:00:00+00:00"));
        assert!(saved.markdown.contains("In-progress coverage"));
        // Deleted retained evidence is the other non-engine PARTIAL cause and must
        // not claim the engine bounded the output either.
        save_execution(
            &mut run,
            output(ReportMode::SinglePass, false),
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![1],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        assert!(!run.result.as_ref().unwrap().truncated);
        // The engine's own truncation flag is what the saved metadata preserves.
        save_execution(
            &mut run,
            output(ReportMode::SinglePass, true),
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        assert!(run.result.as_ref().unwrap().truncated);
        let mut empty = output(ReportMode::Empty, false);
        empty.output.frame_ids.clear();
        empty.output.cited_frame_ids.clear();
        empty.output.frames_summarized = 0;
        empty.output.frames_sampled = 0;
        empty.model = None;
        save_execution(
            &mut run,
            empty,
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::NoData));
        assert!(!run.result.as_ref().unwrap().truncated);
        assert_eq!(run.window_end, 43_200_000);
    }

    #[tokio::test]
    async fn selected_notes_are_isolated_and_revisions_reuse_original_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = RunSnapshot {
            version: 1,
            memory: MemorySettings {
                output_folder: Some(path_string(dir.path())),
                ..Default::default()
            },
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: None,
            coverage_rule: None,
        };
        let mut first = run_fixture();
        first.run_id = uuid();
        first.requested_range = Some(MemoryReportRange {
            start_date: "1970-01-01".into(),
            end_date: "1970-01-01".into(),
        });
        let mut second = first.clone();
        second.run_id = uuid();
        let mut daily = run_fixture();
        daily.run_id = uuid();
        for run in [&first, &second, &daily] {
            store.create_report_run(run.clone()).await.unwrap();
            write_files(&store, run, &config).await.unwrap();
        }
        let relative = crate::memory_files::note_relative_path(
            &first.local_date,
            first.requested_range.as_ref(),
            Some(&first.run_id),
        )
        .unwrap();
        let path = dir.path().join("ScreenSearch").join(relative);
        let original = std::fs::read_to_string(&path).unwrap();
        let mut revision = first.clone();
        revision.run_id = uuid();
        revision.revision_of = Some(first.run_id.clone());
        store.create_report_run(revision.clone()).await.unwrap();
        assert_eq!(
            base_report_id(&store, &revision).await.unwrap(),
            Some(first.run_id.clone())
        );
        write_files(&store, &revision, &config).await.unwrap();
        let revised = std::fs::read_to_string(&path).unwrap();
        assert_ne!(original, revised);
        let metadata = crate::memory_files::parse_frontmatter(&revised).unwrap();
        assert_eq!(metadata.run_id, revision.run_id);
        assert_eq!(metadata.base_run_id, Some(first.run_id.clone()));
        assert_eq!(metadata.requested_range, first.requested_range);
        let index = std::fs::read_to_string(dir.path().join("ScreenSearch/Index.md")).unwrap();
        assert!(index.contains("Daily/1970-01-01.md"));
        assert_eq!(index.matches("](Reports/").count(), 2);
        assert_eq!(store.list_report_files().await.unwrap().len(), 4);
        revision.revision_of = Some(uuid());
        assert!(base_report_id(&store, &revision).await.is_err());
    }

    fn stamp(value: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(value)
            .expect("fixture timestamp")
            .timestamp_millis()
    }

    fn file_config(dir: &tempfile::TempDir) -> RunSnapshot {
        RunSnapshot {
            version: 1,
            memory: MemorySettings {
                output_folder: Some(path_string(dir.path())),
                ..Default::default()
            },
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: None,
            coverage_rule: None,
        }
    }

    #[test]
    fn run_snapshot_captures_the_advanced_report_configuration() {
        let mut advanced = AdvancedConfig::default();
        advanced.reports.weekly_top_k = 7;
        advanced.reports.map_reduce_min_frames = 5;
        advanced.sidecar.ngl = 12;
        advanced.sidecar.device = None;
        advanced.sidecar.ctx_size = 4096;
        advanced.sidecar.kv_cache_type = KvCacheType::F16;
        advanced.sidecar.flash_attn = FlashAttnSetting::On;

        let snapshot = RunSnapshot {
            version: 1,
            memory: MemorySettings::default(),
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: Some(RunAdvancedSnapshot::capture(&advanced)),
            coverage_rule: None,
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let restored: RunSnapshot = serde_json::from_str(&json).unwrap();

        // A later `advanced.toml` edit must not change a resumed run's report depth or
        // inference parameters (`03 §8c` Retry/restart preserves configuration).
        let mut startup = AdvancedConfig::default();
        startup.reports.weekly_top_k = 200;
        startup.reports.map_reduce_min_frames = 20;
        startup.sidecar.ngl = 99;
        startup.sidecar.device = Some("Vulkan0".into());
        startup.sidecar.ctx_size = 8192;
        startup.sidecar.kv_cache_type = KvCacheType::Q8_0;
        startup.sidecar.flash_attn = FlashAttnSetting::Auto;
        let effective = restored
            .advanced
            .as_ref()
            .expect("snapshot carries the advanced config")
            .resolve(&startup);
        assert_eq!(effective.reports.weekly_top_k, 7, "run depth wins");
        assert_eq!(effective.reports.map_reduce_min_frames, 5);
        assert_eq!(effective.sidecar.ngl, 12);
        assert_eq!(effective.sidecar.ctx_size, 4096);
        assert_eq!(effective.sidecar.kv_cache_type, KvCacheType::F16);
        assert_eq!(effective.sidecar.flash_attn, FlashAttnSetting::On);
        assert_eq!(effective.sidecar.device, None, "captured null device wins");
        // A key a report does not read still follows the startup configuration.
        assert_eq!(
            effective.sidecar.idle_ttl_secs,
            startup.sidecar.idle_ttl_secs
        );
    }

    // ---- A160 (`03 §8b` Bounds, `03 §8c` Coverage outcome): run deadline, stamp, knobs ----

    fn running_run() -> ReportRun {
        let mut run = run_fixture();
        run.phase = ReportRunPhase::Running;
        run.outcome = None;
        run.result = None;
        run
    }

    #[tokio::test]
    async fn run_deadline_settles_failed_with_deadline_message() {
        let runtime = MemoryRuntime::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        let error = with_run_deadline(
            &runtime,
            deadline,
            3_600,
            std::future::pending::<Result<(), ReportError>>(),
        )
        .await
        .expect_err("a generation past its deadline fails");
        assert_eq!(error.code, "GENERATION_FAILED");
        assert!(
            error.message.contains("3600 s run deadline"),
            "{}",
            error.message
        );
        assert!(error.message.contains("reports.run_deadline_secs"));
        assert!(runtime.deadline_hit.load(Ordering::Acquire));
        assert!(
            !runtime.cancel.load(Ordering::Acquire),
            "a deadline never raises the shutdown flag"
        );
        // A generation that finishes in time is untouched.
        let finished = with_run_deadline(
            &MemoryRuntime::new(),
            tokio::time::Instant::now() + Duration::from_secs(60),
            3_600,
            async { Ok::<u32, ReportError>(7) },
        )
        .await
        .unwrap();
        assert_eq!(finished, 7);
    }

    #[tokio::test]
    async fn run_deadline_is_failed_not_requeued() {
        let runtime = MemoryRuntime::new();
        let error = with_run_deadline(
            &runtime,
            tokio::time::Instant::now() + Duration::from_millis(20),
            600,
            std::future::pending::<Result<(), ReportError>>(),
        )
        .await
        .unwrap_err();
        let mut run = running_run();
        let interrupted = shutdown_requested(&runtime);
        assert!(!interrupted, "a deadline is not shutdown");
        assert_eq!(
            settle_failed_generation(&mut run, error, interrupted),
            FailedGeneration::Settled
        );
        assert_eq!(run.phase, ReportRunPhase::Finished);
        assert_eq!(run.outcome, Some(ReportOutcome::Failed));
        let error = run.error.expect("deadline error is persisted");
        assert_eq!(error.code, "GENERATION_FAILED");
        assert!(error.message.contains("run deadline"));
    }

    #[tokio::test]
    async fn shutdown_during_a_deadline_still_requeues() {
        let runtime = MemoryRuntime::new();
        let error = with_run_deadline(
            &runtime,
            tokio::time::Instant::now() + Duration::from_millis(20),
            600,
            std::future::pending::<Result<(), ReportError>>(),
        )
        .await
        .unwrap_err();
        // `stop()` lands while the deadline settles: shutdown wins.
        runtime.stopping.store(true, Ordering::Release);
        runtime.cancel.store(true, Ordering::Release);
        let mut run = running_run();
        assert_eq!(
            settle_failed_generation(&mut run, error, shutdown_requested(&runtime)),
            FailedGeneration::Requeued
        );
        assert_eq!(run.phase, ReportRunPhase::Queued);
        assert_eq!(run.error, None);
    }

    #[test]
    fn deadline_flag_is_cleared_at_the_next_claim() {
        let runtime = MemoryRuntime::new();
        runtime.deadline_hit.store(true, Ordering::Release);
        arm_cancel_for_claim(&runtime);
        assert!(!runtime.deadline_hit.load(Ordering::Acquire));
        assert!(!runtime.cancel.load(Ordering::Acquire));
        // A shutdown that already began is still re-asserted at the claim.
        runtime.deadline_hit.store(true, Ordering::Release);
        runtime.stopping.store(true, Ordering::Release);
        arm_cancel_for_claim(&runtime);
        assert!(!runtime.deadline_hit.load(Ordering::Acquire));
        assert!(runtime.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn new_runs_carry_coverage_rule_3_and_older_runs_keep_their_own() {
        let snapshot = RunSnapshot {
            version: 1,
            memory: MemorySettings::default(),
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: Some(RunAdvancedSnapshot::capture(&AdvancedConfig::default())),
            coverage_rule: Some(COVERAGE_RULE),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["coverage_rule"], 3);
        // The note frontmatter reads the stamp from the run's snapshot.
        let mut run = run_fixture();
        run.config_snapshot = json;
        run.outcome = Some(ReportOutcome::Ok);
        let note = crate::memory_files::daily_note(&run, None).unwrap();
        let metadata = crate::memory_files::parse_frontmatter(&note).unwrap();
        assert_eq!(metadata.coverage_rule, Some(3));
        assert_eq!(metadata.schema, 1, "an additive key needs no schema bump");
        // A run enqueued under rule 2 keeps that stamp in its note.
        let mut rule_2_value = value.clone();
        rule_2_value["coverage_rule"] = 2.into();
        let mut rule_2 = run_fixture();
        rule_2.config_snapshot = rule_2_value.to_string();
        rule_2.outcome = Some(ReportOutcome::Ok);
        let note = crate::memory_files::daily_note(&rule_2, None).unwrap();
        assert_eq!(
            crate::memory_files::parse_frontmatter(&note)
                .unwrap()
                .coverage_rule,
            Some(2)
        );
        // A snapshot written before the stamp still parses and carries none.
        let mut old_value = value.clone();
        old_value
            .as_object_mut()
            .unwrap()
            .remove("coverage_rule")
            .expect("the stamp was written");
        let old = old_value.to_string();
        let parsed: RunSnapshot = serde_json::from_str(&old).unwrap();
        assert_eq!(parsed.coverage_rule, None);
        let mut legacy = run_fixture();
        legacy.config_snapshot = old;
        legacy.outcome = Some(ReportOutcome::Ok);
        let note = crate::memory_files::daily_note(&legacy, None).unwrap();
        assert!(!note.contains("coverage_rule"));
        assert_eq!(
            crate::memory_files::parse_frontmatter(&note)
                .unwrap()
                .coverage_rule,
            None
        );
    }

    #[test]
    fn reply_budget_setting_replaces_the_constant_for_daily_weekly_and_recall() {
        let mut enqueued = AdvancedConfig::default();
        enqueued.reports.reply_budget = 4_096;
        enqueued.reports.first_token_timeout_secs = 45;
        enqueued.reports.run_deadline_secs = 900;
        let snapshot = RunSnapshot {
            version: 1,
            memory: MemorySettings::default(),
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: Some(RunAdvancedSnapshot::capture(&enqueued)),
            coverage_rule: Some(COVERAGE_RULE),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let restored: RunSnapshot = serde_json::from_str(&json).unwrap();
        // A later `advanced.toml` edit does not change a resumed daily/weekly run.
        let mut startup = AdvancedConfig::default();
        startup.reports.reply_budget = 1_024;
        startup.reports.first_token_timeout_secs = 300;
        startup.reports.run_deadline_secs = 7_200;
        let effective = run_advanced(&startup, &restored, &json);
        let daily_and_weekly = ReportConfig::from_settings(40, &effective.reports);
        assert_eq!(daily_and_weekly.reply_budget, 4_096);
        assert_eq!(daily_and_weekly.first_token_timeout_secs, 45);
        assert_eq!(effective.reports.run_deadline_secs, 900);
        // On-demand Recall reads the startup configuration directly.
        let recall = ReportConfig::from_settings(40, &startup.reports);
        assert_eq!(recall.reply_budget, 1_024);
        assert_eq!(recall.first_token_timeout_secs, 300);
        // A snapshot captured before these keys existed follows the startup values.
        let mut older = RunAdvancedSnapshot::capture(&enqueued);
        older.reply_budget = None;
        older.first_token_timeout_secs = None;
        older.run_deadline_secs = None;
        let resolved = older.resolve(&startup);
        assert_eq!(resolved.reports.reply_budget, 1_024);
        assert_eq!(resolved.reports.run_deadline_secs, 7_200);
    }

    #[test]
    fn legacy_run_snapshots_keep_their_moved_report_configuration() {
        // The pre-settings-v2 shape: the moved keys were typed fields of `Settings`.
        let legacy = r#"{
            "version": 1,
            "memory": {},
            "report_settings": {
                "reports_weekly_top_k": 11,
                "reports_map_reduce_min_frames": 9,
                "sidecar_ngl": 7,
                "sidecar_device": null,
                "sidecar_ctx_size": 2048,
                "sidecar_kv_cache_type": "q4_0",
                "sidecar_flash_attn": "off"
            },
            "model_at_enqueue": null
        }"#;
        let captured = legacy_advanced(legacy).expect("legacy snapshot fields recovered");
        let mut startup = AdvancedConfig::default();
        startup.sidecar.device = Some("Vulkan0".into());
        let effective = captured.resolve(&startup);
        assert_eq!(effective.reports.weekly_top_k, 11);
        assert_eq!(effective.reports.map_reduce_min_frames, 9);
        assert_eq!(effective.sidecar.ngl, 7);
        assert_eq!(effective.sidecar.ctx_size, 2048);
        assert_eq!(effective.sidecar.kv_cache_type, KvCacheType::Q4_0);
        assert_eq!(effective.sidecar.flash_attn, FlashAttnSetting::Off);
        assert_eq!(effective.sidecar.device, None);

        // No legacy fields: the caller falls back to the startup configuration.
        assert!(legacy_advanced(r#"{"report_settings": {}}"#).is_none());
        assert!(legacy_advanced(r#"{"report_settings": {"sidecar_ngl": 7}}"#).is_some());
    }

    #[test]
    fn generate_resolution_prefers_the_snapshot_over_a_changed_startup_config() {
        let mut startup = AdvancedConfig::default();
        startup.reports.weekly_top_k = 200;
        startup.reports.map_reduce_min_frames = 20;

        let mut captured = AdvancedConfig::default();
        captured.reports.weekly_top_k = 7;
        captured.reports.map_reduce_min_frames = 5;
        let snapshot = RunSnapshot {
            version: 1,
            memory: MemorySettings::default(),
            report_settings: Settings::default(),
            model_at_enqueue: None,
            advanced: Some(RunAdvancedSnapshot::capture(&captured)),
            coverage_rule: None,
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let effective = run_advanced(&startup, &snapshot, &json);
        assert_eq!(effective.reports.weekly_top_k, 7);
        assert_eq!(effective.reports.map_reduce_min_frames, 5);

        // A pre-settings-v2 snapshot resolves its own legacy fields instead.
        let legacy = RunSnapshot {
            advanced: None,
            ..snapshot.clone()
        };
        let legacy_json =
            r#"{"report_settings":{"reports_weekly_top_k":11,"reports_map_reduce_min_frames":9}}"#;
        let effective = run_advanced(&startup, &legacy, legacy_json);
        assert_eq!(effective.reports.weekly_top_k, 11);
        assert_eq!(effective.reports.map_reduce_min_frames, 9);

        // A snapshot with neither uses the startup configuration.
        let effective = run_advanced(&startup, &legacy, r#"{"report_settings":{}}"#);
        assert_eq!(effective.reports.weekly_top_k, 200);
        assert_eq!(effective.reports.map_reduce_min_frames, 20);
    }

    /// A saved daily run for one local date, so a weekly note's consumed days can be
    /// resolved back to the daily notes that exist on disk.
    fn saved_daily_run(run_id: &str, local_date: &str) -> ReportRun {
        let mut run = run_fixture();
        run.run_id = run_id.into();
        run.local_date = local_date.into();
        run.window_start = stamp(&format!("{local_date}T00:00:00Z"));
        run.window_end = run.window_start + 86_400_000;
        run
    }

    /// A stored weekly run with complete measured coverage, so it is exportable.
    fn saved_weekly_run() -> ReportRun {
        let mut run = weekly_run_fixture();
        save_weekly_execution(
            &mut run,
            weekly_execution(ReportMode::MapReduce, false, vec![]),
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::Ok));
        run
    }

    /// A weekly synthesis run fixture (`03 §8e`): ISO week 2026-W42 in Europe/Paris,
    /// scheduled, with a saved result so delivery paths can be exercised.
    fn weekly_run_fixture() -> ReportRun {
        let mut run = run_fixture();
        run.run_id = "weekly-report-fixture".into();
        run.kind = ReportRunKind::WeeklySynthesis;
        run.schedule_id = Some("weekly-schedule-fixture".into());
        run.window_start = stamp("2026-10-11T22:00:00Z");
        run.window_end = stamp("2026-10-18T22:00:00Z");
        run.timezone = "Europe/Paris".into();
        run.local_date = "2026-W42".into();
        run
    }

    #[tokio::test]
    async fn weekly_digest_render_failure_settles_without_pending_network_intents() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut run = saved_weekly_run();
        store.create_report_run(run.clone()).await.unwrap();
        run.timezone = "invalid/timezone".into();
        assert!(saved_digest_chunks(&store, &run, "selected-chat")
            .await
            .unwrap()
            .is_none());
        let receipts = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].state, ReportDeliveryState::Failed);
        assert!(receipts[0].next_attempt_at.is_none());
        assert!(receipts[0].chunk_index.is_none());
        assert!(receipts[0]
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("render"));
        let mut reopened = receipts[0].clone();
        reopened.state = ReportDeliveryState::Pending;
        update_delivery(&store, &mut reopened, ReportDeliveryState::Failed)
            .await
            .unwrap();
        assert!(saved_digest_chunks(&store, &run, "selected-chat")
            .await
            .unwrap()
            .is_none());
        let retried = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(
            retried.len(),
            1,
            "render retries do not create endless attempts"
        );
        assert_eq!(retried[0].state, ReportDeliveryState::Failed);
        assert!(retried[0].next_attempt_at.is_none());
    }

    #[test]
    fn weekly_digest_discloses_the_producer_missing_daily_dates() {
        let mut run = weekly_run_fixture();
        let mut execution = weekly_execution(
            ReportMode::MapReduce,
            false,
            vec!["2026-10-13".into(), "2026-10-15".into()],
        );
        execution.output.periods_covered = 5;
        save_weekly_execution(
            &mut run,
            execution,
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        let chunks = crate::memory_telegram::digest_chunks(&run).unwrap();
        let digest = chunks
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();
        assert!(digest.contains("PARTIAL — incomplete coverage"));
        assert!(digest.contains(
            "Coverage: 5/7 days covered; missing or partial saved dailies: 2026-10-13, 2026-10-15"
        ));
        assert!(digest.contains("Weekly synthesis body"));
    }

    fn weekly_execution(
        mode: ReportMode,
        truncated: bool,
        missing_local_dates: Vec<String>,
    ) -> kernel::report_service::WeeklyExecution {
        kernel::report_service::WeeklyExecution {
            output: ReportOutput {
                markdown: "Weekly synthesis body".into(),
                frame_ids: vec![11, 12],
                cited_frame_ids: vec![11],
                mode,
                periods_total: 7,
                periods_covered: 7,
                frames_sampled: 2,
                frames_summarized: 2,
                passes: 2,
                truncated,
                pass_ceiling_reached: false,
                blank_passes: 0,
                pass_retries: 0,
                frames_unsummarized: 0,
                evidence_unreadable: false,
                no_cited_line: false,
                items_removed: 0,
            },
            model: Some("local-model".into()),
            daily_run_ids: vec!["daily-run-a".into(), "daily-run-b".into()],
            missing_local_dates,
        }
    }

    #[tokio::test]
    async fn weekly_requires_saved_dailies() {
        // `03 §8e`: a week with no saved dailies and no evidence is NO_DATA, decided
        // before any model is acquired — the §8c inspect-before-model rule applies.
        let store = SqliteStore::open_in_memory().unwrap();
        let cancel = AtomicBool::new(false);
        let execution = kernel::report_service::execute_weekly(
            &store,
            kernel::report_service::WeeklyExecutionRequest {
                start: stamp("2026-10-11T22:00:00Z"),
                end: stamp("2026-10-18T22:00:00Z"),
                timezone: "Europe/Paris",
                config: ReportConfig {
                    daily_top_k: 24,
                    weekly_top_k: 200,
                    map_reduce_min_frames: 24,
                    reply_budget: traits::ReportsAdvanced::default().reply_budget,
                    first_token_timeout_secs: 120,
                    dwell_cap_secs: 120,
                    group_min_secs: 120,
                    windows_per_app: 3,
                },
            },
            || async {
                Err(fail(
                    "MODEL_UNAVAILABLE",
                    "a no-dailies week must not acquire a model",
                ))
            },
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(execution.output.mode, ReportMode::Empty);
        assert!(execution.daily_run_ids.is_empty());
        let mut run = weekly_run_fixture();
        let evidence = store
            .report_evidence(execution.output.frame_ids.clone())
            .await
            .unwrap();
        save_weekly_execution(&mut run, execution, evidence).unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::NoData));
        let saved = run.result.as_ref().unwrap();
        assert!(saved.model.is_none());
        assert!(!saved.markdown.contains("Partial coverage"));
    }

    #[test]
    fn partial_week_reports_missing_days() {
        // `03 §8e`: any day in the window without a saved daily report makes the
        // whole week PARTIAL, and the banner names the missing local dates.
        let mut run = weekly_run_fixture();
        save_weekly_execution(
            &mut run,
            weekly_execution(
                ReportMode::MapReduce,
                false,
                vec!["2026-10-14".into(), "2026-10-15".into()],
            ),
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        let saved = run.result.as_ref().unwrap();
        assert!(saved
            .markdown
            .contains("missing complete saved daily coverage"));
        assert!(saved.markdown.contains("2026-10-14"));
        assert!(saved.markdown.contains("2026-10-15"));
        assert!(
            !saved.markdown.contains("uses sampled evidence"),
            "the weekly banner must not reuse the daily sampled-evidence wording"
        );
    }

    #[test]
    fn weekly_no_model_is_blocked() {
        // A missing model surfaces as MODEL_UNAVAILABLE and settles as a visible
        // BLOCKED — never FAILED and never a silently saved empty report (`03 §8e`).
        let Err(error) = resolve_answer(None, &Settings::default(), &AdvancedConfig::default())
        else {
            panic!("a missing model must not resolve a provider");
        };
        assert_eq!(error.code, "MODEL_UNAVAILABLE");
        let mut run = weekly_run_fixture();
        run.phase = ReportRunPhase::Running;
        run.outcome = None;
        run.result = None;
        settle_generation_failure(&mut run, error);
        assert_eq!(run.phase, ReportRunPhase::Blocked);
        assert_eq!(run.outcome, Some(ReportOutcome::Blocked));
        assert!(
            run.result.is_none(),
            "a blocked weekly run must not carry an empty report"
        );
        assert_eq!(
            run.error.as_ref().map(|error| error.code.as_str()),
            Some("MODEL_UNAVAILABLE")
        );
        // Other execution errors stay FAILED.
        let mut failed = weekly_run_fixture();
        failed.phase = ReportRunPhase::Running;
        failed.result = None;
        settle_generation_failure(&mut failed, fail("GENERATION_FAILED", "no usable text"));
        assert_eq!(failed.phase, ReportRunPhase::Finished);
        assert_eq!(failed.outcome, Some(ReportOutcome::Failed));
    }

    #[test]
    fn shutdown_interrupted_generation_is_requeued_not_failed() {
        // `03 §8c`: shutdown preserves recoverable state and an interrupted run returns to
        // queued, preserving identity/config/window. The kernel maps a cancellation to
        // GENERATION_FAILED, so the shutdown flag, not the code, decides.
        let running = || {
            let mut run = run_fixture();
            run.phase = ReportRunPhase::Running;
            run.outcome = None;
            run.result = None;
            run
        };
        let cancelled = || {
            fail(
                "GENERATION_FAILED",
                "Report generation failed or was cancelled; retry after checking the local model.",
            )
        };

        let mut interrupted = running();
        let before = interrupted.clone();
        // Even a result set before a late failure is dropped: a queued run has none.
        interrupted.result = run_fixture().result;
        assert_eq!(
            settle_failed_generation(&mut interrupted, cancelled(), true),
            FailedGeneration::Requeued
        );
        assert_eq!(interrupted.phase, ReportRunPhase::Queued);
        assert_eq!(interrupted.outcome, None);
        assert_eq!(interrupted.error, None);
        assert!(interrupted.result.is_none());
        assert_eq!(interrupted.run_id, before.run_id);
        assert_eq!(interrupted.window_start, before.window_start);
        assert_eq!(interrupted.window_end, before.window_end);
        assert_eq!(interrupted.config_snapshot, before.config_snapshot);

        // Without a shutdown the same error is an execution failure, as before.
        let mut failed = running();
        assert_eq!(
            settle_failed_generation(&mut failed, cancelled(), false),
            FailedGeneration::Settled
        );
        assert_eq!(failed.phase, ReportRunPhase::Finished);
        assert_eq!(failed.outcome, Some(ReportOutcome::Failed));

        // A missing prerequisite still settles BLOCKED when no shutdown is in progress.
        let mut blocked = running();
        settle_failed_generation(
            &mut blocked,
            fail("MODEL_UNAVAILABLE", "No answer model."),
            false,
        );
        assert_eq!(blocked.outcome, Some(ReportOutcome::Blocked));
    }

    #[tokio::test]
    async fn requeued_run_is_claimable_again_and_has_no_receipts() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut run = run_fixture();
        run.phase = ReportRunPhase::Queued;
        run.outcome = None;
        run.result = None;
        store.create_report_run(run.clone()).await.unwrap();
        assert!(store.claim_report_run(&run.run_id, 10).await.unwrap());

        let mut claimed = store
            .get_report_run(&run.run_id)
            .await
            .unwrap()
            .expect("claimed run");
        assert_eq!(claimed.phase, ReportRunPhase::Running);
        settle_failed_generation(&mut claimed, fail("GENERATION_FAILED", "cancelled"), true);
        claimed.updated_at = 20;
        store.update_report_run(claimed).await.unwrap();

        let pending = store.list_pending_report_runs().await.unwrap();
        let requeued = pending
            .iter()
            .find(|r| r.run_id == run.run_id)
            .expect("requeued run is pending work");
        assert_eq!(requeued.phase, ReportRunPhase::Queued);
        assert!(store
            .list_report_deliveries(&run.run_id)
            .await
            .unwrap()
            .is_empty());
        // The next start claims and generates it again.
        assert!(store.claim_report_run(&run.run_id, 30).await.unwrap());
    }

    #[test]
    fn weekly_statuses_are_truthful() {
        let complete_evidence = || ReportEvidence {
            session_ids: vec![7],
            missing_frame_ids: vec![],
        };
        // Truncated output is PARTIAL with a loss banner naming no dates and never sampling
        // (`03 §8c` Coverage outcome).
        let mut truncated = weekly_run_fixture();
        save_weekly_execution(
            &mut truncated,
            weekly_execution(ReportMode::MapReduce, true, vec![]),
            complete_evidence(),
        )
        .unwrap();
        assert_eq!(truncated.outcome, Some(ReportOutcome::Partial));
        let saved = truncated.result.as_ref().unwrap();
        assert!(saved.markdown.contains("could not be summarized"));
        assert!(!saved.markdown.contains("sampl"));
        assert!(!saved
            .markdown
            .contains("missing complete saved daily coverage"));
        // Deleted recorded evidence is PARTIAL, framed as deleted evidence.
        let mut deleted = weekly_run_fixture();
        save_weekly_execution(
            &mut deleted,
            weekly_execution(ReportMode::MapReduce, false, vec![]),
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![11],
            },
        )
        .unwrap();
        assert_eq!(deleted.outcome, Some(ReportOutcome::Partial));
        assert!(deleted
            .result
            .as_ref()
            .unwrap()
            .markdown
            .contains("some recorded evidence is no longer retained"));
        // Complete measured coverage is OK, with no banner at all.
        let mut complete = weekly_run_fixture();
        save_weekly_execution(
            &mut complete,
            weekly_execution(ReportMode::MapReduce, false, vec![]),
            complete_evidence(),
        )
        .unwrap();
        assert_eq!(complete.outcome, Some(ReportOutcome::Ok));
        let saved = complete.result.as_ref().unwrap();
        assert_eq!(saved.markdown, "Weekly synthesis body");
        assert_eq!(saved.model.as_deref(), Some("local-model"));
        assert_eq!(saved.periods_total, 7);
        assert_eq!(saved.periods_covered, 7);
        assert_eq!(saved.frames_summarized, 2);
    }

    fn daily_output(frames_sampled: u32, frames_summarized: u32) -> ReportOutput {
        ReportOutput {
            markdown: "Observed activity".into(),
            frame_ids: (1..=i64::from(frames_summarized)).collect(),
            cited_frame_ids: (1..=i64::from(frames_summarized)).collect(),
            mode: ReportMode::MapReduce,
            periods_total: 1,
            periods_covered: 1,
            frames_sampled,
            frames_summarized,
            passes: 3,
            truncated: frames_summarized < frames_sampled,
            pass_ceiling_reached: false,
            blank_passes: 0,
            pass_retries: 0,
            frames_unsummarized: frames_sampled - frames_summarized,
            evidence_unreadable: false,
            no_cited_line: false,
            items_removed: 0,
        }
    }

    fn save_daily(output: ReportOutput, missing_frame_ids: Vec<i64>) -> ReportRun {
        let mut run = run_fixture();
        save_execution(
            &mut run,
            kernel::report_service::ReportExecution {
                output,
                model: Some("local-model".into()),
            },
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids,
            },
        )
        .unwrap();
        run
    }

    #[test]
    fn daily_partial_banner_names_the_loss() {
        // `03 §8c` Coverage outcome: the banner names the loss that occurred, never
        // "sampled evidence".
        let run = save_daily(daily_output(40, 31), vec![]);
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            "**Partial coverage:** 9 of 40 sampled frames could not be summarized.\n\nObserved activity"
        );
        let mut output = daily_output(40, 40);
        output.truncated = true;
        output.pass_ceiling_reached = true;
        output.blank_passes = 1;
        let run = save_daily(output, vec![7]);
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            "**Partial coverage:** the pass limit was reached; a summary pass returned no text; some recorded evidence is no longer retained.\n\nObserved activity"
        );
    }

    #[test]
    fn daily_sampling_alone_is_ok_without_a_banner() {
        // 40 sampled frames of a much denser day, all summarized: OK, no banner.
        let run = save_daily(daily_output(40, 40), vec![]);
        assert_eq!(run.outcome, Some(ReportOutcome::Ok));
        assert_eq!(run.result.as_ref().unwrap().markdown, "Observed activity");
        assert!(!run.result.as_ref().unwrap().truncated);
    }

    /// The body shape of a cited report (`03 §8b` Computed section, `§8c`), invented text.
    const CITED_BODY: &str = "## Estimated time on screen\n\nTime is estimated from the gaps between captures.\n\n| App | Window | Estimated time | First seen | Last seen |\n|---|---|---|---|---|\n| Code | main.rs | 1 h 05 min | 09:12 | 11:40 |\n\n## Activity\n\n- 09:12: Fixed the parser in main.rs [frame 1]\n\n## Possible decisions and follow-ups\n\n- 10:05: Keep the old format (\"we keep the old format for now\") [frame 1]\n\n2 lines were removed because their source could not be checked.";
    const UNTRACED: &str =
        "the written part does not name any activity that can be traced to a capture";

    #[test]
    fn untraced_activity_is_partial_without_claiming_a_loss() {
        // `03 §8c` Coverage outcome: every frame was summarized, yet no Activity bullet
        // cites one. PARTIAL, named, and `truncated` stays the engine's own flag.
        let mut output = daily_output(40, 40);
        output.no_cited_line = true;
        output.markdown = CITED_BODY.into();
        let run = save_daily(output, vec![]);
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        let saved = run.result.as_ref().unwrap();
        assert!(!saved.truncated);
        assert_eq!(
            saved.markdown,
            format!("**Partial coverage:** {UNTRACED}.\n\n{CITED_BODY}")
        );
        let note = crate::memory_files::daily_note(&run, None).unwrap();
        assert!(
            !note.contains("coverage is incomplete"),
            "nothing was lost, so the note must not say coverage is incomplete: {note}"
        );
        assert!(note.contains("> PARTIAL"));
        // Removed items alone are not a PARTIAL cause; the engine's sentence states them.
        let mut output = daily_output(40, 40);
        output.items_removed = 2;
        assert_eq!(save_daily(output, vec![]).outcome, Some(ReportOutcome::Ok));
    }

    #[test]
    fn untraced_activity_combines_with_losses_and_the_in_progress_lead() {
        let mut output = daily_output(40, 31);
        output.no_cited_line = true;
        let run = save_daily(output, vec![7]);
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            format!("**Partial coverage:** 9 of 40 sampled frames could not be summarized; some recorded evidence is no longer retained; {UNTRACED}.\n\nObserved activity")
        );
        let note = crate::memory_files::daily_note(&run, None).unwrap();
        assert!(note.contains("coverage is incomplete"));
        // A truncated run with no specific cause still names its own loss as well.
        let mut output = daily_output(40, 40);
        output.truncated = true;
        output.no_cited_line = true;
        let run = save_daily(output, vec![]);
        assert!(run.result.as_ref().unwrap().markdown.starts_with(&format!(
            "**Partial coverage:** some planned evidence could not be summarized; {UNTRACED}."
        )));

        let mut run = run_fixture();
        run.requested_range = Some(MemoryReportRange {
            start_date: "1970-01-01".into(),
            end_date: "1970-01-01".into(),
        });
        run.window_end = 43_200_000;
        let mut output = daily_output(1, 1);
        output.no_cited_line = true;
        save_execution(
            &mut run,
            kernel::report_service::ReportExecution {
                output,
                model: Some("local-model".into()),
            },
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        let markdown = &run.result.as_ref().unwrap().markdown;
        assert!(markdown.starts_with("**In-progress coverage:** "));
        assert!(markdown.ends_with(&format!(
            "enqueue time.\n\n**Partial coverage:** {UNTRACED}.\n\nObserved activity"
        )));
        let digest = crate::memory_telegram::digest_chunks(&run)
            .unwrap()
            .join("");
        assert!(digest.contains("only as of 1970-01-01T12:00:00+00:00"));
        assert!(digest.contains(UNTRACED));
    }

    #[test]
    fn untraced_flag_on_an_empty_output_stays_no_data() {
        let mut output = daily_output(0, 0);
        output.mode = ReportMode::Empty;
        output.no_cited_line = true;
        let run = save_daily(output, vec![]);
        assert_eq!(run.outcome, Some(ReportOutcome::NoData));
        assert_eq!(run.result.as_ref().unwrap().markdown, "Observed activity");
        let mut week = weekly_run_fixture();
        let mut execution = weekly_execution(ReportMode::Empty, false, vec![]);
        execution.output.no_cited_line = true;
        save_weekly_execution(
            &mut week,
            execution,
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(week.outcome, Some(ReportOutcome::NoData));
        assert_eq!(
            week.result.as_ref().unwrap().markdown,
            "Weekly synthesis body"
        );
    }

    #[test]
    fn untraced_week_is_partial_and_keeps_the_missing_days_readable() {
        let save = |missing: Vec<String>| {
            let mut run = weekly_run_fixture();
            let mut execution = weekly_execution(ReportMode::MapReduce, false, missing);
            execution.output.no_cited_line = true;
            save_weekly_execution(
                &mut run,
                execution,
                ReportEvidence {
                    session_ids: vec![],
                    missing_frame_ids: vec![],
                },
            )
            .unwrap();
            run
        };
        let run = save(vec![]);
        assert_eq!(run.outcome, Some(ReportOutcome::Partial));
        assert!(!run.result.as_ref().unwrap().truncated);
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            format!("**Partial coverage:** {UNTRACED}.\n\nWeekly synthesis body")
        );
        let digest = crate::memory_telegram::digest_chunks(&run)
            .unwrap()
            .join("");
        assert!(digest.contains("Coverage: 7/7 days covered\n"));
        assert!(digest.contains(UNTRACED));

        let run = save(vec!["2026-10-13".into(), "2026-10-15".into()]);
        let digest = crate::memory_telegram::digest_chunks(&run)
            .unwrap()
            .join("");
        assert!(digest.contains(
            "Coverage: 5/7 days covered; missing or partial saved dailies: 2026-10-13, 2026-10-15\n"
        ));
        assert!(digest.contains(UNTRACED));
    }

    /// Returns one fixed weekly body from every pass; no model is involved.
    struct FixedAnswer(String);

    #[async_trait::async_trait]
    impl AnswerProvider for FixedAnswer {
        async fn answer(
            &self,
            _query: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
            tx: tokio::sync::mpsc::Sender<AnswerDelta>,
        ) -> anyhow::Result<()> {
            let _ = tx
                .send(AnswerDelta::Token {
                    text: self.0.clone(),
                })
                .await;
            Ok(())
        }
        async fn summarize(
            &self,
            _system: &str,
            _instruction: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> anyhow::Result<(String, Vec<i64>)> {
            let read = context.iter().map(|chunk| chunk.frame_id).collect();
            Ok((self.0.clone(), read))
        }
    }

    /// A UTC week of seven saved dailies over real stored frames, then the weekly run.
    /// `untraced` names the day whose daily has no traceable activity.
    async fn week_over_dailies(untraced: Option<usize>) -> (Vec<String>, ReportRun) {
        const DAY: i64 = 86_400_000;
        let store = SqliteStore::open_in_memory().unwrap();
        let start = stamp("2026-10-12T00:00:00Z");
        let mut body = String::from("## Activity\n\n");
        for day in 0..7usize {
            let date = format!("2026-10-{}", 12 + day);
            let at = start + day as i64 * DAY + 3_600_000;
            let frame = store
                .insert_frame(NewFrame {
                    captured_at: at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{at}.jpg"),
                    content_hash: format!("h{at}"),
                    app_hint: Some("Code".into()),
                    window_title: None,
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
            store
                .insert_ocr(
                    frame,
                    OcrResult {
                        text: format!("invented notes for {date}"),
                        mean_confidence: -1.0,
                        engine: "test".into(),
                        spans: Vec::new(),
                    },
                )
                .await
                .unwrap();
            let mut output = daily_output(1, 1);
            output.frame_ids = vec![frame];
            output.cited_frame_ids = vec![frame];
            output.no_cited_line = untraced == Some(day);
            let mut run = saved_daily_run(&format!("daily-{date}"), &date);
            save_execution(
                &mut run,
                kernel::report_service::ReportExecution {
                    output,
                    model: Some("local-model".into()),
                },
                ReportEvidence {
                    session_ids: vec![],
                    missing_frame_ids: vec![],
                },
            )
            .unwrap();
            store.create_report_run(run).await.unwrap();
            body.push_str(&format!(
                "- {date}: Reviewed notes [frame {frame}] (daily run daily-{date})\n"
            ));
        }
        let mut week = weekly_run_fixture();
        week.window_start = start;
        week.window_end = start + 7 * DAY;
        week.timezone = "UTC".into();
        let answer: Arc<dyn AnswerProvider> = Arc::new(FixedAnswer(body));
        let execution = kernel::report_service::execute_weekly(
            &store,
            kernel::report_service::WeeklyExecutionRequest {
                start: week.window_start,
                end: week.window_end,
                timezone: "UTC",
                config: ReportConfig::from_settings(24, &traits::ReportsAdvanced::default()),
            },
            || async move { Ok(answer) },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        let missing = execution.missing_local_dates.clone();
        let evidence = store
            .report_evidence(execution.output.frame_ids.clone())
            .await
            .unwrap();
        save_weekly_execution(&mut week, execution, evidence).unwrap();
        (missing, week)
    }

    #[tokio::test]
    async fn untraced_daily_makes_its_week_partial() {
        // `03 §8e`: a day whose daily is PARTIAL because its activity cannot be traced is an
        // incomplete day like any other PARTIAL daily, though its `truncated` is false.
        let (missing, week) = week_over_dailies(Some(3)).await;
        assert_eq!(missing, vec!["2026-10-15".to_string()]);
        assert_eq!(week.outcome, Some(ReportOutcome::Partial));
        assert!(week.result.as_ref().unwrap().markdown.starts_with(
            "**Partial coverage:** the week is missing complete saved daily coverage for 2026-10-15"
        ));
        let (missing, week) = week_over_dailies(None).await;
        assert!(missing.is_empty(), "the control week misses no day");
        assert_eq!(week.outcome, Some(ReportOutcome::Ok));
    }

    #[test]
    fn index_topic_skips_the_computed_section() {
        let topic = |markdown: &str, outcome: ReportOutcome| {
            let mut run = run_fixture();
            run.outcome = Some(outcome);
            let result = run.result.as_mut().unwrap();
            result.markdown = markdown.into();
            index_topic(
                crate::memory_files::daily_note(&run, None)
                    .unwrap()
                    .as_bytes(),
            )
        };
        assert_eq!(
            topic(CITED_BODY, ReportOutcome::Ok),
            " — 09:12: Fixed the parser in main.rs frame 1"
        );
        let empty = format!(
            "## Activity\n\n{REPORT_NO_ACTIVITY}\n\n## Possible decisions and follow-ups\n\n{REPORT_NO_ITEMS}"
        );
        assert_eq!(topic(&empty, ReportOutcome::Partial), "");
        assert_eq!(
            topic(
                &format!("**In-progress coverage:** as of noon.\n\n**Partial coverage:** {UNTRACED}.\n\n{CITED_BODY}"),
                ReportOutcome::Partial
            ),
            " — 09:12: Fixed the parser in main.rs frame 1"
        );
        // Nothing real after the section: no topic, never the table or the counts line.
        let computed_only = CITED_BODY.split("\n\n## Activity").next().unwrap();
        for tail in [
            "",
            "\n\n## Activity\n\n",
            "\n\n## Activity\n\n1 line was removed because its source could not be checked.",
        ] {
            assert_eq!(
                topic(&format!("{computed_only}{tail}"), ReportOutcome::Partial),
                "",
                "{tail:?}"
            );
        }
        // Reports saved before the computed section keep their first line.
        assert_eq!(
            topic(
                "**Partial coverage:** the pass limit was reached.\n\n## Activity\n\nReviewed the *draft* plan.",
                ReportOutcome::Partial
            ),
            " — Reviewed the draft plan."
        );
    }

    #[tokio::test]
    async fn weekly_runs_write_note_and_index_or_skip_no_data() {
        // `03 §8e`: a NO_DATA week writes nothing and keeps honest skip receipts;
        // a saved weekly synthesis writes its own `Weekly/` note and an index entry,
        // PARTIAL included. It must never write a daily-shaped note.
        let no_data_dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&no_data_dir);
        let run = weekly_run_fixture();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();
        let receipts = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(receipts.len(), 2);
        assert!(receipts
            .iter()
            .all(|item| item.state == ReportDeliveryState::Skipped));
        assert!(receipts.iter().all(|item| item
            .error
            .as_ref()
            .map(|error| error.message.as_str())
            == Some("A week without saved daily evidence writes no weekly note (NO_DATA).")));
        // A file receipt snapshots its path as a JSON string.
        let snapshot_path = |destination: ReportDestination| -> String {
            let item = receipts
                .iter()
                .find(|item| item.destination == destination)
                .expect("a file skip receipt exists");
            serde_json::from_str(&item.destination_snapshot).expect("a JSON path snapshot")
        };
        let vault_snapshot = snapshot_path(ReportDestination::Vault);
        let index_snapshot = snapshot_path(ReportDestination::Index);
        assert!(
            vault_snapshot.ends_with("ScreenSearch"),
            "the vault skip names the report root: {vault_snapshot}"
        );
        assert_eq!(
            index_snapshot,
            format!("{vault_snapshot}/Index.md"),
            "the index skip names Index.md under the same root, matching the daily paths"
        );
        assert!(
            !no_data_dir.path().join("ScreenSearch").exists(),
            "a NO_DATA week must not write note files"
        );
        assert!(store.list_report_files().await.unwrap().is_empty());
        // A second recovery pass stays idempotent.
        write_files(&store, &run, &config).await.unwrap();
        assert_eq!(
            store
                .list_report_deliveries(&run.run_id)
                .await
                .unwrap()
                .len(),
            2
        );

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&dir);
        let run = saved_weekly_run();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();
        let receipts = store.list_report_deliveries(&run.run_id).await.unwrap();
        for destination in [ReportDestination::Vault, ReportDestination::Index] {
            let receipt = receipts
                .iter()
                .find(|item| item.destination == destination)
                .expect("a weekly file receipt exists");
            assert_eq!(receipt.state, ReportDeliveryState::Succeeded);
            assert!(receipt.error.is_none());
        }
        assert!(dir.path().join("ScreenSearch/Weekly/2026-W42.md").exists());
        let index = std::fs::read_to_string(dir.path().join("ScreenSearch/Index.md")).unwrap();
        assert!(
            index.contains("- [2026-W42](Weekly/2026-W42.md) — OK"),
            "index: {index}"
        );

        let partial_dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&partial_dir);
        let mut partial = weekly_run_fixture();
        save_weekly_execution(
            &mut partial,
            weekly_execution(ReportMode::MapReduce, true, vec![]),
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(partial.outcome, Some(ReportOutcome::Partial));
        store.create_report_run(partial.clone()).await.unwrap();
        write_files(&store, &partial, &config).await.unwrap();
        let index =
            std::fs::read_to_string(partial_dir.path().join("ScreenSearch/Index.md")).unwrap();
        assert!(
            index.contains("- [2026-W42](Weekly/2026-W42.md) — PARTIAL — "),
            "index: {index}"
        );
    }

    #[tokio::test]
    async fn weekly_index_links_daily_and_weekly() {
        // `03 §8e`: the weekly entry links the week to its note and to the owned
        // daily notes it consumed, oldest-first; a consumed day without a note stays
        // plain text, and a pruned run leaves the day list but stays in frontmatter.
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&dir);
        let linked = [
            saved_daily_run("daily-run-a", "2026-10-12"),
            saved_daily_run("daily-run-b", "2026-10-13"),
        ];
        let absent_note = saved_daily_run("daily-run-c", "2026-10-14");
        for run in linked.iter().chain(std::iter::once(&absent_note)) {
            store.create_report_run(run.clone()).await.unwrap();
        }
        for run in &linked {
            write_files(&store, run, &config).await.unwrap();
        }
        let mut run = weekly_run_fixture();
        let mut execution = weekly_execution(ReportMode::MapReduce, false, vec![]);
        execution.daily_run_ids = vec![
            "daily-run-c".into(),
            "daily-run-a".into(),
            "pruned-daily-run".into(),
            "daily-run-b".into(),
        ];
        save_weekly_execution(
            &mut run,
            execution,
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();

        let note =
            std::fs::read_to_string(dir.path().join("ScreenSearch/Weekly/2026-W42.md")).unwrap();
        assert!(note.contains("# 2026-W42"));
        let metadata = crate::memory_files::parse_frontmatter(&note).unwrap();
        assert_eq!(metadata.kind, ReportRunKind::WeeklySynthesis);
        assert_eq!(
            metadata
                .daily_run_ids
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "daily-run-c",
                "daily-run-a",
                "pruned-daily-run",
                "daily-run-b"
            ],
            "pruned provenance is never rewritten out of the note"
        );
        assert_eq!(
            metadata.window_local_dates.first().map(String::as_str),
            Some("2026-10-12")
        );
        assert_eq!(
            metadata.window_local_dates.last().map(String::as_str),
            Some("2026-10-18")
        );

        let index = std::fs::read_to_string(dir.path().join("ScreenSearch/Index.md")).unwrap();
        assert!(
            index.contains(
                "- [2026-W42](Weekly/2026-W42.md) — OK — Weekly synthesis body — days: \
                 [2026-10-12](Daily/2026-10-12.md), [2026-10-13](Daily/2026-10-13.md), 2026-10-14\n"
            ),
            "index: {index}"
        );
        assert!(!index.contains("pruned-daily-run"));
    }

    #[tokio::test]
    async fn weekly_index_keeps_consumed_link_after_daily_run_pruned() {
        // `03 §8e`: retention deletes the daily run record but never its owned note.
        // A rebuilt index must keep linking the verified surviving note — and keep a
        // plain date for a consumed day whose note was never written — instead of
        // dropping every day whose run is gone.
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&dir);
        let exported = [
            saved_daily_run("daily-run-a", "2026-10-13"),
            saved_daily_run("daily-run-b", "2026-10-12"),
        ];
        for run in &exported {
            store.create_report_run(run.clone()).await.unwrap();
            write_files(&store, run, &config).await.unwrap();
            // A confirmed Telegram receipt makes the finished run retention-eligible.
            let mut receipt = delivery(run, ReportDestination::Telegram, "{}".into());
            receipt.state = ReportDeliveryState::Succeeded;
            store.create_report_delivery(receipt).await.unwrap();
        }
        let absent_note = saved_daily_run("daily-run-c", "2026-10-14");
        store.create_report_run(absent_note.clone()).await.unwrap();
        // A surviving record for an already-linked date must not displace the link.
        let duplicate = saved_daily_run("daily-run-d", "2026-10-13");
        store.create_report_run(duplicate.clone()).await.unwrap();
        let mut run = weekly_run_fixture();
        let mut execution = weekly_execution(ReportMode::MapReduce, false, vec![]);
        execution.daily_run_ids = vec![
            "daily-run-d".into(),
            "daily-run-a".into(),
            "daily-run-c".into(),
            "daily-run-b".into(),
        ];
        save_weekly_execution(
            &mut run,
            execution,
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();

        let root = dir.path().join("ScreenSearch");
        let daily_a = path_string(&root.join("Daily/2026-10-12.md"));
        assert!(Path::new(&daily_a).is_file());
        assert!(store.get_report_file(&daily_a).await.unwrap().is_some());

        assert_eq!(store.prune_report_runs(i64::MAX).await.unwrap(), 2);
        for pruned in ["daily-run-a", "daily-run-b"] {
            assert!(store.get_report_run(pruned).await.unwrap().is_none());
        }
        assert!(Path::new(&daily_a).is_file(), "retention keeps the note");
        assert!(
            store.get_report_file(&daily_a).await.unwrap().is_some(),
            "retention keeps the note ownership"
        );

        // Rebuild as a linked revision through the production writer. The scheduled
        // window identity reuses a base run, so a fresh id alone is not a new run.
        let mut rebuild = weekly_run_fixture();
        rebuild.run_id = "weekly-rebuild".into();
        rebuild.revision_of = Some(run.run_id.clone());
        let mut rebuild_execution = weekly_execution(ReportMode::MapReduce, false, vec![]);
        rebuild_execution.daily_run_ids = vec![
            "daily-run-d".into(),
            "daily-run-a".into(),
            "daily-run-c".into(),
            "daily-run-b".into(),
        ];
        save_weekly_execution(
            &mut rebuild,
            rebuild_execution,
            ReportEvidence {
                session_ids: vec![7],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        let persisted = store.create_report_run(rebuild.clone()).await.unwrap();
        assert_eq!(persisted.run_id, rebuild.run_id);
        write_files(&store, &rebuild, &config).await.unwrap();

        let index = std::fs::read_to_string(root.join("Index.md")).unwrap();
        assert!(
            index.contains(
                "days: [2026-10-12](Daily/2026-10-12.md), [2026-10-13](Daily/2026-10-13.md), \
                 2026-10-14\n"
            ),
            "index: {index}"
        );
    }

    #[tokio::test]
    async fn weekly_note_path_passes_provenance_check() {
        // `03 §8e`: a `Weekly/YYYY-Www.md` note passes the same provenance
        // re-derivation as daily notes; a renamed or misplaced weekly note conflicts.
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&dir);
        let run = saved_weekly_run();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();
        let written = dir.path().join("ScreenSearch/Weekly/2026-W42.md");
        let bytes = std::fs::read(&written).unwrap();
        let index = std::fs::read_to_string(dir.path().join("ScreenSearch/Index.md")).unwrap();
        assert!(index.contains("(Weekly/2026-W42.md)"));

        let own = |path: &Path| ReportFileOwnership {
            path: path_string(path),
            source_id: run.source_id.clone(),
            run_id: run.run_id.clone(),
            hash: format!("{:x}", Sha256::digest(&bytes)),
            updated_at: 1,
        };
        // A renamed weekly note no longer matches the week its frontmatter records.
        let renamed = dir.path().join("ScreenSearch/Weekly/2026-W41.md");
        std::fs::write(&renamed, &bytes).unwrap();
        std::fs::remove_file(&written).unwrap();
        store.save_report_file(own(&renamed)).await.unwrap();
        let error = write_files(&store, &run, &config).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT");
        assert!(std::fs::read(&renamed).is_ok());

        // A weekly note misplaced into Daily/ is a conflict even with a valid label.
        let misplaced = dir.path().join("ScreenSearch/Daily/2026-W42.md");
        std::fs::create_dir_all(misplaced.parent().unwrap()).unwrap();
        std::fs::write(&misplaced, &bytes).unwrap();
        std::fs::remove_file(&renamed).unwrap();
        store.save_report_file(own(&misplaced)).await.unwrap();
        let error = write_files(&store, &run, &config).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT");
        assert!(std::fs::read(&misplaced).is_ok());
    }

    #[tokio::test]
    async fn edited_weekly_note_is_preserved() {
        // `03 §8e`: the weekly note is user-owned after first write. A retry must
        // report the conflict and leave the user's bytes untouched.
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let config = file_config(&dir);
        let run = saved_weekly_run();
        store.create_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();
        let path = dir.path().join("ScreenSearch/Weekly/2026-W42.md");
        let original = std::fs::read_to_string(&path).unwrap();
        let edited = format!("{original}\nA user-owned addition.\n");
        std::fs::write(&path, &edited).unwrap();

        // Model a rework attempt: terminal receipts stay immutable, so a new
        // pending attempt supersedes the settled Vault receipt and re-runs the write.
        let receipts = store.list_report_deliveries(&run.run_id).await.unwrap();
        let prior = receipts
            .iter()
            .find(|item| item.destination == ReportDestination::Vault)
            .expect("vault receipt")
            .clone();
        let mut retry = delivery(
            &run,
            ReportDestination::Vault,
            prior.destination_snapshot.clone(),
        );
        retry.revision_of = Some(prior.id.clone());
        retry.path = prior.path.clone();
        retry.created_at = prior.created_at + 1;
        retry.updated_at = retry.created_at;
        store.create_report_delivery(retry).await.unwrap();

        write_files(&store, &run, &config).await.unwrap();
        let receipts = store.list_report_deliveries(&run.run_id).await.unwrap();
        let vault = receipts
            .iter()
            .filter(|item| item.destination == ReportDestination::Vault)
            .max_by_key(|item| item.created_at)
            .expect("vault receipt");
        assert_eq!(vault.state, ReportDeliveryState::Conflict);
        assert_eq!(
            vault.error.as_ref().map(|error| error.code.as_str()),
            Some("FILE_CONFLICT")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    }

    #[tokio::test]
    async fn weekly_regenerate_linked_revision_keeps_kind() {
        // Regenerate mirrors daily (`03 §8e`): the linked revision keeps kind, schedule
        // identity and the explicit UTC window, and `(schedule_id, window)` still
        // reuses the stored run for retries — `kind` is not a dedup dimension.
        let store = SqliteStore::open_in_memory().unwrap();
        let base = weekly_run_fixture();
        store.create_report_run(base.clone()).await.unwrap();
        let mut revision = base.clone();
        revision.run_id = uuid();
        revision.revision_of = Some(base.run_id.clone());
        revision.phase = ReportRunPhase::Queued;
        revision.outcome = None;
        revision.result = None;
        let stored = store.create_report_run(revision.clone()).await.unwrap();
        assert_eq!(stored.run_id, revision.run_id);
        assert_eq!(stored.kind, ReportRunKind::WeeklySynthesis);
        assert_eq!(stored.schedule_id, base.schedule_id);
        assert_eq!(stored.window_start, base.window_start);
        assert_eq!(stored.window_end, base.window_end);
        assert_eq!(stored.timezone, "Europe/Paris");
        let mut duplicate = base.clone();
        duplicate.run_id = uuid();
        let reused = store.create_report_run(duplicate).await.unwrap();
        assert_eq!(reused.run_id, base.run_id);
    }

    // ---- A157 (`03 §8c` Automatic retry): bounded requeue of failed scheduled runs ----

    const DAILY_SCHEDULE: &str = "daily-schedule";
    /// A fixed settle instant for the time seam (UTC ms); every retry decision takes `now`.
    const SETTLED_AT: i64 = 1_800_000_000_000;

    fn scheduled_running(kind: ReportRunKind) -> ReportRun {
        let mut run = run_fixture();
        run.run_id = format!("scheduled-{kind:?}");
        run.kind = kind;
        run.schedule_id = Some(DAILY_SCHEDULE.into());
        run.phase = ReportRunPhase::Running;
        run.outcome = None;
        run.result = None;
        run
    }

    /// The real settle path of `process_run`: classification, then the retry step.
    fn settle(
        run: &mut ReportRun,
        code: &str,
        interrupted: bool,
        now: i64,
    ) -> (FailedGeneration, auto_retry::SettledRetry) {
        let settled = settle_failed_generation(run, fail(code, "fixture failure"), interrupted);
        let retry = auto_retry_on_settle(run, &settled, now);
        run.updated_at = now;
        (settled, retry)
    }

    async fn enable_daily_schedule(store: &SqliteStore, schedule_id: &str, cursor_end: i64) {
        store
            .set_setting("memory.schedule.enabled", "true")
            .await
            .unwrap();
        let state = ReportScheduleState {
            schedule_id: schedule_id.into(),
            activated_at: 0,
            last_window_end: Some(cursor_end),
            gap_start: None,
            gap_end: None,
        };
        store
            .set_setting(SCHEDULE_STATE, &serde_json::to_string(&state).unwrap())
            .await
            .unwrap();
    }

    fn pending_at(run: &ReportRun) -> Option<i64> {
        run.auto_retry.and_then(|retry| retry.next_attempt_at)
    }

    #[tokio::test]
    async fn scheduled_failed_daily_requeued_after_backoff() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut run = scheduled_running(ReportRunKind::Daily);
        enable_daily_schedule(&store, DAILY_SCHEDULE, run.window_end).await;
        store.create_report_run(run.clone()).await.unwrap();
        let (settled, retry) = settle(&mut run, "GENERATION_FAILED", false, SETTLED_AT);
        assert_eq!(settled, FailedGeneration::Settled);
        let due = SETTLED_AT + auto_retry::AUTO_RETRY_DELAYS_MS[0];
        assert_eq!(
            retry,
            auto_retry::SettledRetry::Scheduled {
                attempt: 1,
                at: due
            }
        );
        // FAILED and the pending retry land in one write.
        store.update_report_run(run.clone()).await.unwrap();
        let stored = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(stored.outcome, Some(ReportOutcome::Failed));
        assert_eq!(pending_at(&stored), Some(due));
        assert!(stored.auto_retry_pending());

        // Not before the 15 min backoff.
        assert_eq!(auto_retry::fire_due(&store, due - 1).await.unwrap(), 0);
        let waiting = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(waiting.phase, ReportRunPhase::Finished);
        assert_eq!(waiting.outcome, Some(ReportOutcome::Failed));

        // At the backoff the same run is requeued: same identity, window and snapshot.
        assert_eq!(auto_retry::fire_due(&store, due).await.unwrap(), 1);
        let requeued = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(requeued.phase, ReportRunPhase::Queued);
        assert_eq!(requeued.outcome, None);
        assert_eq!(requeued.error, None);
        assert_eq!(
            requeued.auto_retry,
            Some(ReportAutoRetry {
                attempts: 1,
                next_attempt_at: None
            })
        );
        assert_eq!(
            (
                requeued.window_start,
                requeued.window_end,
                &requeued.config_snapshot
            ),
            (run.window_start, run.window_end, &run.config_snapshot)
        );
        assert!(store
            .list_pending_report_runs()
            .await
            .unwrap()
            .iter()
            .any(|pending| pending.run_id == run.run_id));
        assert!(store.claim_report_run(&run.run_id, due).await.unwrap());
        // A requeued run is no longer due.
        assert_eq!(auto_retry::fire_due(&store, due * 2).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn auto_retry_bounded_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("retry.db");
        let mut run = scheduled_running(ReportRunKind::Daily);
        let mut now = SETTLED_AT;
        {
            let store = SqliteStore::open_path(&db_path).unwrap();
            enable_daily_schedule(&store, DAILY_SCHEDULE, run.window_end).await;
            store.create_report_run(run.clone()).await.unwrap();
            settle(&mut run, "GENERATION_FAILED", false, now);
            store.update_report_run(run.clone()).await.unwrap();
        }
        let mut attempts_seen = Vec::new();
        for (index, delay) in auto_retry::AUTO_RETRY_DELAYS_MS.iter().enumerate() {
            // The pending UTC time is read back from disk by a fresh store (a restart).
            let store = SqliteStore::open_path(&db_path).unwrap();
            store.recover_report_work(now).await.unwrap();
            let stored = store.get_report_run(&run.run_id).await.unwrap().unwrap();
            assert_eq!(pending_at(&stored), Some(now + delay));
            assert_eq!(
                auto_retry::fire_due(&store, now + delay - 1).await.unwrap(),
                0
            );
            now += delay;
            assert_eq!(auto_retry::fire_due(&store, now).await.unwrap(), 1);
            assert!(store.claim_report_run(&run.run_id, now).await.unwrap());
            run = store.get_report_run(&run.run_id).await.unwrap().unwrap();
            attempts_seen.push(run.auto_retry.unwrap().attempts);
            assert_eq!(run.auto_retry.unwrap().attempts as usize, index + 1);
            // A restart while the retried attempt runs keeps the attempt count.
            store.recover_report_work(now).await.unwrap();
            let recovered = store.get_report_run(&run.run_id).await.unwrap().unwrap();
            assert_eq!(recovered.phase, ReportRunPhase::Queued);
            assert_eq!(recovered.auto_retry, run.auto_retry);
            assert!(store.claim_report_run(&run.run_id, now).await.unwrap());
            run = store.get_report_run(&run.run_id).await.unwrap().unwrap();
            let (_, retry) = settle(&mut run, "STORE_ERROR", false, now);
            store.update_report_run(run.clone()).await.unwrap();
            if index + 1 < auto_retry::AUTO_RETRY_MAX as usize {
                assert!(matches!(
                    retry,
                    auto_retry::SettledRetry::Scheduled { attempt, .. } if attempt as usize == index + 2
                ));
            } else {
                assert_eq!(
                    retry,
                    auto_retry::SettledRetry::Exhausted {
                        attempts: auto_retry::AUTO_RETRY_MAX
                    }
                );
            }
        }
        assert_eq!(attempts_seen, vec![1, 2]);
        // Exhausted: terminal FAILED, never due again.
        let store = SqliteStore::open_path(&db_path).unwrap();
        let terminal = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(terminal.outcome, Some(ReportOutcome::Failed));
        assert!(!terminal.auto_retry_pending());
        assert_eq!(auto_retry::fire_due(&store, i64::MAX).await.unwrap(), 0);
    }

    #[test]
    fn manual_range_and_revision_runs_not_auto_retried() {
        let mut manual = scheduled_running(ReportRunKind::Daily);
        manual.schedule_id = None;
        let mut range = scheduled_running(ReportRunKind::Daily);
        range.schedule_id = None;
        range.requested_range = Some(MemoryReportRange {
            start_date: "1970-01-01".into(),
            end_date: "1970-01-01".into(),
        });
        let mut revision = scheduled_running(ReportRunKind::WeeklySynthesis);
        revision.revision_of = Some("base".into());
        for mut run in [manual, range, revision] {
            let (_, retry) = settle(&mut run, "GENERATION_FAILED", false, SETTLED_AT);
            assert_eq!(
                retry,
                auto_retry::SettledRetry::NotEligible,
                "{}",
                run.run_id
            );
            assert_eq!(run.outcome, Some(ReportOutcome::Failed));
            assert_eq!(run.auto_retry, None);
        }
    }

    #[test]
    fn blocked_and_invalid_config_not_auto_retried() {
        for code in ["MODEL_UNAVAILABLE", "SOURCE_UNAVAILABLE", "INVALID_CONFIG"] {
            let mut run = scheduled_running(ReportRunKind::Daily);
            let (_, retry) = settle(&mut run, code, false, SETTLED_AT);
            assert_eq!(retry, auto_retry::SettledRetry::NotEligible, "{code}");
            assert_eq!(run.auto_retry, None, "{code}");
        }
        // Both approved codes are retried, for either kind.
        for (code, kind) in [
            ("GENERATION_FAILED", ReportRunKind::Daily),
            ("STORE_ERROR", ReportRunKind::WeeklySynthesis),
        ] {
            let mut run = scheduled_running(kind);
            let (_, retry) = settle(&mut run, code, false, SETTLED_AT);
            assert!(
                matches!(
                    retry,
                    auto_retry::SettledRetry::Scheduled { attempt: 1, .. }
                ),
                "{code}"
            );
        }
    }

    #[test]
    fn shutdown_cancel_requeues_without_consuming_attempt() {
        let mut run = scheduled_running(ReportRunKind::Daily);
        run.auto_retry = Some(ReportAutoRetry {
            attempts: 1,
            next_attempt_at: None,
        });
        let (settled, retry) = settle(&mut run, "GENERATION_FAILED", true, SETTLED_AT);
        assert_eq!(settled, FailedGeneration::Requeued);
        assert_eq!(retry, auto_retry::SettledRetry::NotEligible);
        assert_eq!(run.phase, ReportRunPhase::Queued);
        assert_eq!(run.outcome, None);
        assert_eq!(
            run.auto_retry,
            Some(ReportAutoRetry {
                attempts: 1,
                next_attempt_at: None
            }),
            "a shutdown is not an attempt"
        );
    }

    #[test]
    fn deadline_failure_consumes_an_attempt() {
        // A run deadline (`03 §8b`) settles FAILED/GENERATION_FAILED, not a shutdown
        // requeue, so it uses one automatic retry.
        let mut run = scheduled_running(ReportRunKind::Daily);
        let settled = settle_failed_generation(&mut run, run_deadline_error(3_600), false);
        let retry = auto_retry_on_settle(&mut run, &settled, SETTLED_AT);
        assert_eq!(settled, FailedGeneration::Settled);
        assert_eq!(
            retry,
            auto_retry::SettledRetry::Scheduled {
                attempt: 1,
                at: SETTLED_AT + auto_retry::AUTO_RETRY_DELAYS_MS[0]
            }
        );
    }

    #[tokio::test]
    async fn disabled_schedule_cancels_pending_retry() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut run = scheduled_running(ReportRunKind::Daily);
        store.create_report_run(run.clone()).await.unwrap();
        settle(&mut run, "GENERATION_FAILED", false, SETTLED_AT);
        store.update_report_run(run.clone()).await.unwrap();
        // The daily schedule is off when the retry falls due (R4: the retry stops).
        let due = SETTLED_AT + auto_retry::AUTO_RETRY_DELAYS_MS[0];
        assert_eq!(auto_retry::fire_due(&store, due).await.unwrap(), 0);
        let cancelled = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(cancelled.phase, ReportRunPhase::Finished);
        assert_eq!(cancelled.outcome, Some(ReportOutcome::Failed));
        assert_eq!(
            cancelled.auto_retry,
            Some(ReportAutoRetry {
                attempts: 0,
                next_attempt_at: None
            })
        );
        // Re-enabling later does not revive a cancelled retry.
        enable_daily_schedule(&store, DAILY_SCHEDULE, run.window_end).await;
        assert_eq!(auto_retry::fire_due(&store, due * 2).await.unwrap(), 0);

        // A schedule re-enabled under a new id does not own the old run either.
        let mut other = scheduled_running(ReportRunKind::Daily);
        other.run_id = "replaced-schedule-run".into();
        other.schedule_id = Some("previous-schedule".into());
        store.create_report_run(other.clone()).await.unwrap();
        settle(&mut other, "GENERATION_FAILED", false, SETTLED_AT);
        store.update_report_run(other.clone()).await.unwrap();
        assert_eq!(
            auto_retry::due_action(
                &other,
                Some(&auto_retry::ScheduleOwner {
                    schedule_id: DAILY_SCHEDULE.into(),
                    cursor_end: Some(other.window_end)
                })
            ),
            auto_retry::DueAction::Cancel("the owning schedule was replaced")
        );
        assert_eq!(auto_retry::fire_due(&store, due).await.unwrap(), 0);
        assert!(!store
            .get_report_run(&other.run_id)
            .await
            .unwrap()
            .unwrap()
            .auto_retry_pending());
    }

    #[test]
    fn window_older_than_cap_not_retried() {
        let day = 24 * 60 * 60 * 1000;
        let owner = |cursor_end| auto_retry::ScheduleOwner {
            schedule_id: DAILY_SCHEDULE.into(),
            cursor_end: Some(cursor_end),
        };
        let mut daily = scheduled_running(ReportRunKind::Daily);
        settle(&mut daily, "GENERATION_FAILED", false, SETTLED_AT);
        // Six newer windows behind the cursor: still one of the 7 most recent.
        assert_eq!(
            auto_retry::due_action(&daily, Some(&owner(daily.window_end + 6 * day))),
            auto_retry::DueAction::Requeue { attempt: 1 }
        );
        // A DST-shortened day still counts as a whole window.
        assert_eq!(
            auto_retry::due_action(&daily, Some(&owner(daily.window_end + 6 * day + 3_600_000))),
            auto_retry::DueAction::Requeue { attempt: 1 }
        );
        assert_eq!(
            auto_retry::due_action(&daily, Some(&owner(daily.window_end + 7 * day))),
            auto_retry::DueAction::Cancel("the window is older than the catch-up cap")
        );
        let mut weekly = scheduled_running(ReportRunKind::WeeklySynthesis);
        settle(&mut weekly, "GENERATION_FAILED", false, SETTLED_AT);
        assert_eq!(
            auto_retry::due_action(&weekly, Some(&owner(weekly.window_end + 3 * 7 * day))),
            auto_retry::DueAction::Requeue { attempt: 1 }
        );
        assert_eq!(
            auto_retry::due_action(&weekly, Some(&owner(weekly.window_end + 4 * 7 * day))),
            auto_retry::DueAction::Cancel("the window is older than the catch-up cap")
        );
        assert_eq!(
            auto_retry::due_action(&weekly, None),
            auto_retry::DueAction::Cancel("the owning schedule is disabled")
        );
    }

    #[tokio::test]
    async fn manual_retry_clears_pending_auto_retry() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut run = scheduled_running(ReportRunKind::Daily);
        enable_daily_schedule(&store, DAILY_SCHEDULE, run.window_end).await;
        store.create_report_run(run.clone()).await.unwrap();
        run.auto_retry = Some(ReportAutoRetry {
            attempts: 1,
            next_attempt_at: None,
        });
        settle(&mut run, "GENERATION_FAILED", false, SETTLED_AT);
        assert!(run.auto_retry_pending());
        store.update_report_run(run.clone()).await.unwrap();
        reopen_for_manual_retry(&mut run, SETTLED_AT + 1);
        store.update_report_run(run.clone()).await.unwrap();
        let reopened = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        assert_eq!(reopened.phase, ReportRunPhase::Queued);
        assert_eq!(reopened.outcome, None);
        assert_eq!(reopened.error, None);
        assert_eq!(
            reopened.auto_retry,
            Some(ReportAutoRetry {
                attempts: 1,
                next_attempt_at: None
            }),
            "manual Retry keeps the attempt count"
        );
        assert_eq!(auto_retry::fire_due(&store, i64::MAX).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn regenerate_cancels_base_auto_retry() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut base = scheduled_running(ReportRunKind::Daily);
        store.create_report_run(base.clone()).await.unwrap();
        settle(&mut base, "GENERATION_FAILED", false, SETTLED_AT);
        store.update_report_run(base.clone()).await.unwrap();
        let mut revision = base.clone();
        revision.run_id = "revision".into();
        revision.revision_of = Some(base.run_id.clone());
        revision.auto_retry = None;
        store.create_report_run(revision.clone()).await.unwrap();
        // Regenerating from the base or from a later revision cancels the base's retry.
        for prior in [&revision, &base] {
            let mut pending = store.get_report_run(&base.run_id).await.unwrap().unwrap();
            pending.auto_retry = Some(ReportAutoRetry {
                attempts: 0,
                next_attempt_at: Some(SETTLED_AT + 1),
            });
            store.update_report_run(pending).await.unwrap();
            auto_retry::cancel_for_regenerate(&store, prior, SETTLED_AT + 2)
                .await
                .unwrap();
            let cancelled = store.get_report_run(&base.run_id).await.unwrap().unwrap();
            assert!(!cancelled.auto_retry_pending(), "{}", prior.run_id);
            assert_eq!(cancelled.outcome, Some(ReportOutcome::Failed));
        }
        assert_eq!(auto_retry::fire_due(&store, i64::MAX).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn retried_success_writes_note_and_sends_eligible_telegram() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let mut config = file_config(&dir);
        config.memory.telegram_enabled = true;
        config.memory.telegram_chat_id = Some("fixture-chat".into());
        let mut run = scheduled_running(ReportRunKind::Daily);
        enable_daily_schedule(&store, DAILY_SCHEDULE, run.window_end).await;
        store.create_report_run(run.clone()).await.unwrap();
        // The failed attempt records its honest skips (no result, no digest).
        settle(&mut run, "GENERATION_FAILED", false, SETTLED_AT);
        store.update_report_run(run.clone()).await.unwrap();
        write_files(&store, &run, &config).await.unwrap();
        assert_eq!(
            record_telegram_intents(&store, &run, &config)
                .await
                .unwrap(),
            None
        );
        let skipped = store.list_report_deliveries(&run.run_id).await.unwrap();
        assert_eq!(skipped.len(), 3);
        assert!(skipped
            .iter()
            .all(|item| item.state == ReportDeliveryState::Skipped));

        // The automatic retry requeues the same run, which then succeeds.
        let due = SETTLED_AT + auto_retry::AUTO_RETRY_DELAYS_MS[0];
        assert_eq!(auto_retry::fire_due(&store, due).await.unwrap(), 1);
        assert!(store.claim_report_run(&run.run_id, due).await.unwrap());
        let mut retried = store.get_report_run(&run.run_id).await.unwrap().unwrap();
        save_execution(
            &mut retried,
            kernel::report_service::ReportExecution {
                output: daily_output(4, 4),
                model: Some("local-model".into()),
            },
            ReportEvidence {
                session_ids: vec![],
                missing_frame_ids: vec![],
            },
        )
        .unwrap();
        retried.phase = ReportRunPhase::Finished;
        retried.error = None;
        let retry = auto_retry_on_settle(&mut retried, &FailedGeneration::Settled, due + 1);
        assert_eq!(retry, auto_retry::SettledRetry::NotEligible);
        store.update_report_run(retried.clone()).await.unwrap();
        assert_eq!(retried.outcome, Some(ReportOutcome::Ok));

        // Delivery follows the run's original config snapshot: a fresh linked vault and
        // index attempt replaces each skip, and the digest is queued for sending.
        write_files(&store, &retried, &config).await.unwrap();
        let receipts = record_telegram_intents(&store, &retried, &config)
            .await
            .unwrap()
            .expect("an OK retried run has a digest to send");
        let note = dir
            .path()
            .join("ScreenSearch")
            .join("Daily")
            .join(format!("{}.md", retried.local_date));
        let written = std::fs::read_to_string(&note).expect("the daily note was written");
        assert!(written.contains("Observed activity"));
        for destination in [ReportDestination::Vault, ReportDestination::Index] {
            let attempt = receipts
                .iter()
                .find(|item| {
                    item.destination == destination && item.state == ReportDeliveryState::Succeeded
                })
                .unwrap_or_else(|| panic!("{destination:?} succeeded"));
            let skip = skipped
                .iter()
                .find(|item| item.destination == destination)
                .unwrap();
            assert_eq!(attempt.revision_of.as_deref(), Some(skip.id.as_str()));
        }
        let chunks: Vec<_> = receipts
            .iter()
            .filter(|item| {
                item.destination == ReportDestination::Telegram && item.chunk_index.is_some()
            })
            .collect();
        assert!(!chunks.is_empty());
        assert!(chunks
            .iter()
            .all(|item| item.state == ReportDeliveryState::Pending));
        let snapshot: TelegramSnapshot =
            serde_json::from_str(&chunks[0].destination_snapshot).unwrap();
        assert_eq!(snapshot.chat_id, "fixture-chat");
    }

    #[test]
    fn legacy_run_payload_without_auto_retry_parses() {
        let mut legacy = serde_json::to_value(run_fixture()).unwrap();
        legacy.as_object_mut().unwrap().remove("auto_retry");
        let parsed: ReportRun = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.auto_retry, None);
        assert!(!parsed.auto_retry_pending());
        // A run never retried serializes without the field, byte-identical to before.
        let json = serde_json::to_string(&run_fixture()).unwrap();
        assert!(!json.contains("auto_retry"), "{json}");
        let mut pending = run_fixture();
        pending.auto_retry = Some(ReportAutoRetry {
            attempts: 1,
            next_attempt_at: Some(SETTLED_AT),
        });
        let round_trip: ReportRun =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(round_trip.auto_retry, pending.auto_retry);
    }

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<StdMutex<Vec<u8>>>);
    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn captured(run: &ReportRun, retry: auto_retry::SettledRetry) -> String {
        let log = CapturedLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || auto_retry::log_settled(run, retry));
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn exhausted_run_logs_warn_with_run_id_attempt_and_code() {
        let mut run = scheduled_running(ReportRunKind::Daily);
        run.auto_retry = Some(ReportAutoRetry {
            attempts: auto_retry::AUTO_RETRY_MAX,
            next_attempt_at: None,
        });
        let (_, retry) = settle(&mut run, "STORE_ERROR", false, SETTLED_AT);
        assert_eq!(
            retry,
            auto_retry::SettledRetry::Exhausted {
                attempts: auto_retry::AUTO_RETRY_MAX
            }
        );
        let line = captured(&run, retry);
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains(&format!("run_id={}", run.run_id)), "{line}");
        assert!(line.contains("attempt=2"), "{line}");
        assert!(
            line.contains("error_code=\"STORE_ERROR\"") || line.contains("error_code=STORE_ERROR"),
            "{line}"
        );
        assert!(
            !line.contains("fixture failure"),
            "the error message is not logged: {line}"
        );
        // A scheduled retry logs at info with the same fields.
        let mut first = scheduled_running(ReportRunKind::Daily);
        let (_, scheduled) = settle(&mut first, "GENERATION_FAILED", false, SETTLED_AT);
        let line = captured(&first, scheduled);
        assert!(line.contains("INFO"), "{line}");
        assert!(line.contains("attempt=1"), "{line}");
        assert!(line.contains("GENERATION_FAILED"), "{line}");
    }
}
