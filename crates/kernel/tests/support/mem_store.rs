//! A non-blocking in-memory `Store` for paused-clock kernel tests.
//!
//! `SqliteStore` runs every call on `spawn_blocking`; under `start_paused` tokio auto-advances
//! the clock while such a call is in flight, which would fire timeouts and 60 s ticks out of
//! order. This fake answers immediately and implements only what capture, settings and the
//! health heartbeat touch; anything else is a test wiring error.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use traits::{
    ChunkSource, Embedding, FrameEnrichmentInput, HealthStoreRead, Job, JobKind, JobStats,
    NewFrame, NewJob, OcrResult, QueueDepth, SearchHit, SearchQuery, Store, VisionAnalysis,
};

#[derive(Default)]
pub struct MemStore {
    next_frame_id: AtomicI64,
    settings: Mutex<HashMap<String, String>>,
    /// What the next health read reports as `dead_jobs` (a marker the test changes to prove a
    /// later refresh happened).
    pub dead_marker: AtomicU64,
    pub health_reads: AtomicUsize,
    pub frames_inserted: AtomicUsize,
}

#[allow(dead_code)]
impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Store for MemStore {
    async fn health_store_read(&self) -> anyhow::Result<HealthStoreRead> {
        self.health_reads.fetch_add(1, Ordering::SeqCst);
        Ok(HealthStoreRead {
            queue: JobKind::ALL
                .iter()
                .map(|&kind| QueueDepth {
                    kind,
                    pending: 0,
                    running: 0,
                    dead: 0,
                })
                .collect(),
            dead_jobs: self.dead_marker.load(Ordering::SeqCst),
            last_report: None,
            db_bytes: Some(8192),
        })
    }
    async fn insert_frame(&self, _: NewFrame) -> anyhow::Result<i64> {
        self.frames_inserted.fetch_add(1, Ordering::SeqCst);
        Ok(self.next_frame_id.fetch_add(1, Ordering::SeqCst) + 1)
    }
    async fn insert_ocr(&self, _: i64, _: OcrResult) -> anyhow::Result<()> {
        Ok(())
    }
    async fn insert_vision(&self, _: i64, _: VisionAnalysis) -> anyhow::Result<()> {
        unreachable!("vision is not part of these tests")
    }
    async fn upsert_text_embedding(
        &self,
        _: i64,
        _: i32,
        _: &str,
        _: ChunkSource,
        _: &Embedding,
        _: &str,
    ) -> anyhow::Result<()> {
        unreachable!("embedding is not part of these tests")
    }
    async fn hybrid_search(&self, _: &SearchQuery) -> anyhow::Result<Vec<SearchHit>> {
        unreachable!("search is not part of these tests")
    }
    async fn get_enrichment_input(&self, _: i64) -> anyhow::Result<Option<FrameEnrichmentInput>> {
        unreachable!("enrichment is not part of these tests")
    }
    async fn enqueue_job(&self, _: NewJob) -> anyhow::Result<i64> {
        Ok(1)
    }
    async fn claim_jobs(&self, _: &[JobKind], _: u32, _: i64) -> anyhow::Result<Vec<Job>> {
        Ok(Vec::new())
    }
    async fn complete_job(&self, _: i64) -> anyhow::Result<()> {
        Ok(())
    }
    async fn fail_job(&self, _: i64, _: &str, _: Option<i64>) -> anyhow::Result<()> {
        Ok(())
    }
    async fn job_stats(&self) -> anyhow::Result<JobStats> {
        Ok(JobStats::default())
    }
    async fn reset_stale_running_jobs(&self, _: i64) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.settings.lock().unwrap().get(key).cloned())
    }
    async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.settings
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }
    async fn delete_settings(&self, _: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
}
