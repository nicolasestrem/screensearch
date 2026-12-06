//! HTTP client for the `llama-server` sidecar's OpenAI-compatible API (`03 §6`).
//!
//! The sidecar serves plain HTTP on `127.0.0.1:<ephemeral>`; this module speaks the
//! two shapes P4 needs: a **non-streaming** chat completion for vision tagging (image
//! in, description out) and a **streaming** (SSE) chat completion for answers. The
//! streaming side normalizes both ways a llama.cpp build surfaces a reasoning trace —
//! a dedicated `reasoning_content` delta field, or `content` text that the answer
//! provider later splits on `<think>` tags — into a neutral [`StreamPiece`] flow.

use std::sync::Arc;

use anyhow::{Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;
use tokio::sync::OnceCell;
use tokio::time::{timeout, timeout_at, Duration, Instant};

/// Bounded waits for the localhost sidecar. The defaults are intentionally long
/// enough for real model work while still preventing an unresponsive process from
/// pinning a worker or answer stream forever.
#[derive(Debug, Clone, Copy)]
pub struct ClientTimeouts {
    pub health: Duration,
    pub completion: Duration,
    pub stream_connect: Duration,
    pub stream_idle: Duration,
}

impl Default for ClientTimeouts {
    fn default() -> Self {
        Self {
            health: Duration::from_secs(2),
            completion: Duration::from_secs(120),
            stream_connect: Duration::from_secs(30),
            stream_idle: Duration::from_secs(30),
        }
    }
}

/// One message in a chat request. `content` is either a plain string (answer lane) or
/// a multimodal parts array (vision lane: text + an image data URL).
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: MessageContent,
}

impl ChatMessage {
    /// A text-only message.
    pub fn text(role: &'static str, text: impl Into<String>) -> Self {
        Self {
            role,
            content: MessageContent::Text(text.into()),
        }
    }

    /// A user message pairing a prompt with one image (a `data:` URL).
    pub fn image(prompt: impl Into<String>, image_data_url: impl Into<String>) -> Self {
        Self {
            role: "user",
            content: MessageContent::Parts(vec![
                ContentPart::Text {
                    text: prompt.into(),
                },
                ContentPart::ImageUrl {
                    image_url: ImageUrl {
                        url: image_data_url.into(),
                    },
                },
            ]),
        }
    }
}

/// Either a plain string or a multimodal parts array (serialized untagged so it
/// matches the OpenAI wire format).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

/// One part of a multimodal message.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum ContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

/// A neutral streamed piece — the client's view of an SSE delta, before the answer
/// provider maps it to a typed `AnswerDelta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPiece {
    /// A token of the model's reasoning trace (from a `reasoning_content` delta).
    Reasoning(String),
    /// A token of normal assistant output.
    Content(String),
    /// The stream terminated (`data: [DONE]`).
    Done,
}

#[derive(Serialize)]
struct ChatRequest {
    messages: Vec<ChatMessage>,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Optional OpenAI-style structured-output constraint. `llama-server` converts a
    /// `json_schema` here into a sampling grammar, so the vision lane can force a
    /// well-shaped object (enum `activity_type`, numeric `confidence`) rather than
    /// trusting the prompt alone (`07` #20). Omitted from the body when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}
#[derive(Deserialize)]
struct Choice {
    message: RespMessage,
}
#[derive(Deserialize)]
struct RespMessage {
    #[serde(default)]
    content: Option<String>,
}

/// The part of `GET /props` the report reasoning control reads (`03 §8b` Reasoning).
#[derive(Deserialize)]
struct PropsResponse {
    #[serde(default)]
    chat_template: Option<String>,
}

/// Bound on the one-time `GET /props` read; a slow or failing read means "no prefill".
const PROPS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct StreamChunk {
    choices: Vec<StreamChoice>,
}
#[derive(Deserialize)]
struct StreamChoice {
    delta: Delta,
}
#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}

/// A thin client bound to one sidecar base URL (e.g. `http://127.0.0.1:51234`).
/// Cheap to clone — `reqwest::Client` is internally reference-counted — so the
/// supervisor can hand a clone to each in-flight request.
#[derive(Clone)]
pub struct SidecarClient {
    http: reqwest::Client,
    base: String,
    timeouts: ClientTimeouts,
    /// Whether the served model's chat template uses `<think>` (`GET /props`), read once
    /// and shared by every clone. The supervisor builds one client per sidecar spawn, so the
    /// cache is per spawn: a model switch or recycle starts with an empty cell.
    think_template: Arc<OnceCell<bool>>,
}

/// What one SSE line produced.
enum SseLine {
    /// Nothing forwarded (comment, blank separator, empty or unparsable delta).
    Nothing,
    /// At least one reasoning or content piece was forwarded.
    Piece,
    /// `[DONE]` ended the stream.
    Done,
}

/// Cap on a captured error body — enough to carry llama-server's diagnostic (e.g. an
/// `n_ctx` overflow message) while keeping a huge HTML error page out of the logs/UI.
const ERROR_BODY_CAP: usize = 2048;

/// Formats a sidecar HTTP error with its status and (truncated) response body, so the
/// real cause survives instead of being collapsed into a generic "error status". Pure
/// (no I/O) so it can be unit-tested.
fn format_http_error(status: reqwest::StatusCode, body: &str, ctx: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return format!("{ctx}: sidecar returned HTTP {status}");
    }
    if body.len() <= ERROR_BODY_CAP {
        return format!("{ctx}: sidecar returned HTTP {status}: {body}");
    }
    // Truncate on a UTF-8 char boundary at or below the cap.
    let mut end = ERROR_BODY_CAP;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{ctx}: sidecar returned HTTP {status}: {}… [truncated]",
        &body[..end]
    )
}

/// Returns `resp` unchanged on a success status; otherwise reads the response body and
/// fails with a message carrying both the status code and the (truncated) body. Replaces
/// `reqwest`'s `error_for_status`, which discards the body that explains *why* the
/// sidecar rejected the request.
async fn ensure_success(resp: reqwest::Response, ctx: &str) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(anyhow::anyhow!(format_http_error(status, &body, ctx)))
}

impl SidecarClient {
    /// Builds a client for `base` (scheme + host + port, no trailing slash).
    pub fn new(base: impl Into<String>) -> Self {
        Self::with_client_timeouts(base, ClientTimeouts::default())
    }

    /// Builds a client with custom timeout values. Tests use very short durations;
    /// production uses [`ClientTimeouts::default`] via [`Self::new`]. The stream
    /// value is applied to both initial stream connection and per-chunk idle waits;
    /// use [`Self::with_client_timeouts`] when those phases need different budgets.
    pub fn with_timeouts(
        base: impl Into<String>,
        health: Duration,
        completion: Duration,
        stream_idle: Duration,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.into(),
            timeouts: ClientTimeouts {
                health,
                completion,
                stream_connect: stream_idle,
                stream_idle,
            },
            think_template: Arc::new(OnceCell::new()),
        }
    }

    /// Builds a client with fully specified timeout values.
    pub fn with_client_timeouts(base: impl Into<String>, timeouts: ClientTimeouts) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.into(),
            timeouts,
            think_template: Arc::new(OnceCell::new()),
        }
    }

    /// `GET /health` — true once the model is loaded and the server is serving.
    pub async fn health(&self) -> bool {
        let url = format!("{}/health", self.base);
        matches!(
            timeout(self.timeouts.health, self.http.get(url).send()).await,
            Ok(Ok(r)) if r.status().is_success()
        )
    }

    /// Non-streaming chat completion; returns the assistant message text. Used by the
    /// vision lane (one image → one description). `response_format`, when set, constrains
    /// the reply to a structured shape (the vision lane passes a JSON schema so the model
    /// must emit a well-formed object — `07` #20); pass `None` for an unconstrained reply.
    pub async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        response_format: Option<serde_json::Value>,
    ) -> Result<String> {
        timeout(self.timeouts.completion, async {
            let req = ChatRequest {
                messages,
                max_tokens,
                stream: false,
                temperature: Some(0.2),
                response_format,
            };
            let url = format!("{}/v1/chat/completions", self.base);
            let resp = self
                .http
                .post(url)
                .json(&req)
                .send()
                .await
                .context("sidecar chat request failed")?;
            let resp = ensure_success(resp, "sidecar chat request").await?;
            let body: ChatResponse = resp.json().await.context("decode chat response")?;
            let content = body
                .choices
                .into_iter()
                .next()
                .and_then(|c| c.message.content)
                .context("chat response had no message content")?;
            Ok(content)
        })
        .await
        .context("sidecar completion timed out")?
    }

    /// Streaming chat completion; forwards each SSE delta to `tx` as a [`StreamPiece`]
    /// and finishes with [`StreamPiece::Done`]. Used by the answer lane (Ask and every
    /// non-report summarize): the connection and every chunk wait use the client's
    /// `stream_connect`/`stream_idle` bounds.
    pub async fn stream(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        tx: &Sender<StreamPiece>,
    ) -> Result<()> {
        self.stream_with(messages, max_tokens, None, tx).await
    }

    /// A report pass's streaming completion (`03 §8b` Bounds): like [`Self::stream`], but
    /// the connection and the wait for the first SSE piece (reasoning or content) share one
    /// `first_data` bound measured from dispatch, replacing the connect and idle bounds for
    /// that phase. Missing it fails with [`traits::FirstDataTimeout`]; after the first piece
    /// the ordinary `stream_idle` bound applies between chunks.
    pub async fn stream_report(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        first_data: Duration,
        tx: &Sender<StreamPiece>,
    ) -> Result<()> {
        self.stream_with(messages, max_tokens, Some(first_data), tx)
            .await
    }

    async fn stream_with(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        first_data: Option<Duration>,
        tx: &Sender<StreamPiece>,
    ) -> Result<()> {
        let req = ChatRequest {
            messages,
            max_tokens,
            stream: true,
            temperature: Some(0.6),
            response_format: None,
        };
        let url = format!("{}/v1/chat/completions", self.base);
        let first_data_deadline = first_data.map(|bound| (bound, Instant::now() + bound));
        let send = async {
            let resp = self
                .http
                .post(url)
                .json(&req)
                .send()
                .await
                .context("sidecar stream request failed")?;
            ensure_success(resp, "sidecar stream request").await
        };
        let resp = match first_data_deadline {
            Some((after, deadline)) => timeout_at(deadline, send)
                .await
                .map_err(|_| anyhow::Error::new(traits::FirstDataTimeout { after }))??,
            None => timeout(self.timeouts.stream_connect, send)
                .await
                .context("sidecar stream timed out")??,
        };

        let mut bytes = resp.bytes_stream();
        let mut seen_piece = false;
        // Buffer raw bytes (not a lossy string): a chunk boundary can fall in the
        // middle of a multi-byte UTF-8 character, so only convert *complete lines* —
        // delimited by `\n`, which is ASCII and so always a safe split point.
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let next = match first_data_deadline {
                Some((after, deadline)) if !seen_piece => timeout_at(deadline, bytes.next())
                    .await
                    .map_err(|_| anyhow::Error::new(traits::FirstDataTimeout { after }))?,
                _ => timeout(self.timeouts.stream_idle, bytes.next())
                    .await
                    .context("sidecar stream timed out waiting for SSE data")?,
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.context("sidecar stream chunk failed")?;
            buf.extend_from_slice(&chunk);
            // Process complete lines; keep any partial trailing line in `buf`.
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                match self.handle_sse_line(line.trim_end(), tx).await? {
                    SseLine::Done => return Ok(()),
                    SseLine::Piece => seen_piece = true,
                    SseLine::Nothing => {}
                }
            }
        }
        // Stream ended without an explicit [DONE]; still signal completion.
        let _ = tx.send(StreamPiece::Done).await;
        Ok(())
    }

    /// Whether the served model's chat template uses `<think>` tags (`GET /props`
    /// `chat_template`), read once per sidecar spawn. The report reasoning control
    /// (`03 §8b`) sends its closed-think prefill only when this is true. A failed or slow
    /// read answers `false` (no prefill, the pre-amendment request) and is not cached, so a
    /// later pass reads again.
    pub async fn chat_template_uses_think(&self) -> bool {
        if let Some(cached) = self.think_template.get() {
            return *cached;
        }
        let url = format!("{}/props", self.base);
        let read = timeout(PROPS_TIMEOUT, async {
            let resp = self.http.get(url).send().await.context("props request")?;
            let resp = ensure_success(resp, "sidecar props request").await?;
            resp.json::<PropsResponse>()
                .await
                .context("decode props response")
        })
        .await;
        match read {
            Ok(Ok(props)) => {
                let uses_think = props
                    .chat_template
                    .as_deref()
                    .is_some_and(|template| template.contains("<think>"));
                if self.think_template.set(uses_think).is_ok() {
                    tracing::info!(
                        think_template = uses_think,
                        "answer chat template read; report passes request reasoning off only for a <think> template"
                    );
                }
                uses_think
            }
            Ok(Err(error)) => {
                tracing::warn!(error = %format_args!("{error:#}"), "answer chat template unreadable; report passes send no reasoning prefill");
                false
            }
            Err(_) => {
                tracing::warn!(
                    "answer chat template read timed out; report passes send no reasoning prefill"
                );
                false
            }
        }
    }

    /// Parses one SSE line and forwards its pieces.
    async fn handle_sse_line(&self, line: &str, tx: &Sender<StreamPiece>) -> Result<SseLine> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(SseLine::Nothing); // comments / blank separators / event: lines
        };
        let data = data.trim();
        if data.is_empty() {
            return Ok(SseLine::Nothing);
        }
        if data == "[DONE]" {
            let _ = tx.send(StreamPiece::Done).await;
            return Ok(SseLine::Done);
        }
        let chunk: StreamChunk = match serde_json::from_str(data) {
            Ok(c) => c,
            Err(e) => {
                // A malformed frame shouldn't abort a long answer; log and skip.
                tracing::debug!(error = %e, "sidecar: skipping unparsable SSE frame");
                return Ok(SseLine::Nothing);
            }
        };
        let mut forwarded = SseLine::Nothing;
        if let Some(delta) = chunk.choices.into_iter().next().map(|c| c.delta) {
            if let Some(r) = delta.reasoning_content.filter(|s| !s.is_empty()) {
                let _ = tx.send(StreamPiece::Reasoning(r)).await;
                forwarded = SseLine::Piece;
            }
            if let Some(c) = delta.content.filter(|s| !s.is_empty()) {
                let _ = tx.send(StreamPiece::Content(c)).await;
                forwarded = SseLine::Piece;
            }
        }
        Ok(forwarded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(response_format: Option<serde_json::Value>) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::text("user", "hi")],
            max_tokens: 16,
            stream: false,
            temperature: Some(0.2),
            response_format,
        }
    }

    #[test]
    fn response_format_is_omitted_from_body_when_none() {
        let json = serde_json::to_string(&req(None)).unwrap();
        assert!(
            !json.contains("response_format"),
            "an unconstrained request must not carry a response_format key: {json}"
        );
    }

    #[test]
    fn response_format_is_serialized_when_set() {
        let json = serde_json::to_string(&req(Some(serde_json::json!({ "type": "json_object" }))))
            .unwrap();
        assert!(json.contains("\"response_format\""), "missing key: {json}");
        assert!(
            json.contains("json_object"),
            "schema not serialized: {json}"
        );
    }

    #[test]
    fn http_error_includes_status_and_body() {
        let msg = format_http_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "  the request exceeds the available context size  ",
            "sidecar chat request",
        );
        assert!(msg.contains("500"), "status missing: {msg}");
        assert!(
            msg.contains("exceeds the available context size"),
            "body missing (trimmed): {msg}"
        );
    }

    #[test]
    fn http_error_handles_empty_body() {
        // A blank body must collapse to just the status — no dangling "HTTP 502: " tail.
        let msg = format_http_error(reqwest::StatusCode::BAD_GATEWAY, "   ", "ctx");
        assert_eq!(msg, "ctx: sidecar returned HTTP 502 Bad Gateway");
    }

    #[test]
    fn http_error_truncates_long_body_on_char_boundary() {
        // A multi-byte char straddling the cap must not panic and must mark truncation.
        let body = "é".repeat(ERROR_BODY_CAP); // 2 bytes each → well over the cap
        let msg = format_http_error(reqwest::StatusCode::BAD_REQUEST, &body, "ctx");
        assert!(msg.contains("400"), "status missing");
        assert!(msg.contains("[truncated]"), "truncation marker missing");
    }
}
