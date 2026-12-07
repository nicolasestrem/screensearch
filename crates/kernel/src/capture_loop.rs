//! The always-on capture pipeline (`02 §5`, `03 §5`): pull a *changed* frame from
//! the [`CaptureSource`], OCR it on full resolution, lossless-WebP-encode it for storage,
//! write `frames` + `ocr_text` + an `embed_text` job in one transaction, and emit a
//! `capture_tick`. This is the cheap half of the system; everything expensive is
//! deferred to the job queue (consumed in P3+).
//!
//! The loop is shell-agnostic and driven by the traits, so it is exercised
//! end-to-end by fakes (`tests/pipeline.rs`) with no Windows APIs involved.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use tokio::sync::{broadcast, watch};
use traits::{
    CaptureAdvanced, CaptureSkipReason, CaptureSource, CaptureTick, CapturedFrame, JobKind,
    NewFrame, NewJob, OcrProvider, OcrTimedOut, Result, Store, TextFilterContext,
};

use crate::capture_health::CaptureHealthTracker;

use crate::capture_observations::{
    CaptureInterruptionReason, CaptureObservation, CaptureObservationBuffer,
};
use crate::events::KernelEvent;

/// Why the capture loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureLoopExit {
    /// The user or shell requested capture stop.
    StopRequested,
    /// The capture source ended without an explicit stop request.
    SourceShutdown,
}

/// Shared slot handing a demanded frame's `frame_id` back to a waiting `capture_now`
/// caller (mark-this-moment, `03 §7b`, D8). The kernel registers a fresh one-shot sender
/// before issuing a demand; [`run_capture_loop`] takes it once the demanded frame lands.
pub type PendingDemand = Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<i64>>>>;

/// Everything the capture loop needs besides the [`CaptureSource`] itself. Built
/// by the kernel on [`start_capture`](crate::Kernel::start_capture) and reused for
/// the loop's lifetime.
pub struct LoopCtx {
    pub store: Arc<dyn Store>,
    pub ocr: Arc<dyn OcrProvider>,
    /// Absolute directory under which stored captures (lossless WebP) are written
    /// (`<app-data>/frames`).
    pub frames_dir: PathBuf,
    pub events: broadcast::Sender<KernelEvent>,
    /// `enrich.embed_text` — whether each stored frame enqueues an `embed_text` job.
    pub enrich_embed_text: bool,
    /// `storage.max_width` — captures wider than this are downscaled (aspect kept);
    /// `0` = native (no downscale), keeping ultra-wide captures legible.
    pub max_width: u32,
    /// PR3 attention-filter thresholds (`03 §8`), snapshotted at capture start (a
    /// runtime change applies on the next capture start, like the other capture/storage
    /// settings — `07` #35). `text.chrome_suppress_min_seen`.
    pub chrome_suppress_min_seen: u32,
    /// `text.chrome_protect_min_chars`.
    pub chrome_protect_min_chars: u32,
    /// `text.chrome_region_buckets`.
    pub chrome_region_buckets: u32,
    /// Slot to return a demanded frame's id to a waiting `capture_now` caller (`03 §7b`,
    /// D8). Shared with the kernel; fired only for the one frame flagged `demanded`.
    pub pending_demand: PendingDemand,
    /// The capture loop's own bound on one `recognize` call (A166): a backstop above the OCR
    /// leg's `capture.ocr_timeout_ms`, see [`ocr_backstop`]. A frame still unrecognized after
    /// it is dropped and counted as `ocr_timeout`.
    pub ocr_timeout: Duration,
}

/// Slack added to the OCR backstop beyond the OCR timeout and the UIA hard timeout: the
/// RGBA→BGRA copy and the blocking-pool hand-off happen outside both of those clocks.
pub const OCR_BACKSTOP_MARGIN_MS: u64 = 1_000;

/// The capture loop's bound on one `recognize` call. The OCR provider enforces
/// `capture.ocr_timeout_ms` on the OCR leg itself (and respawns its worker); the UIA-first
/// composite may spend up to the UIA hard timeout (2 × `capture.uia_latency_budget_ms`,
/// `03 §8`) before that leg starts. So the backstop is strictly longer than both together and
/// only fires for a provider that ignores its own timeout.
pub fn ocr_backstop(capture: &CaptureAdvanced) -> Duration {
    let ocr = u64::from(capture.ocr_timeout_ms);
    let uia_hard = 2 * u64::from(capture.uia_latency_budget_ms);
    Duration::from_millis(ocr + uia_hard + OCR_BACKSTOP_MARGIN_MS)
}

/// Runs the capture loop until the source yields `None` (shutdown) or `stop` fires.
/// Per-frame errors are logged and the frame is skipped — capture keeps going
/// (`03 §12` "corrupt/oversized frame → mark + skip; capture continues"). Dropping
/// `capture` on return releases the underlying OS capture resources.
pub async fn run_capture_loop(
    capture: Box<dyn CaptureSource>,
    ctx: LoopCtx,
    stop: watch::Receiver<bool>,
) -> CaptureLoopExit {
    run_capture_loop_observed(capture, ctx, stop, None, None).await
}

/// The controller installs its observer directly, rather than relying on the
/// lossy broadcast event bus. Keep the public LoopCtx/direct-loop seam unchanged.
pub(crate) async fn run_capture_loop_observed(
    mut capture: Box<dyn CaptureSource>,
    ctx: LoopCtx,
    mut stop: watch::Receiver<bool>,
    observations: Option<Arc<std::sync::Mutex<CaptureObservationBuffer>>>,
    health: Option<Arc<CaptureHealthTracker>>,
) -> CaptureLoopExit {
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => {
                tracing::info!("capture loop: stop requested");
                return CaptureLoopExit::StopRequested;
            }
            res = capture.next_frame() => match res {
                Ok(Some(frame)) => {
                    let monitor = frame.monitor_index;
                    let captured_at = frame.captured_at;
                    if let Some(health) = &health {
                        health.record_grabbed();
                        // Low disk (A166): store nothing, before any OCR or encode work.
                        if health.low_disk() {
                            health.record_skip(CaptureSkipReason::LowDisk);
                            if frame.demanded {
                                // Release a waiting capture_now at once ("dropped before it
                                // could be marked") rather than letting it time out.
                                drop(
                                    ctx.pending_demand
                                        .lock()
                                        .expect("pending demand lock poisoned")
                                        .take(),
                                );
                            }
                            continue;
                        }
                    }
                    match process_frame(&ctx, frame).await {
                        Ok(()) => {
                            if let Some(health) = &health {
                                health.record_stored(captured_at);
                            }
                        }
                        Err(e) => {
                            // A timeout is told apart by its typed marker, never by its text.
                            let reason = if e.downcast_ref::<OcrTimedOut>().is_some() {
                                CaptureSkipReason::OcrTimeout
                            } else {
                                CaptureSkipReason::ProcessError
                            };
                            // No frame content in the log (privacy, 03 §9) — just the error.
                            tracing::warn!(
                                monitor,
                                reason = reason.as_str(),
                                error = %e,
                                "capture loop: dropping frame"
                            );
                            if let Some(health) = &health {
                                health.record_skip(reason);
                            }
                            observe_worker_error(&observations);
                        }
                    }
                }
                Ok(None) => {
                    tracing::info!("capture loop: source signaled shutdown");
                    return CaptureLoopExit::SourceShutdown;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "capture loop: source error");
                    if let Some(health) = &health {
                        health.record_skip(CaptureSkipReason::CaptureError);
                    }
                    observe_worker_error(&observations);
                }
            }
        }
    }
}

fn observe_worker_error(observations: &Option<Arc<std::sync::Mutex<CaptureObservationBuffer>>>) {
    if let Some(observations) = observations {
        observations
            .lock()
            .expect("capture observations lock poisoned")
            .record(
                crate::worker_pool::now_ms(),
                CaptureObservation::Interrupted(CaptureInterruptionReason::WorkerError),
            );
    }
}

/// OCR → encode → store one frame, then enqueue enrichment and emit the tick.
/// OCR runs on the **full-resolution** pixels before the storage downscale (`03 §8`).
async fn process_frame(ctx: &LoopCtx, frame: CapturedFrame) -> Result<()> {
    let ocr = match tokio::time::timeout(ctx.ocr_timeout, ctx.ocr.recognize(&frame)).await {
        Ok(result) => result?,
        Err(_) => {
            let timeout_ms = u64::try_from(ctx.ocr_timeout.as_millis()).unwrap_or(u64::MAX);
            return Err(anyhow::Error::new(OcrTimedOut { timeout_ms }));
        }
    };

    let (rel_db_path, abs_path) =
        image_paths(&ctx.frames_dir, frame.captured_at, frame.monitor_index);
    let encode_started = std::time::Instant::now();
    let abs_for_cleanup = abs_path.clone();
    let encoded_bytes = write_webp(frame.pixels.clone(), abs_path, ctx.max_width).await?;
    // Per-frame encode timing: how long the awaited storage encode holds the capture
    // loop, and the stored file size. Privacy-safe: durations + dimensions + byte
    // counts only — no screen content.
    tracing::info!(
        monitor = frame.monitor_index,
        encode_ms = encode_started.elapsed().as_millis() as u64,
        encoded_bytes,
        src_width = frame.width,
        src_height = frame.height,
        "capture encode"
    );

    // One writer transaction (`03 §4` Connections, A166): the frame row, its text with PR3's
    // attention filter applied (`03 §3b`: roles classified, filtered `content_text` so
    // embeddings and default search use filtered text, chrome catalog bumped) and the
    // `embed_text` job (priority normal) commit together or not at all. `target_rect` came
    // from this frame's monitor at capture time; thresholds are the capture-start snapshot.
    // vision_tag is NEVER auto-enqueued here (03 §5, 13.3).
    let embed_job = ctx.enrich_embed_text.then_some(NewJob {
        kind: JobKind::EmbedText,
        frame_id: None, // set to the new frame by the store
        priority: crate::PRIO_EMBED_TEXT,
        max_attempts: 3,
        not_before: 0,
    });
    let written = ctx
        .store
        .insert_captured_frame(
            NewFrame {
                captured_at: frame.captured_at,
                monitor_index: frame.monitor_index,
                width: frame.width,
                height: frame.height,
                image_path: rel_db_path,
                content_hash: frame.content_hash.clone(),
                app_hint: frame.app_hint.clone(),
                window_title: frame.window_title.clone(),
                browser_url: None, // needs UI Automation — deferred past P2
                capture_trigger: Some(frame.trigger), // why this frame was captured (03 §4)
            },
            ocr,
            TextFilterContext {
                target_rect: frame.target_rect,
                chrome_suppress_min_seen: ctx.chrome_suppress_min_seen,
                chrome_protect_min_chars: ctx.chrome_protect_min_chars,
                chrome_region_buckets: ctx.chrome_region_buckets,
            },
            embed_job,
        )
        .await;
    let frame_id = match written {
        Ok(id) => id,
        Err(e) => {
            // Nothing was stored, so the screenshot would be an orphan: remove it.
            if let Err(rm) = std::fs::remove_file(&abs_for_cleanup) {
                if rm.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(error = %rm, "could not remove the screenshot of an unstored frame");
                }
            }
            return Err(e);
        }
    };

    // Mark-this-moment (`03 §7b`, D8): hand the demanded frame's id back to the waiting
    // `capture_now` caller once the frame and its text are committed. Only the one demanded
    // monitor's frame carries the flag; a failed write sends nothing, so no mark is saved.
    if frame.demanded {
        if let Some(tx) = ctx
            .pending_demand
            .lock()
            .expect("pending demand lock poisoned")
            .take()
        {
            let _ = tx.send(frame_id);
        }
    }

    let _ = ctx.events.send(KernelEvent::CaptureTick(CaptureTick {
        frame_id,
        captured_at: frame.captured_at,
        monitor_index: frame.monitor_index,
    }));
    Ok(())
}

/// `(image_path stored in the DB, absolute path to write)`. The DB path is relative
/// to the app-data dir; frames shard into per-day buckets (`frames/day-<n>/…`) by
/// `captured_at` (unix-ms / 86_400_000) — no calendar dependency (recorded in `07`).
fn image_paths(frames_dir: &std::path::Path, captured_at: i64, monitor: u32) -> (String, PathBuf) {
    let day = captured_at.div_euclid(86_400_000);
    let rel_within = format!("day-{day}/{captured_at}-{monitor}.webp");
    let abs = frames_dir.join(&rel_within);
    (format!("frames/{rel_within}"), abs)
}

/// Downscale to `max_width` (aspect-preserved; `0` = native, no downscale) and encode as
/// **lossless WebP**, creating parent dirs. Lossless keeps text crisp (no JPEG ringing on
/// an ultra-wide capture) and compresses flat UI well; the constant alpha of an opaque
/// screen is dropped to RGB. Runs on the blocking pool (CPU + file IO). Returns the
/// encoded file size in bytes.
async fn write_webp(pixels: Arc<RgbaImage>, path: PathBuf, max_width: u32) -> Result<u64> {
    tokio::task::spawn_blocking(move || -> Result<u64> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let resized = maybe_resize(&pixels, max_width);
        let rgb = image::DynamicImage::ImageRgba8(resized).into_rgb8();
        let file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        image::codecs::webp::WebPEncoder::new_lossless(file).write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )?;
        // The byte count is observational (timing log only) — a post-write metadata
        // failure (AV scan holding the file, transient ACL) must not fail the frame,
        // which is already safely on disk. `0` in the log flags the anomaly.
        Ok(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0))
    })
    .await?
}

/// Clone-and-resize to `max_width` if wider; otherwise clone as-is. `max_width == 0` means
/// native resolution (no downscale).
fn maybe_resize(pixels: &RgbaImage, max_width: u32) -> RgbaImage {
    if max_width == 0 || pixels.width() <= max_width {
        return pixels.clone();
    }
    let ratio = f64::from(max_width) / f64::from(pixels.width());
    let new_h = ((f64::from(pixels.height()) * ratio).round() as u32).max(1);
    image::imageops::resize(
        pixels,
        max_width,
        new_h,
        image::imageops::FilterType::Triangle,
    )
}

#[cfg(test)]
mod tests {
    use super::{image_paths, maybe_resize};
    use image::RgbaImage;
    use std::path::Path;

    mod ocr_timeout {
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        use image::{Rgba, RgbaImage};
        use tokio::sync::{broadcast, watch};
        use traits::{
            CaptureSkipReason, CaptureSource, CapturedFrame, MonitorInfo, OcrProvider, OcrResult,
            Result, Store,
        };

        use crate::capture_health::CaptureHealthTracker;
        use crate::capture_loop::{run_capture_loop_observed, CaptureLoopExit, LoopCtx};

        struct Replay(VecDeque<CapturedFrame>);

        #[async_trait::async_trait]
        impl CaptureSource for Replay {
            fn monitors(&self) -> Vec<MonitorInfo> {
                Vec::new()
            }
            async fn next_frame(&mut self) -> Result<Option<CapturedFrame>> {
                Ok(self.0.pop_front())
            }
        }

        /// The first call never returns (a wedged recognizer that ignores any timeout); every
        /// later call answers at once.
        struct HangsOnce(AtomicUsize);

        #[async_trait::async_trait]
        impl OcrProvider for HangsOnce {
            async fn recognize(&self, _: &CapturedFrame) -> Result<OcrResult> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(OcrResult {
                    text: "ocr text".to_string(),
                    mean_confidence: -1.0,
                    engine: "fake".to_string(),
                    spans: Vec::new(),
                })
            }
        }

        fn frame(captured_at: i64) -> CapturedFrame {
            CapturedFrame {
                monitor_index: 0,
                width: 4,
                height: 4,
                captured_at,
                pixels: Arc::new(RgbaImage::from_pixel(4, 4, Rgba([1, 2, 3, 255]))),
                content_hash: format!("hash-{captured_at}"),
                app_hint: None,
                window_title: None,
                target_rect: None,
                foreground_hwnd: None,
                trigger: traits::CaptureTrigger::Timer,
                demanded: false,
            }
        }

        /// A fake OCR that never returns: the frame is dropped after the loop's bound, the
        /// loop goes on to the next frame, and the drop counts as `ocr_timeout`, not as a
        /// processing error (A166).
        #[tokio::test]
        async fn a_hung_ocr_drops_the_frame_and_the_loop_continues() {
            let tmp = tempfile::tempdir().unwrap();
            let db = Arc::new(store::SqliteStore::open_in_memory().unwrap());
            let store: Arc<dyn Store> = db.clone();
            let (events, _rx) = broadcast::channel(16);
            let (_stop_tx, stop_rx) = watch::channel(false);
            let ctx = LoopCtx {
                store: store.clone(),
                ocr: Arc::new(HangsOnce(AtomicUsize::new(0))),
                frames_dir: tmp.path().join("frames"),
                events,
                enrich_embed_text: true,
                max_width: 0,
                chrome_suppress_min_seen: 12,
                chrome_protect_min_chars: 48,
                chrome_region_buckets: 8,
                pending_demand: Arc::new(std::sync::Mutex::new(None)),
                ocr_timeout: Duration::from_millis(100),
            };
            let health = Arc::new(CaptureHealthTracker::new());
            let exit = tokio::time::timeout(
                Duration::from_secs(10),
                run_capture_loop_observed(
                    Box::new(Replay(VecDeque::from([frame(1_000), frame(2_000)]))),
                    ctx,
                    stop_rx,
                    None,
                    Some(health.clone()),
                ),
            )
            .await
            .expect("the loop is not wedged by the hung OCR");
            assert_eq!(exit, CaptureLoopExit::SourceShutdown);

            let w = health.close_window();
            assert_eq!((w.grabbed, w.stored), (2, 1));
            assert_eq!(w.skipped[CaptureSkipReason::OcrTimeout.index()], 1);
            assert_eq!(w.skipped[CaptureSkipReason::ProcessError.index()], 0);
            // Only the second frame was stored, with its embed job.
            assert_eq!(store.job_stats().await.unwrap().pending, 1);
            assert!(db
                .get_frame(1)
                .await
                .unwrap()
                .is_some_and(|f| f.captured_at == 2_000));
        }

        /// While the data volume is low (A166) a grabbed frame is neither OCRed nor stored,
        /// and each one counts as `low_disk`.
        #[tokio::test]
        async fn low_disk_stores_nothing_and_counts_each_frame() {
            let tmp = tempfile::tempdir().unwrap();
            let db = Arc::new(store::SqliteStore::open_in_memory().unwrap());
            let store: Arc<dyn Store> = db.clone();
            let ocr = Arc::new(HangsOnce(AtomicUsize::new(1)));
            let (events, _rx) = broadcast::channel(16);
            let (_stop_tx, stop_rx) = watch::channel(false);
            let (demand_tx, mut demand_rx) = tokio::sync::oneshot::channel::<i64>();
            let ctx = LoopCtx {
                store: store.clone(),
                ocr: ocr.clone(),
                frames_dir: tmp.path().join("frames"),
                events,
                enrich_embed_text: true,
                max_width: 0,
                chrome_suppress_min_seen: 12,
                chrome_protect_min_chars: 48,
                chrome_region_buckets: 8,
                pending_demand: Arc::new(std::sync::Mutex::new(Some(demand_tx))),
                ocr_timeout: Duration::from_secs(5),
            };
            let health = Arc::new(CaptureHealthTracker::new());
            health.set_low_disk(true);
            let mut demanded = frame(2_000);
            demanded.demanded = true;
            run_capture_loop_observed(
                Box::new(Replay(VecDeque::from([frame(1_000), demanded]))),
                ctx,
                stop_rx,
                None,
                Some(health.clone()),
            )
            .await;
            let w = health.close_window();
            assert_eq!((w.grabbed, w.stored), (2, 0));
            assert_eq!(w.skipped[CaptureSkipReason::LowDisk.index()], 2);
            assert_eq!(ocr.0.load(Ordering::SeqCst), 1, "OCR was never called");
            assert!(db.get_frame(1).await.unwrap().is_none());
            assert!(!tmp.path().join("frames").exists(), "no WebP written");
            assert!(
                matches!(
                    demand_rx.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                ),
                "a waiting capture_now is released, not left to time out"
            );
        }
    }

    /// Stored captures are WebP, sharded into per-day buckets by `captured_at`.
    #[test]
    fn image_paths_are_webp_and_day_sharded() {
        let (rel, abs) = image_paths(Path::new("/data/frames"), 1_700_000_000_000, 0);
        assert!(rel.starts_with("frames/day-"), "day-sharded: {rel}");
        assert!(rel.ends_with(".webp"), "stored as webp: {rel}");
        assert_eq!(abs.extension().and_then(|s| s.to_str()), Some("webp"));
    }

    /// `max_width == 0` is the native sentinel: an ultra-wide frame is stored at full
    /// width so its text stays legible (the readability fix).
    #[test]
    fn native_max_width_zero_does_not_downscale() {
        let img = RgbaImage::new(3440, 1440);
        let out = maybe_resize(&img, 0);
        assert_eq!((out.width(), out.height()), (3440, 1440));
    }

    /// A positive `max_width` below native downscales, preserving aspect ratio.
    #[test]
    fn positive_max_width_downscales_keeping_aspect() {
        let img = RgbaImage::new(3440, 1440);
        let out = maybe_resize(&img, 1720);
        assert_eq!(out.width(), 1720);
        assert_eq!(out.height(), 720, "aspect preserved (1720/3440 * 1440)");
    }

    /// A `max_width` at or above the frame width is a no-op (never upscales).
    #[test]
    fn max_width_at_or_above_native_is_noop() {
        let img = RgbaImage::new(1280, 720);
        let out = maybe_resize(&img, 4000);
        assert_eq!((out.width(), out.height()), (1280, 720));
    }
}
