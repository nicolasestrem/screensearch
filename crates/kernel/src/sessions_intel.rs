//! Session title/summary generation (D3): the in-app request path and, since 2026-12
//! (`03 §7e`, `06` #162), the kernel's background `session_summarize` job. API/MCP reads never
//! call this module.

use std::fmt;
use std::sync::Arc;

use traits::{AnswerOpts, AnswerProvider, RetrievedChunk, Session, Store};

const MAX_CONTEXT_FRAMES: usize = 24;
const MIN_USEFUL_SUMMARY_CHARS: usize = 32;

/// A generation failure that retrying in this process run cannot cure: the session is gone,
/// has no filtered content to summarize, or the model's answer was rejected twice. The
/// background job puts such a session in its per-run skip set (`03 §7e`, `06` #162); any
/// other error (a sidecar or store failure) is transient and the job retries. The `Display`
/// text is the message the in-app path has always returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSummaryTerminal {
    NotFound(i64),
    NoContent(i64),
    RejectedTwice(i64),
    Disappeared(i64, &'static str),
}

impl fmt::Display for SessionSummaryTerminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "session {id} not found"),
            Self::NoContent(id) => {
                write!(f, "session {id} has no filtered content_text to summarize")
            }
            Self::RejectedTwice(id) => {
                write!(
                    f,
                    "session {id} summary was rejected twice; cache left empty"
                )
            }
            Self::Disappeared(id, when) => write!(f, "session {id} disappeared {when}"),
        }
    }
}

impl std::error::Error for SessionSummaryTerminal {}

/// Whether `error` from [`generate_session_title_summary`] is a [`SessionSummaryTerminal`].
pub fn is_terminal_summary_failure(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SessionSummaryTerminal>().is_some()
}

/// Generates and validates a title + summary in at most two `summarize` calls, then
/// caches both with model provenance. A fully cached row performs no model call.
pub async fn generate_session_title_summary(
    store: Arc<dyn Store>,
    answer: Arc<dyn AnswerProvider>,
    session_id: i64,
) -> anyhow::Result<Session> {
    let mut current = store
        .get_session(session_id)
        .await?
        .ok_or(SessionSummaryTerminal::NotFound(session_id))?;
    let rejected_cached_summary = current
        .summary
        .as_deref()
        .filter(|summary| !is_useful_session_summary(summary));
    if let Some(summary) = rejected_cached_summary {
        tracing::warn!(
            session_id,
            summary_len = summary.chars().count(),
            "invalid cached session summary rejected; clearing cache before regeneration"
        );
        if !store.clear_session_title_summary(session_id).await? {
            return Err(SessionSummaryTerminal::Disappeared(
                session_id,
                "before its invalid summary cache could be cleared",
            )
            .into());
        }
        current.title = None;
        current.summary = None;
        current.summary_model = None;
    } else if current.title.is_some()
        && current.summary.is_some()
        && current.summary_model.is_some()
    {
        return Ok(current);
    }

    let frames = store.session_frames_meta(session_id).await?;
    let sampled_ids = evenly_sample_ids(&frames, MAX_CONTEXT_FRAMES);
    let contents = store.content_texts_for_frames(&sampled_ids).await?;
    if contents.is_empty() {
        return Err(SessionSummaryTerminal::NoContent(session_id).into());
    }
    let context: Vec<RetrievedChunk> = contents
        .into_iter()
        .map(|content| RetrievedChunk {
            frame_id: content.frame_id,
            text: content.content_text,
            score: 1.0,
            captured_at: content.captured_at,
            session: None,
            label: traits::ChunkLabel::Frame,
        })
        .collect();
    let mut attempt = 0;
    let (title, summary) = loop {
        let (generated, _) = answer
            .summarize(
                "Create a neutral recall label from the supplied ScreenSearch session frames. Do not invent facts.",
                "Return exactly two lines: `Title: <short title>` then `Summary: <concise factual summary>`.",
                &context,
                AnswerOpts {
                    thinking: false,
                    max_tokens: 384,
                },
            )
            .await?;
        let rejected_summary_len = match parse_generated(&generated) {
            Ok((title, summary)) if is_useful_session_summary(&summary) => {
                break (title, summary);
            }
            Ok((_, summary)) => summary.chars().count(),
            Err(_) => 0,
        };
        if attempt == 1 {
            // D8 favors omission over invented output: preserve the NULL cache rather than
            // expose model garbage through the only value-delivery surface. The caller must see
            // a terminal error, not a successful empty response that renders as indefinite
            // generation (usage review 2026-08-01 §7.4).
            tracing::warn!(
                session_id,
                summary_len = rejected_summary_len,
                "session summary generation rejected twice; leaving cache empty"
            );
            return Err(SessionSummaryTerminal::RejectedTwice(session_id).into());
        }
        attempt += 1;
    };
    let model = answer
        .answer_model_label()
        .await
        .ok_or_else(|| anyhow::anyhow!("answer provider omitted session summary provenance"))?;
    if !store
        .set_session_title_summary(session_id, &title, &summary, &model)
        .await?
    {
        return Err(SessionSummaryTerminal::Disappeared(
            session_id,
            "before its summary could be cached",
        )
        .into());
    }
    store.get_session(session_id).await?.ok_or_else(|| {
        SessionSummaryTerminal::Disappeared(session_id, "after summary cache").into()
    })
}

fn evenly_sample_ids(frames: &[traits::SegmenterFrame], limit: usize) -> Vec<i64> {
    if frames.len() <= limit {
        return frames.iter().map(|frame| frame.id).collect();
    }
    (0..limit)
        .map(|index| frames[index * (frames.len() - 1) / (limit - 1)].id)
        .collect()
}

fn parse_generated(value: &str) -> anyhow::Result<(String, String)> {
    let mut title = None;
    let mut summary = None;
    for line in value.lines() {
        if let Some(value) = line.trim().strip_prefix("Title:") {
            title = nonempty(value);
        } else if let Some(value) = line.trim().strip_prefix("Summary:") {
            summary = nonempty(value);
        }
    }
    match (title, summary) {
        (Some(title), Some(summary)) => Ok((title, summary)),
        _ => anyhow::bail!("answer model returned an invalid session title/summary shape"),
    }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}
/// Accepts only non-blank summaries of at least 32 Unicode scalar values that are not
/// standalone speaker labels. This blocks the cached `"User"` failure observed in production
/// (usage review 2026-08-01 §7.4); per D8, omission is safer than persisting model garbage.
pub fn is_useful_session_summary(value: &str) -> bool {
    let value = value.trim();
    let speaker = value.trim_matches(|character: char| !character.is_alphanumeric());
    if [
        "User",
        "Assistant",
        "System",
        "Codex",
        "ChatGPT",
        "Human",
        "AI",
    ]
    .iter()
    .any(|role| speaker.eq_ignore_ascii_case(role))
    {
        return false;
    }

    value.chars().count() >= MIN_USEFUL_SUMMARY_CHARS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: i64) -> traits::SegmenterFrame {
        traits::SegmenterFrame {
            id,
            captured_at: id,
            app_hint: None,
            window_title: None,
            browser_url: None,
        }
    }

    #[test]
    fn even_sampling_includes_both_session_endpoints() {
        let frames: Vec<_> = (1..=100).map(frame).collect();
        let sampled = evenly_sample_ids(&frames, 24);

        assert_eq!(sampled.len(), 24);
        assert_eq!(sampled.first(), Some(&1));
        assert_eq!(sampled.last(), Some(&100));
    }

    #[test]
    fn terminal_failures_keep_the_in_app_messages() {
        let cases = [
            (SessionSummaryTerminal::NotFound(7), "session 7 not found"),
            (
                SessionSummaryTerminal::NoContent(7),
                "session 7 has no filtered content_text to summarize",
            ),
            (
                SessionSummaryTerminal::RejectedTwice(7),
                "session 7 summary was rejected twice; cache left empty",
            ),
            (
                SessionSummaryTerminal::Disappeared(7, "before its summary could be cached"),
                "session 7 disappeared before its summary could be cached",
            ),
        ];
        for (terminal, message) in cases {
            let error: anyhow::Error = terminal.into();
            assert_eq!(error.to_string(), message);
            assert!(is_terminal_summary_failure(&error));
        }
        assert!(!is_terminal_summary_failure(&anyhow::anyhow!(
            "sidecar down"
        )));
    }

    #[test]
    fn degenerate_session_summaries_are_rejected() {
        for summary in ["User", "user.", " Assistant ", "", "   ", "Brief update."] {
            assert!(!is_useful_session_summary(summary), "{summary:?}");
        }
    }

    #[test]
    fn punctuated_speaker_label_over_minimum_length_is_rejected() {
        let summary = "!!!!!!!!!!!!!!!!!!!!!!!!!!!!User!!!!";

        assert!(summary.chars().count() >= MIN_USEFUL_SUMMARY_CHARS);
        assert!(!is_useful_session_summary(summary));
    }

    #[test]
    fn substantive_session_summaries_are_accepted() {
        let summaries = [
            "The implementation plan for Luminous Playground includes nine TDD-driven tasks, with one release blocker related to a legacy PHP file containing a tracked plaintext credential.",
            "The session investigated a failing desktop capture path, compared the relevant logs with stored frame metadata, and identified the missing window-title update.",
            "The user reviewed the release checklist, resolved the remaining API documentation questions, and prepared the verified changes for the next build.",
        ];

        for summary in summaries {
            assert!(is_useful_session_summary(summary), "{summary:?}");
        }
    }
}
