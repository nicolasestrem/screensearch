//! # `report` - the production report engine, N times, over a copy of a database
//!
//! ```text
//! ssv2c-evalfixture report --db <copy>/screensearch.db --scratch <dir> --models <dir> \
//!     --binary <llama-server.exe> --from 2026-12-28 --to 2026-12-28 --tz Europe/Paris \
//!     --tier quality --runs 5 --out <dir>
//! ```
//!
//! Measures report quality: the same window, the same model, the shipped engine, repeated,
//! with every result kept. Nothing here re-implements the engine:
//!
//! - `--kind memory` (default) makes the call the app's durable daily run makes
//!   (`src-tauri/src/memory.rs`, `generate`): `ReportRange::MemoryDaily`, no prompt, the saved
//!   zone, bounded by `reports.run_deadline_secs`.
//! - `--kind daily|weekly|custom` makes the call the Recall page makes (`src-tauri/src/lib.rs`,
//!   `generate_report`): no zone, `--focus` as the optional prompt.
//! - `--session <id>` runs the session recap (`kernel::reports::generate_session_recap`).
//!
//! `run-NNN.md` is the engine's markdown byte for byte: the coverage banners the app adds when
//! it saves a memory report are not part of the engine output and are not added here.
//!
//! ## Safety
//!
//! The installed app may be running while this command is used, so:
//!
//! - `--db`, `--scratch` and `--out` are refused when they resolve inside the app's data
//!   folder. The store opens its database read-write, so only a copy may be passed.
//! - The supervisor kills the process named in its pidfile when the image path matches, and
//!   `--binary` may be the app's own engine. The pidfile therefore lives under `--scratch`,
//!   carries this process's id in its name, and is removed before the supervisor starts: the
//!   startup reap never finds a pid to kill.
//! - Nothing is downloaded: the engine and the model files must exist.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use inference::models::{self, ModelLane};
use inference::{AnswerSidecar, ModelDownloader};
use kernel::report_service::{self, ReportExecutionRequest};
use store::SqliteStore;
use traits::{
    AnswerProvider, ModelTier, ReportConfig, ReportMode, ReportOutput, ReportRange, SidecarParams,
    Store,
};

/// The installed app's data folder name under `%APPDATA%` (its Tauri identifier).
const APP_DATA_FOLDER: &str = "app.screensearchv2c.desktop";
const RUNS_FILE: &str = "runs.jsonl";

const USAGE: &str = "\
USAGE:
  ssv2c-evalfixture report --db <file> --scratch <dir> --models <dir> --binary <exe>
                           --from <YYYY-MM-DD> --to <YYYY-MM-DD> --tz <IANA zone>
                           --tier default|quality --out <dir> [--runs <n>]
                           [--kind memory|daily|weekly|custom] [--focus <text>]
  ssv2c-evalfixture report --db <file> --scratch <dir> --models <dir> --binary <exe>
                           --session <id> --tier default|quality --out <dir> [--runs <n>]

OPTIONS:
  --db <file>      a COPY of a ScreenSearch database (opened read-write). An advanced.toml
                   next to it is honored like the app's; without one the defaults apply
  --scratch <dir>  created if missing; holds the sidecar's pidfile and log
  --models <dir>   the models root holding answer/<tier>/*.gguf (read only)
  --binary <exe>   the llama-server.exe to run (read only)
  --from, --to     inclusive local dates; a range ending today stops at the current time
  --tz <zone>      IANA time zone of those dates, e.g. Europe/Paris
  --tier <tier>    answer model tier: default or quality
  --out <dir>      created if missing; receives run-NNN.md and one runs.jsonl line per run.
                   An existing folder is continued after its highest run number
  --runs <n>       number of runs, at least 1 (default 1); the model stays loaded
  --kind <kind>    memory (default), daily, weekly or custom
  --focus <text>   the optional prompt of daily, weekly and custom reports. Its retrieval is
                   text-only here: no embedder is attached, unlike the app
  --session <id>   recap one session instead of a date window

--db, --scratch and --out are refused inside the installed app's data folder. Nothing is
downloaded. Exit code 1 when any run failed.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Memory,
    Daily,
    Weekly,
    Custom,
}

impl ReportKind {
    fn parse(raw: &str) -> Result<Self> {
        Ok(match raw {
            "memory" => Self::Memory,
            "daily" => Self::Daily,
            "weekly" => Self::Weekly,
            "custom" => Self::Custom,
            other => bail!(
                "invalid --kind `{other}` (expected memory, daily, weekly or custom)\n\n{USAGE}"
            ),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Custom => "custom",
        }
    }

    fn range(self) -> ReportRange {
        match self {
            Self::Memory => ReportRange::MemoryDaily,
            Self::Daily => ReportRange::Daily,
            Self::Weekly => ReportRange::Weekly,
            Self::Custom => ReportRange::Custom,
        }
    }
}

/// What is reported on: a window of local dates, or one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportTarget {
    Window {
        kind: ReportKind,
        from: String,
        to: String,
        timezone: String,
        focus: Option<String>,
    },
    Session(i64),
}

/// Parsed `report` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportOptions {
    pub db: PathBuf,
    pub scratch: PathBuf,
    pub models: PathBuf,
    pub binary: PathBuf,
    pub out: PathBuf,
    pub tier: ModelTier,
    pub runs: u32,
    pub target: ReportTarget,
}

impl ReportOptions {
    /// Parses the arguments after `report` (`--flag value` or `--flag=value`). Flags that
    /// would have no effect together are errors, so a measurement never silently ignores one.
    pub fn parse(args: &[String]) -> Result<Self> {
        const FLAGS: [&str; 13] = [
            "--db",
            "--scratch",
            "--models",
            "--binary",
            "--from",
            "--to",
            "--tz",
            "--tier",
            "--runs",
            "--out",
            "--kind",
            "--focus",
            "--session",
        ];
        let mut values: [Option<String>; FLAGS.len()] = Default::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value.to_string())),
                None => (arg.as_str(), None),
            };
            let Some(slot) = FLAGS.iter().position(|known| *known == flag) else {
                bail!("unknown flag `{flag}` for report\n\n{USAGE}");
            };
            let value = match inline {
                Some(value) => value,
                None => iter
                    .next()
                    .cloned()
                    .ok_or_else(|| anyhow!("missing value for {flag}\n\n{USAGE}"))?,
            };
            if values[slot].replace(value).is_some() {
                bail!("{flag} was given twice\n\n{USAGE}");
            }
        }
        let mut take = |flag: &str| {
            FLAGS
                .iter()
                .position(|known| *known == flag)
                .and_then(|slot| values[slot].take())
        };
        let required = |flag: &str, value: Option<String>| {
            value
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| anyhow!("{flag} is required\n\n{USAGE}"))
        };

        let db = PathBuf::from(required("--db", take("--db"))?);
        let scratch = PathBuf::from(required("--scratch", take("--scratch"))?);
        let models = PathBuf::from(required("--models", take("--models"))?);
        let binary = PathBuf::from(required("--binary", take("--binary"))?);
        let out = PathBuf::from(required("--out", take("--out"))?);
        let tier = match required("--tier", take("--tier"))?.as_str() {
            "default" => ModelTier::Default,
            "quality" => ModelTier::Quality,
            other => bail!("invalid --tier `{other}` (expected default or quality)\n\n{USAGE}"),
        };
        let runs = match take("--runs") {
            None => 1,
            Some(raw) => raw
                .parse::<u32>()
                .ok()
                .filter(|runs| *runs >= 1)
                .ok_or_else(|| {
                    anyhow!("invalid --runs `{raw}` (expected a number of at least 1)\n\n{USAGE}")
                })?,
        };

        let (from, to, timezone) = (take("--from"), take("--to"), take("--tz"));
        let (kind, focus) = (take("--kind"), take("--focus"));
        let target = if let Some(raw) = take("--session") {
            for (flag, value) in [
                ("--from", &from),
                ("--to", &to),
                ("--tz", &timezone),
                ("--kind", &kind),
                ("--focus", &focus),
            ] {
                if value.is_some() {
                    bail!("{flag} has no effect with --session\n\n{USAGE}");
                }
            }
            ReportTarget::Session(
                raw.parse()
                    .map_err(|_| anyhow!("invalid --session `{raw}`\n\n{USAGE}"))?,
            )
        } else {
            let kind = kind
                .as_deref()
                .map_or(Ok(ReportKind::Memory), ReportKind::parse)?;
            if kind == ReportKind::Memory && focus.is_some() {
                bail!("--focus has no effect with --kind memory: memory reports take no prompt\n\n{USAGE}");
            }
            let date = |flag: &str, value: Option<String>| -> Result<String> {
                let value = required(flag, value)?;
                kernel::memory_schedule::parse_date(&value)
                    .with_context(|| format!("invalid {flag} `{value}`"))?;
                Ok(value)
            };
            ReportTarget::Window {
                kind,
                from: date("--from", from)?,
                to: date("--to", to)?,
                timezone: required("--tz", timezone)?,
                focus,
            }
        };
        Ok(Self {
            db,
            scratch,
            models,
            binary,
            out,
            tier,
            runs,
            target,
        })
    }
}

/// `report` entry point: check every path, resolve the installed model, load it once, run the
/// engine `--runs` times and stop the sidecar on every way out, Ctrl+C included.
pub async fn run(args: &[String]) -> Result<()> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{USAGE}");
        return Ok(());
    }
    let mut opts = ReportOptions::parse(args)?;
    for path in [
        &mut opts.db,
        &mut opts.scratch,
        &mut opts.models,
        &mut opts.binary,
        &mut opts.out,
    ] {
        *path = std::path::absolute(&*path)
            .with_context(|| format!("resolving {}", display_path(path)))?;
    }
    init_tracing();

    // Nothing is created, opened or spawned before the paths are known to be outside the
    // installed app's data folder. The folders are checked again once they exist, because a
    // link whose target was missing resolves only then.
    let app_data = app_data_dir()?;
    refuse_app_data_paths(&opts, &app_data)?;
    require_file("--db", &opts.db)?;
    require_file("--binary", &opts.binary)?;
    for dir in [&opts.scratch, &opts.out] {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", display_path(dir)))?;
    }
    refuse_app_data_paths(&opts, &app_data)?;

    // The database copy's folder plays the app data dir for the file-only configuration.
    let db_dir = opts.db.parent().context("--db has no parent folder")?;
    let advanced = kernel::settings::load_advanced_config(db_dir);
    let params = SidecarParams::from(&advanced);
    let Some(spec) =
        models::resolve_spec(&opts.models, ModelLane::Answer, opts.tier, params.clone())
    else {
        bail!(
            "no answer model (*.gguf) in {} - report never downloads one",
            display_path(&models::local_dir(
                &opts.models,
                ModelLane::Answer,
                opts.tier
            ))
        );
    };

    let store = SqliteStore::open_path(&opts.db)
        .with_context(|| format!("opening the database copy {}", display_path(&opts.db)))?;
    let settings = kernel::settings::load_settings(&store).await;
    let config = ReportConfig::from_settings(settings.reports_daily_top_k, &advanced.reports);
    let job = ReportJob::resolve(
        &opts.target,
        &store,
        config,
        Duration::from_secs(u64::from(advanced.reports.run_deadline_secs)),
        crate::serve::now_ms(),
    )
    .await?;

    let pidfile = opts
        .scratch
        .join(format!("evalfixture-report-{}.pid", std::process::id()));
    match std::fs::remove_file(&pidfile) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("removing {}", display_path(&pidfile)));
        }
        _ => {}
    }
    let supervisor = crate::serve::start_supervisor(
        opts.binary.clone(),
        Vec::new(),
        pidfile,
        opts.scratch.join("evalfixture-report-llama-server.log"),
        &advanced,
    )
    .await?;

    // From here on the sidecar may be running: every outcome goes through the shutdown below.
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let outcome = async {
        let loading = Instant::now();
        tokio::select! {
            loaded = supervisor.preload(spec) => loaded.context("loading the answer model")?,
            _ = &mut interrupt => bail!("interrupted while the model was loading"),
        }
        println!(
            "ssv2c-evalfixture: model loaded in {:.1}s",
            loading.elapsed().as_secs_f64()
        );
        // The app's installed-only provider: it is pinned to the files resolved above and can
        // never reach the downloader the constructor asks for.
        let provider = AnswerSidecar::new(
            supervisor.clone(),
            ModelDownloader::new(opts.models.clone()),
            opts.models.clone(),
            opts.tier,
            params.clone(),
        )
        .installed_provider_for(opts.tier, params)?;
        run_all(&job, &store, provider, opts.runs, &opts.out, interrupt).await
    }
    .await;
    supervisor.shutdown().await;

    let failed = outcome?;
    if failed > 0 {
        bail!(
            "{failed} of {} report runs failed; see {}",
            opts.runs,
            display_path(&opts.out.join(RUNS_FILE))
        );
    }
    Ok(())
}

/// One resolved measurement. The window is computed once, so a range ending today covers the
/// same milliseconds in every run.
struct ReportJob<'a> {
    target: &'a ReportTarget,
    start: i64,
    end: i64,
    config: ReportConfig,
    /// The app's bound on a durable run; the on-demand paths have none.
    deadline: Option<Duration>,
}

impl<'a> ReportJob<'a> {
    async fn resolve(
        target: &'a ReportTarget,
        store: &dyn Store,
        config: ReportConfig,
        run_deadline: Duration,
        now: i64,
    ) -> Result<Self> {
        let (start, end, deadline) = match target {
            ReportTarget::Window {
                kind,
                from,
                to,
                timezone,
                ..
            } => {
                let window = kernel::memory_schedule::selected_range(timezone, from, to, now)
                    .with_context(|| format!("resolving {from}..{to} in {timezone}"))?;
                let deadline = (*kind == ReportKind::Memory).then_some(run_deadline);
                (window.start, window.end, deadline)
            }
            ReportTarget::Session(id) => {
                let session = store
                    .get_session(*id)
                    .await?
                    .with_context(|| format!("session {id} not found in the database"))?;
                // Recorded for the log only; the engine derives its own window from the
                // session's frames, by this same rule.
                let frames = store.session_frames_meta(*id).await?;
                let start = frames.first().map_or(session.started_at, |f| f.captured_at);
                let last = frames
                    .last()
                    .map(|f| f.captured_at)
                    .or(session.ended_at)
                    .unwrap_or(session.started_at);
                (start, last.max(start).saturating_add(1), None)
            }
        };
        Ok(Self {
            target,
            start,
            end,
            config,
            deadline,
        })
    }

    fn kind_name(&self) -> &'static str {
        match self.target {
            ReportTarget::Window { kind, .. } => kind.name(),
            ReportTarget::Session(_) => "session",
        }
    }

    /// One engine run: the output and the model label the app would save with it.
    async fn execute(
        &self,
        store: &dyn Store,
        provider: Arc<dyn AnswerProvider>,
    ) -> Result<(ReportOutput, Option<String>)> {
        let cancel = AtomicBool::new(false);
        let (kind, timezone, focus) = match self.target {
            ReportTarget::Window {
                kind,
                timezone,
                focus,
                ..
            } => (*kind, timezone, focus),
            ReportTarget::Session(id) => {
                let output = kernel::reports::generate_session_recap(
                    store,
                    provider.as_ref(),
                    *id,
                    self.config,
                    None,
                    &cancel,
                )
                .await?;
                let model = if output.mode == ReportMode::Empty {
                    None
                } else {
                    provider.answer_model_label().await
                };
                return Ok((output, model));
            }
        };
        let request = ReportExecutionRequest {
            range: kind.range(),
            start: self.start,
            end: self.end,
            prompt: focus.as_deref(),
            timezone: (kind == ReportKind::Memory).then_some(timezone.as_str()),
            config: self.config,
        };
        let generation =
            report_service::execute(store, request, || async { Ok(provider) }, None, &cancel);
        let result = match self.deadline {
            None => generation.await,
            Some(limit) => tokio::time::timeout(limit, generation).await.map_err(|_| {
                anyhow!(
                    "the run did not finish within reports.run_deadline_secs ({} s)",
                    limit.as_secs()
                )
            })?,
        };
        let execution = result.map_err(|error| anyhow!("{}: {}", error.code, error.message))?;
        Ok((execution.output, execution.model))
    }
}

/// Runs `job` `runs` times, recording each one before the next starts. A failed run is
/// recorded and the loop goes on; an interrupt records the current run and stops. Returns the
/// number of failed runs.
async fn run_all(
    job: &ReportJob<'_>,
    store: &dyn Store,
    provider: Arc<dyn AnswerProvider>,
    runs: u32,
    out: &Path,
    interrupt: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<u32> {
    tokio::pin!(interrupt);
    let first = next_run_number(out)?;
    let mut failed = 0;
    for run in first..first + runs {
        let started = Instant::now();
        let (result, interrupted) = tokio::select! {
            result = job.execute(store, provider.clone()) => (result, false),
            _ = &mut interrupt => (Err(anyhow!("interrupted by Ctrl+C")), true),
        };
        record_run(job, run, started.elapsed(), &result, out)?;
        match &result {
            Ok((output, _)) => println!(
                "run {run:03}: {} in {:.1}s, {} passes, {}/{} frames summarized",
                mode_name(output.mode),
                started.elapsed().as_secs_f64(),
                output.passes,
                output.frames_summarized,
                output.frames_sampled
            ),
            Err(error) => {
                failed += 1;
                println!("run {run:03}: failed: {error:#}");
            }
        }
        if interrupted {
            bail!("interrupted during run {run:03}");
        }
    }
    println!("ssv2c-evalfixture: results in {}", display_path(out));
    Ok(failed)
}

/// Writes `run-NNN.md` (successful runs) and appends the `runs.jsonl` line. Every line has the
/// same keys; a failed run has null counters.
fn record_run(
    job: &ReportJob<'_>,
    run: u32,
    elapsed: Duration,
    result: &Result<(ReportOutput, Option<String>)>,
    out: &Path,
) -> Result<()> {
    let output = result.as_ref().ok().map(|(output, _)| output);
    if let Some(output) = output {
        let path = out.join(format!("run-{run:03}.md"));
        std::fs::write(&path, &output.markdown)
            .with_context(|| format!("writing {}", display_path(&path)))?;
    }
    let line = serde_json::json!({
        "run": run,
        "kind": job.kind_name(),
        "session_id": match job.target {
            ReportTarget::Session(id) => Some(*id),
            ReportTarget::Window { .. } => None,
        },
        "window_start_ms": job.start,
        "window_end_ms": job.end,
        "elapsed_ms": elapsed.as_millis() as u64,
        "model": result.as_ref().ok().and_then(|(_, model)| model.as_deref()),
        "error": result.as_ref().err().map(|error| format!("{error:#}")),
        "mode": output.map(|o| mode_name(o.mode)),
        "periods_total": output.map(|o| o.periods_total),
        "periods_covered": output.map(|o| o.periods_covered),
        "frames_sampled": output.map(|o| o.frames_sampled),
        "frames_summarized": output.map(|o| o.frames_summarized),
        "frames_unsummarized": output.map(|o| o.frames_unsummarized),
        "passes": output.map(|o| o.passes),
        "truncated": output.map(|o| o.truncated),
        "pass_ceiling_reached": output.map(|o| o.pass_ceiling_reached),
        "blank_passes": output.map(|o| o.blank_passes),
        "pass_retries": output.map(|o| o.pass_retries),
        "frame_ids": output.map(|o| &o.frame_ids),
        "cited_frame_ids": output.map(|o| &o.cited_frame_ids),
    });
    let path = out.join(RUNS_FILE);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()))
        .with_context(|| format!("appending to {}", display_path(&path)))
}

/// The number after the highest one already in `out`, so an earlier measurement is continued,
/// never overwritten. Failed runs leave no markdown, so the log is read as well.
fn next_run_number(out: &Path) -> Result<u32> {
    let mut highest = 0;
    for entry in std::fs::read_dir(out).with_context(|| format!("reading {}", display_path(out)))? {
        let name = entry?.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_prefix("run-")?.strip_suffix(".md"))
            .and_then(|number| number.parse::<u32>().ok());
        highest = highest.max(number.unwrap_or(0));
    }
    let log = out.join(RUNS_FILE);
    if log.exists() {
        let text = std::fs::read_to_string(&log)
            .with_context(|| format!("reading {}", display_path(&log)))?;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line)
                .with_context(|| format!("{} has a line that is not JSON", display_path(&log)))?;
            let number = row["run"].as_u64().and_then(|run| u32::try_from(run).ok());
            highest = highest.max(number.unwrap_or(0));
        }
    }
    Ok(highest + 1)
}

fn mode_name(mode: ReportMode) -> &'static str {
    match mode {
        ReportMode::Empty => "empty",
        ReportMode::SinglePass => "single_pass",
        ReportMode::MapReduce => "map_reduce",
    }
}

/// The installed app's data folder. Without `%APPDATA%` the refusal below could not be
/// checked, so that is an error rather than a skipped check.
fn app_data_dir() -> Result<PathBuf> {
    let roaming = std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .context("APPDATA is unset, so the installed app's data folder cannot be ruled out")?;
    Ok(PathBuf::from(roaming).join(APP_DATA_FOLDER))
}

/// Refuses a database, scratch or output path that resolves inside `app_data`. The database is
/// checked both as a resolved file (a link to the live database) and by its folder, where
/// SQLite writes its journal files.
fn refuse_app_data_paths(opts: &ReportOptions, app_data: &Path) -> Result<()> {
    let protected = resolve_path(app_data)?;
    let db_dir = opts.db.parent().unwrap_or(&opts.db);
    for (flag, path) in [
        ("--db", opts.db.as_path()),
        ("--db", db_dir),
        ("--scratch", opts.scratch.as_path()),
        ("--out", opts.out.as_path()),
    ] {
        if is_inside(&resolve_path(path)?, &protected) {
            bail!(
                "{flag} {} is inside the installed app's data folder {}; use a copy elsewhere",
                display_path(path),
                display_path(app_data)
            );
        }
    }
    Ok(())
}

/// Canonicalizes `path`, following links, even when its last components do not exist yet: the
/// nearest existing ancestor is resolved and the rest appended.
fn resolve_path(path: &Path) -> Result<PathBuf> {
    let absolute =
        std::path::absolute(path).with_context(|| format!("resolving {}", display_path(path)))?;
    for ancestor in absolute.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => {
                let rest = absolute.strip_prefix(ancestor)?;
                return Ok(if rest.as_os_str().is_empty() {
                    resolved
                } else {
                    resolved.join(rest)
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("resolving {}", display_path(path)))
            }
        }
    }
    bail!("cannot resolve {}: no such drive", display_path(path))
}

/// Component-wise containment, ignoring case as Windows paths do.
fn is_inside(path: &Path, dir: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    lower(path).starts_with(lower(dir))
}

fn require_file(flag: &str, path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("{flag}: no file at {}", display_path(path));
    }
    Ok(())
}

fn display_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// Engine logs go to stderr: `report_service` returns a generic error message and logs the
/// real cause, which a measurement needs.
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::mpsc::Sender;
    use traits::{AnswerDelta, AnswerOpts, NewFrame, OcrResult, ReportsAdvanced, RetrievedChunk};

    const WINDOW: [&str; 16] = [
        "--db",
        "copy/screensearch.db",
        "--scratch",
        "scratch",
        "--models",
        "models",
        "--binary",
        "llama-server.exe",
        "--tier",
        "quality",
        "--out",
        "out",
        "--from",
        "2026-12-27",
        "--to",
        "2026-12-28",
    ];

    fn args(base: &[&str], extra: &[&str]) -> Vec<String> {
        base.iter().chain(extra).map(|s| s.to_string()).collect()
    }

    fn parse_error(base: &[&str], extra: &[&str]) -> String {
        ReportOptions::parse(&args(base, extra))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn parse_defaults_to_one_memory_run() {
        let opts = ReportOptions::parse(&args(&WINDOW, &["--tz", "Europe/Paris"])).unwrap();
        assert_eq!(opts.db, PathBuf::from("copy/screensearch.db"));
        assert_eq!(opts.scratch, PathBuf::from("scratch"));
        assert_eq!(opts.models, PathBuf::from("models"));
        assert_eq!(opts.binary, PathBuf::from("llama-server.exe"));
        assert_eq!(opts.out, PathBuf::from("out"));
        assert_eq!(opts.tier, ModelTier::Quality);
        assert_eq!(opts.runs, 1);
        assert_eq!(
            opts.target,
            ReportTarget::Window {
                kind: ReportKind::Memory,
                from: "2026-12-27".into(),
                to: "2026-12-28".into(),
                timezone: "Europe/Paris".into(),
                focus: None,
            }
        );
    }

    #[test]
    fn parse_reads_kind_focus_and_inline_values() {
        let opts = ReportOptions::parse(&args(
            &WINDOW,
            &["--tz=UTC", "--runs=5", "--kind", "custom", "--focus=a=b"],
        ))
        .unwrap();
        assert_eq!(opts.runs, 5);
        let ReportTarget::Window { kind, focus, .. } = opts.target else {
            panic!("a window target");
        };
        assert_eq!(kind, ReportKind::Custom);
        assert_eq!(focus.as_deref(), Some("a=b"));
    }

    #[test]
    fn parse_session_replaces_the_window() {
        let base = &WINDOW[..12];
        let opts = ReportOptions::parse(&args(base, &["--session", "42"])).unwrap();
        assert_eq!(opts.target, ReportTarget::Session(42));
        let mixed = parse_error(&WINDOW, &["--session", "42"]);
        assert!(
            mixed.contains("--from has no effect with --session"),
            "{mixed}"
        );
        let invalid = parse_error(base, &["--session", "abc"]);
        assert!(invalid.contains("invalid --session `abc`"), "{invalid}");
    }

    #[test]
    fn parse_rejects_missing_unknown_and_invalid_arguments() {
        for (extra, expected) in [
            (&[][..], "--tz is required"),
            (&["--tz"][..], "missing value for --tz"),
            (
                &["--tz", "UTC", "--frobnicate"],
                "unknown flag `--frobnicate`",
            ),
            (&["--tz", "UTC", "--runs", "0"], "invalid --runs `0`"),
            (
                &["--tz", "UTC", "--kind", "yearly"],
                "invalid --kind `yearly`",
            ),
            (
                &["--tz", "UTC", "--tier", "default"],
                "--tier was given twice",
            ),
            (
                &["--tz", "UTC", "--focus", "x"],
                "--focus has no effect with --kind memory",
            ),
        ] {
            let error = parse_error(&WINDOW, extra);
            assert!(error.contains(expected), "{extra:?}: {error}");
        }
        let mut bad_date = WINDOW;
        bad_date[13] = "27/12/2026";
        let error = parse_error(&bad_date, &["--tz", "UTC"]);
        assert!(error.contains("invalid --from `27/12/2026`"), "{error}");
        let mut bad_tier = WINDOW;
        bad_tier[9] = "beta";
        let error = parse_error(&bad_tier, &["--tz", "UTC"]);
        assert!(error.contains("invalid --tier `beta`"), "{error}");
    }

    /// Options whose three guarded paths are the given ones.
    fn guarded(db: PathBuf, scratch: PathBuf, out: PathBuf) -> ReportOptions {
        ReportOptions {
            db,
            scratch,
            models: "models".into(),
            binary: "llama-server.exe".into(),
            out,
            tier: ModelTier::Quality,
            runs: 1,
            target: ReportTarget::Session(1),
        }
    }

    #[test]
    fn paths_inside_the_app_data_folder_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("App.Folder");
        let work = temp.path().join("work");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let db = work.join("screensearch.db");
        let check = |db: &Path, scratch: &Path, out: &Path| {
            refuse_app_data_paths(&guarded(db.into(), scratch.into(), out.into()), &app)
                .map_err(|error| error.to_string())
        };

        check(&db, &work.join("scratch"), &work.join("out")).unwrap();
        // A sibling that only shares the name as a string prefix is a different folder.
        check(&db, &temp.path().join("App.Folder-copy"), &work).unwrap();

        // Existing or not, spelled with another case, or reached through `..`.
        let error = check(&app.join("screensearch.db"), &work, &work).unwrap_err();
        assert!(error.starts_with("--db "), "{error}");
        assert!(!error.contains('\\'), "{error}");
        let error = check(&db, &app, &work).unwrap_err();
        assert!(error.starts_with("--scratch "), "{error}");
        let error = check(&db, &work, &app.join("new/deeper")).unwrap_err();
        assert!(error.starts_with("--out "), "{error}");
        check(&db, &temp.path().join("APP.FOLDER/x"), &work).unwrap_err();
        check(&db, &work.join("../App.Folder/x"), &work).unwrap_err();
    }

    /// A junction is the link any Windows user can create; it must not hide the target.
    #[test]
    fn a_junction_into_the_app_data_folder_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("app");
        let link = temp.path().join("link");
        std::fs::create_dir_all(&app).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&app)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed: {made:?}");

        let work = temp.path().to_path_buf();
        let opts = guarded(work.join("a.db"), link.join("scratch"), work.clone());
        let error = refuse_app_data_paths(&opts, &app).unwrap_err().to_string();
        assert!(error.starts_with("--scratch "), "{error}");
        let opts = guarded(link.join("screensearch.db"), work.clone(), work);
        let error = refuse_app_data_paths(&opts, &app).unwrap_err().to_string();
        assert!(error.starts_with("--db "), "{error}");
        std::fs::remove_dir(&link).unwrap();
    }

    /// A model that fails on its first call and answers afterwards.
    #[derive(Default)]
    struct FailsFirst(AtomicBool);

    #[async_trait]
    impl AnswerProvider for FailsFirst {
        async fn answer(
            &self,
            _query: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
            tx: Sender<AnswerDelta>,
        ) -> Result<()> {
            if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                bail!("the model crashed");
            }
            tx.send(AnswerDelta::Token {
                text: "# Report\n\n- Wrote the budget. [frame 1]".into(),
            })
            .await?;
            for chunk in context {
                tx.send(AnswerDelta::Citation {
                    frame_id: chunk.frame_id,
                })
                .await?;
            }
            Ok(())
        }
    }

    fn rows(out: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(out.join(RUNS_FILE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The real engine over a real store: a failed run is recorded, the loop goes on, and a
    /// later invocation continues the numbering instead of overwriting.
    #[tokio::test]
    async fn failed_runs_are_recorded_and_numbering_continues() {
        let out = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let captured_at = 1_700_000_000_000; // 2023-11-14 UTC
        let frame = store
            .insert_frame(NewFrame {
                captured_at,
                monitor_index: 0,
                width: 1920,
                height: 1080,
                image_path: "frames/a.webp".into(),
                content_hash: "a".into(),
                app_hint: Some("Editor".into()),
                window_title: Some("budget".into()),
                browser_url: None,
                capture_trigger: None,
            })
            .await
            .unwrap();
        store
            .insert_ocr(
                frame,
                OcrResult {
                    text: "quarterly budget notes".into(),
                    mean_confidence: 0.9,
                    engine: "test".into(),
                    spans: Vec::new(),
                },
            )
            .await
            .unwrap();
        let target = ReportTarget::Window {
            kind: ReportKind::Memory,
            from: "2023-11-14".into(),
            to: "2023-11-14".into(),
            timezone: "UTC".into(),
            focus: None,
        };
        let job = ReportJob::resolve(
            &target,
            &store,
            ReportConfig::from_settings(48, &ReportsAdvanced::default()),
            Duration::from_secs(60),
            captured_at + 10 * 86_400_000,
        )
        .await
        .unwrap();
        assert_eq!(job.end - job.start, 86_400_000);

        let never = std::future::pending::<std::io::Result<()>>;
        let provider: Arc<dyn AnswerProvider> = Arc::new(FailsFirst::default());
        let failed = run_all(&job, &store, provider.clone(), 2, out.path(), never())
            .await
            .unwrap();
        assert_eq!(failed, 1);
        let recorded = rows(out.path());
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0]["run"], 1);
        assert!(recorded[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("GENERATION_FAILED"));
        assert!(recorded[0]["passes"].is_null());
        assert!(!out.path().join("run-001.md").exists());
        assert_eq!(recorded[1]["run"], 2);
        assert!(recorded[1]["error"].is_null());
        assert_eq!(recorded[1]["kind"], "memory");
        assert_eq!(recorded[1]["window_start_ms"], job.start);
        assert_eq!(recorded[1]["frame_ids"], serde_json::json!([frame]));
        let markdown = std::fs::read_to_string(out.path().join("run-002.md")).unwrap();
        assert!(markdown.contains("Wrote the budget."), "{markdown}");

        let failed = run_all(&job, &store, provider.clone(), 1, out.path(), never())
            .await
            .unwrap();
        assert_eq!(failed, 0);
        assert!(out.path().join("run-003.md").exists());

        // An interrupt is recorded too, and stops the loop. The provider never answers, so
        // only the interrupt can end the run.
        struct Hangs;
        #[async_trait]
        impl AnswerProvider for Hangs {
            async fn answer(
                &self,
                _query: &str,
                _context: &[RetrievedChunk],
                _opts: AnswerOpts,
                _tx: Sender<AnswerDelta>,
            ) -> Result<()> {
                std::future::pending().await
            }
        }
        let error = run_all(&job, &store, Arc::new(Hangs), 5, out.path(), async {
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("interrupted"), "{error}");
        let recorded = rows(out.path());
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[3]["error"], "interrupted by Ctrl+C");
    }
}
