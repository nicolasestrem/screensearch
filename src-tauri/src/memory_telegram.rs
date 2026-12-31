//! Opt-in Telegram adapter. Tokens are held only in Credential Manager and call-local memory.
use std::sync::OnceLock;
use std::time::Duration;

use crate::memory_files::{
    heading_title, is_removed_lines_sentence, only_untraced, split_partial_leads, PARTIAL_LEAD,
};
use traits::{
    ReportOutcome, ReportRun, ReportRunKind, REPORT_ITEMS_HEADING, REPORT_NO_ITEMS,
    REPORT_TIME_HEADING,
};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC,
};

fn target(source_id: &str) -> Result<Vec<u16>, String> {
    uuid::Uuid::parse_str(source_id).map_err(|_| "invalid source identity".to_string())?;
    Ok(format!("ScreenSearch/Telegram/{source_id}")
        .encode_utf16()
        .chain(Some(0))
        .collect())
}
pub fn credential_read(source_id: &str) -> Result<Option<String>, String> {
    let name = target(source_id)?;
    let mut ptr = std::ptr::null_mut();
    // SAFETY: valid UTF-16 name and output pointer; CredFree releases the returned allocation.
    match unsafe { CredReadW(PCWSTR(name.as_ptr()), CRED_TYPE_GENERIC, None, &mut ptr) } {
        Ok(()) => {
            if ptr.is_null() {
                return Err("credential store returned no data".into());
            }
            // SAFETY: successful CredReadW supplies the blob and size in a live CREDENTIALW.
            let result = unsafe {
                let c = &*ptr;
                if c.CredentialBlobSize == 0 || c.CredentialBlob.is_null() {
                    Err("credential is empty".into())
                } else {
                    String::from_utf8(
                        std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
                            .to_vec(),
                    )
                    .map(Some)
                    .map_err(|_| "credential encoding is invalid".to_string())
                }
            };
            // SAFETY: pointer was allocated by Credential Manager above.
            unsafe { CredFree(ptr.cast()) };
            result
        }
        Err(e) if e.code().0 as u32 == 0x80070490 => Ok(None),
        Err(_) => Err("Windows Credential Manager is unavailable".into()),
    }
}
fn valid_token(token: &str) -> bool {
    let Some((id, key)) = token.split_once(':') else {
        return false;
    };
    !id.is_empty()
        && id.bytes().all(|c| c.is_ascii_digit())
        && key.len() >= 20
        && key.len() < 256
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}
pub fn credential_write(source_id: &str, token: &str) -> Result<(), String> {
    if !valid_token(token) {
        return Err("invalid Telegram bot token format".into());
    }
    let mut name = target(source_id)?;
    let mut bytes = token.as_bytes().to_vec();
    let c = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(name.as_mut_ptr()),
        CredentialBlobSize: bytes.len() as u32,
        CredentialBlob: bytes.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: name and credential bytes live until synchronous CredWriteW returns.
    let result =
        unsafe { CredWriteW(&c, 0) }.map_err(|_| "could not save Telegram credential".to_string());
    bytes.fill(0);
    result
}
pub fn credential_clear(source_id: &str) -> Result<(), String> {
    let name = target(source_id)?;
    // SAFETY: a live null-terminated UTF-16 credential name.
    match unsafe { CredDeleteW(PCWSTR(name.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 as u32 == 0x80070490 => Ok(()),
        Err(_) => Err("could not remove Telegram credential".into()),
    }
}

fn mask(text: &str) -> String {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(||regex::Regex::new(r"(?i)bearer\s+\S+|(?:api[_ -]?key|password|token|secret)\s*[:=]\s*\S+|sk-[a-z0-9_-]{8,}|\b[0-9]{6,}:[a-z0-9_-]{20,}").expect("constant credential pattern"))
        .replace_all(text,"[credential redacted]").into_owned()
}
fn bounded(text: &str, max: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

/// Whether a line is this report heading. Deliberately looser than [`heading_title`] and
/// blind to code fences: a heading missed here would send the quotes under it.
fn names_heading(line: &str, heading: &str) -> bool {
    line.trim()
        .trim_matches('#')
        .trim()
        .eq_ignore_ascii_case(heading)
}

/// Rows of the computed table a digest sends (`03 §8d`). The saved table is sorted by time, so
/// these are the longest ones; more would push the follow-ups out of the message.
const DIGEST_TIME_ROWS: usize = 5;

/// The saved report as the digest may carry it (`03 §8d`): the computed section as plain
/// lines, cut to its first rows, and no item quote. A report without those two sections comes
/// out unchanged.
/// Runs on the raw markdown, before masking, so a mask can never damage a quote's bounds.
fn digest_body(markdown: &str, daily_run_ids: &[String]) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    // Items are the last thing a report holds, and a quote broken over lines may imitate any
    // heading, so nothing after the items heading ends their section.
    let items_at = lines
        .iter()
        .position(|line| names_heading(line, REPORT_ITEMS_HEADING));
    let report = &lines[..items_at.unwrap_or(lines.len())];
    if items_at.is_none()
        && !report
            .iter()
            .any(|line| names_heading(line, REPORT_TIME_HEADING))
    {
        return markdown.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut table_rows = None;
    for (at, line) in report.iter().enumerate() {
        if names_heading(line, REPORT_TIME_HEADING) {
            table_rows = Some(0usize);
        } else if heading_title(line).is_some() {
            table_rows = None;
        }
        match table_rows.as_mut() {
            Some(rows) if line.trim_start().starts_with('|') => {
                *rows += 1;
                // The first two table lines are the column names and their separator.
                match rows.saturating_sub(2) {
                    0 => {}
                    row if row <= DIGEST_TIME_ROWS => out.push(time_line(line)),
                    row if row == DIGEST_TIME_ROWS + 1 => {
                        let rest = report[at..].iter();
                        let more = rest.take_while(|l| l.trim_start().starts_with('|')).count();
                        out.push(format!("and {more} more in the saved report"));
                    }
                    _ => {}
                }
            }
            _ => out.push(without_quoted_text(line)),
        }
    }
    if let Some(at) = items_at {
        out.push(format!("## {REPORT_ITEMS_HEADING}"));
        out.push(String::new());
        let mut left_out = 0usize;
        // After a broken line the next ones may be the inside of its quote, however well
        // formed they look, so none of them is sent.
        let mut broken = false;
        for line in &lines[at + 1..] {
            if line.trim().is_empty() {
                if out.last().is_some_and(|last| !last.is_empty()) {
                    out.push(String::new());
                }
            } else if is_removed_lines_sentence(line) || line.trim() == REPORT_NO_ITEMS {
                out.push((*line).to_string());
            } else {
                match item_without_quote(line, daily_run_ids) {
                    ItemLine::Stripped(item) if !broken => out.push(item),
                    ItemLine::Broken => {
                        broken = true;
                        left_out += 1;
                    }
                    _ => left_out += 1,
                }
            }
        }
        if left_out > 0 {
            if out.last().is_some_and(|last| !last.is_empty()) {
                out.push(String::new());
            }
            out.push(format!(
                "{left_out} {} left out of this digest because {} may hold text from the screen; see the saved report.",
                if left_out == 1 { "line was" } else { "lines were" },
                if left_out == 1 { "it" } else { "they" },
            ));
        }
    }
    out.join("\n")
}

/// Quoted text this long is taken for screen text, as in the engine's quote check (`03 §8c`).
/// A shorter one is a name or a title.
const SCREEN_QUOTE_CHARS: usize = 15;

/// A line with the text between its first and its last quotation mark left out, when that is
/// long enough to be text from the screen (`03 §8d`). One mark alone may be a quote cut short,
/// so everything after it goes, up to the line's citations.
fn without_quoted_text(line: &str) -> String {
    let Some((open, mark)) = line.char_indices().find(|(_, c)| is_quotation_mark(*c)) else {
        return line.to_string();
    };
    let start = open + mark.len_utf8();
    let end = match line.rfind(is_quotation_mark) {
        Some(close) if close > open => close,
        _ => ["[frame ", "(daily run ", "(session "]
            .iter()
            .filter_map(|citation| line[start..].find(citation))
            .min()
            .map_or(line.len(), |at| start + at),
    };
    let quoted = line[start..end].chars().filter(|c| c.is_alphanumeric());
    if quoted.count() < SCREEN_QUOTE_CHARS {
        return line.to_string();
    }
    let gap = if line[end..].starts_with(['[', '(']) {
        " "
    } else {
        ""
    };
    format!("{}\u{2026}{gap}{}", &line[..start], &line[end..])
}

/// One computed table row as `Code, main.rs: 1 h 05 min (09:12 to 11:40)`. A row of any
/// other shape keeps its cells in order, still never as a table. Quoted text is taken out of the
/// name alone, so that a single quotation mark in a title cannot take the times with it.
fn time_line(row: &str) -> String {
    let cells = table_cells(row);
    let joined = |cells: &[String]| {
        cells
            .iter()
            .filter(|cell| !cell.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let [app, window, time, first, last] = cells.as_slice() else {
        return without_quoted_text(&joined(&cells));
    };
    let name = without_quoted_text(&joined(&[app.clone(), window.clone()]));
    if first.is_empty() || last.is_empty() {
        format!("{name}: {time}")
    } else {
        format!("{name}: {time} ({first} to {last})")
    }
}

/// The cells of a Markdown table row, split on unescaped pipes only, with backslash escapes
/// undone. A cell holding only a dash means the same as an empty one.
fn table_cells(row: &str) -> Vec<String> {
    let row = row.trim();
    let mut cells = vec![String::new()];
    let mut chars = row.strip_prefix('|').unwrap_or(row).chars().peekable();
    while let Some(c) = chars.next() {
        let cell = cells.last_mut().expect("a row has a cell");
        match c {
            '\\' if chars.peek().is_some_and(char::is_ascii_punctuation) => {
                cell.extend(chars.next());
            }
            '|' => cells.push(String::new()),
            _ => cell.push(c),
        }
    }
    // The closing pipe opens no cell of its own.
    if cells.len() > 1 && cells.last().is_some_and(|cell| cell.trim().is_empty()) {
        cells.pop();
    }
    cells
        .iter()
        .map(|cell| match cell.trim() {
            "-" | "\u{2013}" | "\u{2014}" => String::new(),
            cell => cell.to_string(),
        })
        .collect()
}

/// What an item line gives the digest.
enum ItemLine {
    /// The line without its quote.
    Stripped(String),
    /// One whole item, but the text in front of the quote may hold screen text too.
    Withheld,
    /// Not one whole item, so its quote may run on into the next lines.
    Broken,
}

/// Takes the `("quote")` out of an item line (`03 §8d`: quotes are screen text and are never
/// sent). A quote may itself hold quotes, parentheses or a whole fake citation, so everything
/// from the first `("` to the last `")` goes, only citations may follow it, and the text kept
/// in front may hold no quotation mark and may not repeat the quote.
fn item_without_quote(line: &str, daily_run_ids: &[String]) -> ItemLine {
    let line = line.trim_end();
    let (Some(open), Some(close)) = (line.find("(\""), line.rfind("\")")) else {
        return ItemLine::Broken;
    };
    let Some(quoted) = line.get(open + 2..close) else {
        return ItemLine::Broken;
    };
    let head = line[..open].trim_end();
    let tail = line[close + 2..].trim();
    if !head.starts_with("- ") || !is_citation(tail, daily_run_ids) {
        return ItemLine::Broken;
    }
    if head.contains(is_quotation_mark) {
        return ItemLine::Withheld;
    }
    // Same comparison as the engine's quote check (`03 §8c`): letters and digits, any case.
    let squash = |text: &str| -> String {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let said = squash(head);
    // The real quote starts at one of the openings, so none of the candidates may be said.
    let mut candidate = Some(quoted);
    while let Some(text) = candidate {
        if said.contains(&squash(text)) {
            return ItemLine::Withheld;
        }
        candidate = text.find("(\"").map(|at| &text[at + 2..]);
    }
    ItemLine::Stripped(format!("{head} {tail}").trim_end().to_string())
}

fn is_quotation_mark(c: char) -> bool {
    matches!(
        c,
        '"' | '\u{ab}' | '\u{bb}' | '\u{201c}'..='\u{201f}' | '\u{300c}'..='\u{300f}' | '\u{ff02}'
    )
}

/// Whether the text after a quote is nothing but frame, session and daily-run citations.
/// A daily run counts only by an id this report consumed, so no other word can pass as one.
fn is_citation(text: &str, daily_run_ids: &[String]) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let mut text = text.to_string();
    for id in daily_run_ids.iter().filter(|id| !id.is_empty()) {
        text = text.replace(id.as_str(), "#");
    }
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^(?:[\s\[\](),;:.#]|(?:frames?|sessions?)\s+[0-9]+(?:\s*,\s*[0-9]+)*|(?:daily\s+)?runs?)*$",
            )
            .expect("constant citation pattern")
        })
        .is_match(&text)
}

/// `Reason: ...` for a PARTIAL digest (`03 §8d`), empty when the report states none.
fn reason_line(reasons: &[&str]) -> String {
    if reasons.is_empty() {
        String::new()
    } else {
        format!("Reason: {}\n", bounded(&mask(&reasons.join(" ")), 1_000))
    }
}

/// The daily digest (`03 §8d`). Any edit here changes what users receive; weekly rendering
/// lives in [`weekly_digest`] and must not leak into this path.
fn daily_digest(run: &ReportRun, r: &traits::SavedReport, outcome: ReportOutcome) -> String {
    let (reasons, report) = split_partial_leads(&r.markdown, outcome);
    let status = if outcome != ReportOutcome::Partial {
        "OK — sampled coverage"
    } else if only_untraced(&reasons) {
        "PARTIAL: see the reason below"
    } else {
        "PARTIAL — incomplete coverage"
    };
    let body = mask(&digest_body(report, &r.daily_run_ids));
    let shortened = bounded(&body, 10_000);
    format!(
        "ScreenSearch {}\n{}\n{}{} frames summarized; {} periods covered\n\n{}{}",
        crate::memory_files::report_label(run),
        status,
        reason_line(&reasons),
        r.frames_summarized,
        r.periods_covered,
        shortened,
        if shortened.len() < body.len() {
            "\n[Digest shortened; full report saved locally]"
        } else {
            ""
        }
    )
}

/// Local `YYYY-MM-DD` days the saved weekly report itself discloses as lacking a complete
/// saved daily (`03 §8e`). `save_weekly_execution` prepends that banner to the saved
/// markdown of a partial week only, so the digest never has to infer missing days from run
/// metadata it does not carry. Only strict dates are echoed; anything else in the sentence
/// is ignored. On a non-partial week a leading banner literal can only be model prose, so
/// nothing is parsed there and model-implied date markers never leak into the digest.
fn weekly_missing_daily_days(markdown: &str, outcome: ReportOutcome) -> Vec<String> {
    if outcome != ReportOutcome::Partial {
        return Vec::new();
    }
    let banner = markdown
        .split_once("\n\n")
        .map_or(markdown, |(head, _)| head);
    if !banner.starts_with(PARTIAL_LEAD) {
        return Vec::new();
    }
    const MARKER: &str = "the week is missing complete saved daily coverage for ";
    let Some((_, rest)) = banner.split_once(MARKER) else {
        return Vec::new();
    };
    let list = rest.split(['.', ';', '\n']).next().unwrap_or_default();
    let mut days: Vec<String> = Vec::new();
    for candidate in list.split(',') {
        let day = candidate.trim();
        if kernel::memory_schedule::parse_date(day).is_ok() && !days.iter().any(|seen| seen == day)
        {
            days.push(day.to_owned());
        }
    }
    days
}

/// The weekly Telegram digest (`03 §8e` / G6): the ISO week label, the saved run's
/// truthful status and measured coverage, the missing-daily disclosure and the reason the
/// saved report carries, the saved daily-run source IDs, then the saved synthesis (masked,
/// bounded). Pure rendering: no model call, no store read, no re-inference.
fn weekly_digest(
    run: &ReportRun,
    r: &traits::SavedReport,
    outcome: ReportOutcome,
) -> Result<String, String> {
    let label = kernel::week_label(&run.timezone, run.window_start)
        .map_err(|_| "weekly report has no valid week label".to_string())?;
    let missing = weekly_missing_daily_days(&r.markdown, outcome);
    let complete_days = r.periods_total == 7 && r.periods_covered == 7;
    let status = if outcome == ReportOutcome::Partial {
        if !complete_days || !missing.is_empty() {
            "PARTIAL — incomplete coverage"
        } else {
            "PARTIAL — saved synthesis has limitations"
        }
    } else if complete_days {
        "OK — complete saved-daily coverage"
    } else {
        "OK — saved synthesis"
    };
    // A day whose only saved daily is partial has evidence (`periods_covered`) but is
    // still named below; never count it as covered next to its own name.
    let covered = if missing.is_empty() {
        r.periods_covered
    } else {
        r.periods_covered
            .min(r.periods_total.saturating_sub(missing.len() as u32))
    };
    let mut coverage = format!("Coverage: {}/{} days covered", covered, r.periods_total);
    if !missing.is_empty() {
        coverage.push_str(&format!(
            "; missing or partial saved dailies: {}",
            missing.join(", ")
        ));
    } else if r.periods_covered < r.periods_total {
        coverage.push_str("; missing or partial saved dailies: not enumerated in saved report");
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<_> = r
        .daily_run_ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .collect();
    let sources = if ids.is_empty() {
        "Sources: no saved daily reports recorded".to_string()
    } else {
        format!(
            "Sources: {} saved daily {} — {}",
            ids.len(),
            if ids.len() == 1 { "report" } else { "reports" },
            {
                let mut text = ids
                    .iter()
                    .take(12)
                    .map(|id| {
                        let masked = mask(id);
                        let prefix = bounded(&masked, 96);
                        if prefix.len() < masked.len() {
                            format!("{prefix}…")
                        } else {
                            prefix
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if ids.len() > 12 {
                    text.push_str(&format!(
                        "; +{} more (full source list in saved report)",
                        ids.len() - 12
                    ));
                }
                text
            }
        )
    };
    let (reasons, report) = split_partial_leads(&r.markdown, outcome);
    let body = mask(&digest_body(report, &r.daily_run_ids));
    let shortened = bounded(&body, 10_000);
    let cut = shortened.encode_utf16().count() < body.encode_utf16().count();
    Ok(format!(
        "ScreenSearch {label}\n{status}\n{coverage}\n{}{sources}\n{} frames summarized\n\nHighlights\n{}{}",
        reason_line(&reasons),
        r.frames_summarized,
        shortened,
        if cut {
            "\n[Digest shortened; full report saved locally]"
        } else {
            ""
        }
    ))
}

pub fn digest_chunks(run: &ReportRun) -> Result<Vec<String>, String> {
    let outcome = run
        .outcome
        .ok_or_else(|| "report has no outcome".to_string())?;
    if !matches!(outcome, ReportOutcome::Ok | ReportOutcome::Partial) {
        return Ok(vec![]);
    }
    let r = run
        .result
        .as_ref()
        .ok_or_else(|| "report has no saved output".to_string())?;
    let text = match run.kind {
        ReportRunKind::Daily => daily_digest(run, r, outcome),
        ReportRunKind::WeeklySynthesis => weekly_digest(run, r, outcome)?,
    };
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for c in text.chars() {
        if units + c.len_utf16() > 3500 {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(c);
        units += c.len_utf16();
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    let total = chunks.len();
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| format!("[{}/{}]\n{}", i + 1, total, c))
        .collect())
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendOutcome {
    Confirmed(i64),
    Retryable { after_secs: u64 },
    Unknown,
    Permanent(String),
}

pub async fn send_chunk(token: &str, chat_id: &str, text: &str) -> SendOutcome {
    if !valid_token(token) || chat_id.trim().is_empty() || text.encode_utf16().count() > 4096 {
        return SendOutcome::Permanent("invalid credential, destination or message length".into());
    }
    let client = match reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(_) => return SendOutcome::Permanent("could not initialize Telegram transport".into()),
    };
    // Do not propagate reqwest errors: they may include the token-bearing URL.
    let response=match client.post(format!("https://api.telegram.org/bot{token}/sendMessage"))
        .json(&serde_json::json!({"chat_id":chat_id,"text":text,"link_preview_options":{"is_disabled":true}}))
        .send().await{Ok(r)=>r,Err(_)=>return SendOutcome::Unknown};
    let status = response.status().as_u16();
    let body = match response.json::<serde_json::Value>().await {
        Ok(v) => v,
        Err(_) => return SendOutcome::Unknown,
    };
    classify_response(status, &body)
}
fn classify_response(status: u16, body: &serde_json::Value) -> SendOutcome {
    if (200..300).contains(&status) && body["ok"] == true {
        return body["result"]["message_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .map(SendOutcome::Confirmed)
            .unwrap_or(SendOutcome::Unknown);
    }
    if body["ok"] == false && body["error_code"] == 429 && status == 429 {
        return SendOutcome::Retryable {
            after_secs: body["parameters"]["retry_after"].as_u64().unwrap_or(30),
        };
    }
    if body["ok"] == false && matches!(status, 400 | 401 | 403 | 404) {
        return SendOutcome::Permanent(format!(
            "Telegram rejected the request (HTTP {status}); check credential and destination"
        ));
    }
    SendOutcome::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    fn saved_run(markdown: String) -> ReportRun {
        ReportRun {
            run_id: "report-fixture".into(),
            source_id: "source-fixture".into(),
            kind: traits::ReportRunKind::Daily,
            schedule_id: None,
            revision_of: None,
            requested_range: None,
            window_start: 0,
            window_end: 86_400_000,
            timezone: "UTC".into(),
            local_date: "1970-01-01".into(),
            phase: traits::ReportRunPhase::Finished,
            outcome: Some(ReportOutcome::Partial),
            error: None,
            config_snapshot: "{}".into(),
            created_at: 0,
            updated_at: 0,
            result: Some(traits::SavedReport {
                markdown,
                model: Some("installed-fixture".into()),
                frame_ids: vec![7],
                session_ids: vec![],
                cited_frame_ids: vec![7],
                frames_sampled: 2,
                frames_summarized: 1,
                periods_total: 2,
                periods_covered: 1,
                passes: 1,
                truncated: true,
                daily_run_ids: Vec::new(),
            }),
            auto_retry: None,
        }
    }
    #[test]
    fn digest_chunks_fit_limit_with_unicode_labels_and_saved_content() {
        let text = format!(
            "Saved evidence: café 東京 😀\npassword=do-not-deliver\n{}",
            "😀é東".repeat(4000)
        );
        let run = saved_run(text.clone());
        let chunks = digest_chunks(&run).unwrap();
        assert!(chunks.len() > 1);
        for (index, chunk) in chunks.iter().enumerate() {
            assert!(chunk.encode_utf16().count() <= 4096);
            assert!(chunk.starts_with(&format!("[{}/{}]\n", index + 1, chunks.len())));
            assert!(!chunk.contains('\u{fffd}'));
            assert!(!chunk.contains("do-not-deliver"));
        }
        let digest = chunks
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();
        assert!(digest.contains("Saved evidence: café 東京 😀"));
        assert!(digest.contains("PARTIAL — incomplete coverage"));
        assert!(digest.contains("[credential redacted]"));
        assert!(digest.ends_with("[Digest shortened; full report saved locally]"));
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            text,
            "rendering must preserve the saved report"
        );
    }
    #[test]
    fn non_deliverable_outcomes_produce_no_digest() {
        for outcome in [
            ReportOutcome::NoData,
            ReportOutcome::Blocked,
            ReportOutcome::Failed,
        ] {
            let mut run = saved_run("must not be sent".into());
            run.outcome = Some(outcome);
            assert!(digest_chunks(&run).unwrap().is_empty());
        }
    }
    #[test]
    fn ambiguous_responses_never_retry() {
        assert_eq!(
            classify_response(200, &serde_json::json!({"ok":true})),
            SendOutcome::Unknown
        );
        assert_eq!(
            classify_response(502, &serde_json::json!({})),
            SendOutcome::Unknown
        );
        assert_eq!(
            classify_response(
                429,
                &serde_json::json!({"ok":false,"error_code":429,"parameters":{"retry_after":90}})
            ),
            SendOutcome::Retryable { after_secs: 90 }
        );
        assert_eq!(
            classify_response(
                200,
                &serde_json::json!({"ok":true,"result":{"message_id":123}})
            ),
            SendOutcome::Confirmed(123)
        );
    }
    #[test]
    fn supported_credentials_are_masked() {
        let text = "topic bearer abc.def token=abc password:xyz sk-123456789abcdef";
        let masked = mask(text);
        assert!(!masked.contains("abc"));
        assert!(!masked.contains("xyz"));
        assert!(!masked.contains("123456789abcdef"));
        assert!(masked.starts_with("topic"));
    }
    #[test]
    fn unicode_boundaries_preserve_scalars() {
        let text = "😀".repeat(6000);
        let short = bounded(&text, 3501);
        assert_eq!(short.encode_utf16().count(), 3500);
        assert_eq!(short.chars().count(), 1750);
    }
    #[test]
    fn digest_labels_requested_dates_without_sending() {
        let mut run = saved_run("Observed activity".into());
        run.requested_range = Some(traits::MemoryReportRange {
            start_date: "2026-10-01".into(),
            end_date: "2026-10-15".into(),
        });
        let digest = digest_chunks(&run).unwrap().join("");
        assert!(digest.contains("2026-10-01 to 2026-10-15"));
        assert!(!digest.contains("1970-01-01"));
    }

    /// A saved weekly synthesis (`03 §8e`) over Europe/Paris ISO week 2026-W42.
    fn weekly_saved_run(markdown: String) -> ReportRun {
        let mut run = saved_run(markdown);
        run.kind = traits::ReportRunKind::WeeklySynthesis;
        run.window_start = chrono::DateTime::parse_from_rfc3339("2026-10-11T22:00:00Z")
            .unwrap()
            .timestamp_millis();
        run.window_end = chrono::DateTime::parse_from_rfc3339("2026-10-18T22:00:00Z")
            .unwrap()
            .timestamp_millis();
        run.timezone = "Europe/Paris".into();
        run.local_date = "2026-10-12".into();
        run.outcome = Some(ReportOutcome::Partial);
        let result = run.result.as_mut().unwrap();
        result.periods_total = 7;
        result.periods_covered = 5;
        result.frames_summarized = 12;
        result.daily_run_ids = vec![
            "11111111-1111-4111-8111-111111111111".into(),
            "22222222-2222-4222-8222-222222222222".into(),
        ];
        run
    }

    #[test]
    fn weekly_digest_uses_saved_weekly_report() {
        let markdown = "**Partial coverage:** the week is missing complete saved daily coverage for 2026-10-15.\n\n## Saved synthesis\n\nShipped the weekly digest [frame 101]; reviewed 東京 😀 notes.";
        let run = weekly_saved_run(markdown.into());
        let digest = digest_chunks(&run).unwrap().join("");

        // The digest is rendered from the saved synthesis, never re-inferred.
        assert!(digest.contains("Saved synthesis"));
        assert!(digest.contains("Shipped the weekly digest [frame 101]"));
        assert!(digest.contains("reviewed 東京 😀 notes"));
        // Provenance comes from the saved report's own daily-run IDs.
        assert!(digest.contains("11111111-1111-4111-8111-111111111111"));
        assert!(digest.contains("22222222-2222-4222-8222-222222222222"));
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            markdown,
            "rendering must preserve the saved weekly report"
        );
    }

    #[test]
    fn weekly_digest_renders_weekly_format() {
        let markdown = "**Partial coverage:** the week is missing complete saved daily coverage for 2026-10-15.\n\n## Activity\n\nShipped the weekly digest [frame 101].";
        let run = weekly_saved_run(markdown.into());
        let chunks = digest_chunks(&run).unwrap();
        let digest = chunks
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();

        assert!(
            digest.starts_with(
                "ScreenSearch 2026-W42\nPARTIAL — incomplete coverage\nCoverage: 5/7 days covered; missing or partial saved dailies: 2026-10-15\n"
            ),
            "weekly header must carry the ISO week, truthful status, coverage and missing day: {digest}"
        );
        assert!(digest.contains(
            "Sources: 2 saved daily reports — 11111111-1111-4111-8111-111111111111, 22222222-2222-4222-8222-222222222222"
        ));
        assert!(digest.contains("12 frames summarized\n\nHighlights\n"));
        assert!(digest.contains("Shipped the weekly digest [frame 101]"));
        // A weekly run never borrows the daily local-date label.
        assert!(!digest.starts_with("ScreenSearch 2026-10-12"));

        // Complete measured coverage is stated as such, with no invented gaps.
        let mut complete = weekly_saved_run("## Activity\n\nAll seven days saved.".into());
        complete.outcome = Some(ReportOutcome::Ok);
        complete.result.as_mut().unwrap().periods_covered = 7;
        let complete_digest = digest_chunks(&complete)
            .unwrap()
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();
        assert!(complete_digest.starts_with(
            "ScreenSearch 2026-W42\nOK — complete saved-daily coverage\nCoverage: 7/7 days covered\n"
        ));
        assert!(!complete_digest.contains("missing or partial saved dailies"));
    }

    #[test]
    fn weekly_digest_never_counts_a_named_partial_day_as_covered() {
        // Seven days carry evidence, but 2026-10-15's only saved daily was partial.
        let markdown = "**Partial coverage:** the week is missing complete saved daily coverage for 2026-10-15.\n\n## Activity\n\nShipped [frame 101].";
        let mut run = weekly_saved_run(markdown.into());
        run.result.as_mut().unwrap().periods_covered = 7;
        let digest = digest_chunks(&run)
            .unwrap()
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();
        assert!(
            digest.contains(
                "Coverage: 6/7 days covered; missing or partial saved dailies: 2026-10-15\n"
            ),
            "a named incomplete day is not counted as covered: {digest}"
        );
    }

    #[test]
    fn weekly_digest_chunks_fit_telegram_limit() {
        let text = format!(
            "Week notes: café 東京 😀\npassword=weekly-secret\n{}",
            "😀é東".repeat(4000)
        );
        let run = weekly_saved_run(text.clone());
        let chunks = digest_chunks(&run).unwrap();
        assert!(chunks.len() > 1);
        for (index, chunk) in chunks.iter().enumerate() {
            assert!(chunk.encode_utf16().count() <= 4096);
            assert!(chunk.starts_with(&format!("[{}/{}]\n", index + 1, chunks.len())));
            assert!(!chunk.contains('\u{fffd}'));
            assert!(!chunk.contains("weekly-secret"));
        }
        let digest = chunks
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect::<String>();
        assert!(digest.contains("ScreenSearch 2026-W42"));
        assert!(digest.contains("Week notes: café 東京 😀"));
        assert!(digest.contains("[credential redacted]"));
        assert!(digest.ends_with("[Digest shortened; full report saved locally]"));
        assert_eq!(
            run.result.as_ref().unwrap().markdown,
            text,
            "rendering must preserve the saved weekly report"
        );
    }

    #[test]
    fn weekly_digest_partial_truncation_does_not_claim_missing_days() {
        let mut run = weekly_saved_run("Saved synthesis has bounded sampling.".into());
        let report = run.result.as_mut().unwrap();
        report.periods_covered = 7;
        report.truncated = true;
        let digest = digest_chunks(&run).unwrap().join("");
        assert!(digest.contains("PARTIAL — saved synthesis has limitations"));
        assert!(digest.contains("Coverage: 7/7 days covered"));
        assert!(!digest.contains("missing or partial saved dailies"));
    }

    #[test]
    fn weekly_digest_ignores_model_echoed_missing_day_markers() {
        let run = weekly_saved_run("**Partial coverage:** sampling was bounded.\n\nModel echo: the week is missing complete saved daily coverage for 2099-01-01.".into());
        let digest = digest_chunks(&run).unwrap().join("");
        let coverage = digest
            .lines()
            .find(|line| line.starts_with("Coverage:"))
            .unwrap();
        assert!(coverage.contains("not enumerated in saved report"));
        assert!(!coverage.contains("2099"));
    }

    #[test]
    fn weekly_digest_bounds_and_deduplicates_source_ids() {
        let mut run = weekly_saved_run("Saved synthesis stays intact.".into());
        let ids: Vec<String> = (0..100).map(|i| format!("daily-run-{i:03}")).collect();
        let report = run.result.as_mut().unwrap();
        report.daily_run_ids = ids.clone();
        report.daily_run_ids.push(ids[0].clone());
        let digest = digest_chunks(&run).unwrap().join("");
        assert!(digest.contains("Sources: 100 saved daily reports"));
        assert_eq!(digest.matches(&ids[0]).count(), 1);
        assert!(digest.contains(&ids[11]));
        assert!(!digest.contains(&ids[12]));
        assert!(digest.contains("+88 more"));
        assert!(digest.contains("Saved synthesis stays intact."));
    }

    #[test]
    fn weekly_digest_abbreviates_unusually_long_source_ids() {
        let mut run = weekly_saved_run("Saved synthesis stays intact.".into());
        let long_id = format!("daily-run-{}", "x".repeat(110));
        let report = run.result.as_mut().unwrap();
        report.daily_run_ids = vec![long_id.clone()];
        let digest = digest_chunks(&run).unwrap().join("");
        assert!(
            digest.contains(&format!("{}…", &long_id[..96])),
            "an unusually long id is visibly abbreviated"
        );
        assert!(!digest.contains(&long_id));
    }

    #[test]
    fn weekly_digest_ignores_leading_banner_on_ok_week() {
        let mut run = weekly_saved_run(
            "**Partial coverage:** the week is missing complete saved daily coverage for \
             2099-01-01.\n\n## Activity\n\nModel prose opening the report."
                .into(),
        );
        run.outcome = Some(ReportOutcome::Ok);
        let digest = digest_chunks(&run).unwrap().join("");
        // The saved synthesis is reproduced verbatim under Highlights; the invariant is
        // that the disclosure line never turns model prose into claimed missing days.
        let coverage = digest
            .lines()
            .find(|line| line.starts_with("Coverage:"))
            .unwrap();
        assert!(
            !coverage.contains("2099"),
            "an OK week must not echo model-implied missing-day markers: {coverage}"
        );
        assert!(coverage.contains("not enumerated in saved report"));
        assert!(digest.contains("OK — saved synthesis"));
    }

    #[test]
    fn daily_digest_output_is_unchanged() {
        let run = saved_run("Observed activity".into());
        assert_eq!(
            digest_chunks(&run).unwrap(),
            vec![
                "[1/1]\nScreenSearch 1970-01-01\nPARTIAL — incomplete coverage\n1 frames summarized; 1 periods covered\n\nObserved activity"
                    .to_string()
            ],
            "the daily digest format is frozen"
        );
    }

    /// A cited report (`03 §8b` Computed section, `§8c`) with invented text; `items` are the
    /// raw lines under the items heading.
    fn cited_body(items: &str) -> String {
        format!("## Estimated time on screen\n\nTime is estimated from the gaps between captures.\n\n| App | Window | Estimated time | First seen | Last seen |\n|---|---|---|---|---|\n| Code | main.rs | 1 h 05 min | 09:12 | 11:40 |\n| Browser | a \\| b \\*c\\* | 20 min | 10:00 | 10:30 |\n| Brief visits |  | 4 min |  |  |\n\n## Activity\n\n- 09:12: Fixed the parser in main.rs [frame 101]\n\n## Possible decisions and follow-ups\n\n{items}")
    }
    fn body_of(run: &ReportRun) -> String {
        digest_chunks(run)
            .unwrap()
            .iter()
            .map(|chunk| chunk.split_once('\n').unwrap().1)
            .collect()
    }

    #[test]
    fn computed_section_is_sent_as_plain_lines() {
        for run in [saved_run(cited_body("")), weekly_saved_run(cited_body(""))] {
            let digest = body_of(&run);
            assert!(digest.contains("Code, main.rs: 1 h 05 min (09:12 to 11:40)\nBrowser, a | b *c*: 20 min (10:00 to 10:30)\nBrief visits: 4 min\n"), "{digest}");
            assert!(!digest.contains("---"));
            assert!(!digest.contains("| App"));
            assert!(digest.contains("Time is estimated from the gaps between captures."));
            assert!(digest.contains("- 09:12: Fixed the parser in main.rs [frame 101]"));
        }
    }

    #[test]
    fn a_table_row_of_another_shape_is_still_not_sent_as_a_table() {
        let body = cited_body("").replace("| 20 min | 10:00 | 10:30 |", "| 20 min |");
        let digest = body_of(&saved_run(body));
        assert!(digest.contains("Browser, a | b *c*, 20 min\n"), "{digest}");
    }

    /// [`cited_body`] with `rows` table rows, `Window 1` first, and `after` behind the table.
    fn body_with_rows(rows: usize, after: &str, items: &str) -> String {
        let table: String = (1..=rows)
            .map(|n| format!("| App | Window {n} | 9 min | 09:00 | 11:00 |\n"))
            .collect();
        let body = cited_body(items);
        let (start, rest) = body.split_once("| Code |").unwrap();
        let (_, end) = rest.split_once("\n\n").unwrap();
        format!("{start}{table}{after}\n{end}")
    }

    #[test]
    fn only_the_five_longest_table_rows_are_sent() {
        let sent = |n: usize| format!("App, Window {n}: 9 min (09:00 to 11:00)\n");
        let five: String = (1..=5).map(sent).collect();
        for (rows, more) in [
            (5, ""),
            (6, "and 1 more in the saved report\n"),
            (89, "and 84 more in the saved report\n"),
        ] {
            let body = body_with_rows(rows, "", "");
            for run in [saved_run(body.clone()), weekly_saved_run(body.clone())] {
                let digest = body_of(&run);
                assert!(
                    digest.contains(&format!("\n\n{five}{more}\n## Activity")),
                    "{digest}"
                );
                assert_eq!(digest.contains("more in the saved report"), rows > 5);
            }
        }
        // The table may be the last thing in the report.
        let body = body_with_rows(6, "", "");
        let (table_only, _) = body.split_once("\n\n## Activity").unwrap();
        let digest = body_of(&saved_run(table_only.into()));
        assert!(
            digest.ends_with(&format!("{five}and 1 more in the saved report")),
            "{digest}"
        );
    }

    #[test]
    fn a_long_time_table_leaves_room_for_the_follow_ups() {
        let item = "- 10:05: Keep the old format (\"SCREEN one\") [frame 120]";
        let body = body_with_rows(400, "", item);
        for run in [saved_run(body.clone()), weekly_saved_run(body)] {
            let digest = body_of(&run);
            assert!(
                digest.ends_with("- 10:05: Keep the old format [frame 120]"),
                "{digest}"
            );
            assert!(!digest.contains("Digest shortened"));
        }
    }

    /// `03 §8e`: a week counts its short rows in one sentence behind the table. It says
    /// something else than the rows this digest leaves out, so both are sent.
    #[test]
    fn the_sentence_about_folded_rows_follows_the_rows_left_out() {
        let folded = "41 rows under 5 min are not listed; together about 38 min.";
        for (rows, before) in [
            (3, "App, Window 3: 9 min (09:00 to 11:00)"),
            (7, "and 2 more in the saved report"),
        ] {
            let body = body_with_rows(rows, &format!("\n{folded}\n"), "");
            let digest = body_of(&weekly_saved_run(body));
            assert!(
                digest.contains(&format!("{before}\n\n{folded}\n\n## Activity")),
                "{digest}"
            );
        }
    }

    /// A window title can quote the screen like any other line; the row keeps its times.
    #[test]
    fn screen_text_quoted_in_a_window_title_is_not_sent() {
        for (title, sent) in [
            (
                "Draft \"SCREEN words are secret here\"",
                "Code, Draft \"\u{2026}\": 1 h 05 min (09:12 to 11:40)\n",
            ),
            (
                "Draft \"SCREEN words are secret here",
                "Code, Draft \"\u{2026}: 1 h 05 min (09:12 to 11:40)\n",
            ),
            (
                "The \"Blue Kite\" card",
                "Code, The \"Blue Kite\" card: 1 h 05 min (09:12 to 11:40)\n",
            ),
        ] {
            let body = cited_body("").replace("main.rs |", &format!("{title} |"));
            for run in [saved_run(body.clone()), weekly_saved_run(body)] {
                let digest = body_of(&run);
                assert!(digest.contains(sent), "{digest}");
                assert!(!digest.contains("SCREEN"), "{digest}");
            }
        }
        let odd = cited_body("").replace(
            "| 20 min | 10:00 | 10:30 |",
            "| \"SCREEN words are secret here\" |",
        );
        let digest = body_of(&saved_run(odd));
        assert!(!digest.contains("SCREEN"), "{digest}");
    }

    #[test]
    fn an_empty_list_is_not_reported_as_withheld() {
        let digest = body_of(&saved_run(cited_body(REPORT_NO_ITEMS)));
        assert!(digest.contains(REPORT_NO_ITEMS));
        assert!(!digest.contains("left out of this digest"));
    }

    #[test]
    fn item_quotes_are_never_sent() {
        let items = "- 10:05: Keep the old format (\"SCREEN one\") [frame 120]\n- 2026-10-13 11:00: Ask about the release (\"SCREEN two\") [frame 121] (daily run 11111111-1111-4111-8111-111111111111)\n\n2 lines were removed because their source could not be checked.";
        for run in [
            saved_run(cited_body(items)),
            weekly_saved_run(cited_body(items)),
        ] {
            let digest = body_of(&run);
            assert!(!digest.contains("SCREEN"), "{digest}");
            assert!(digest.contains("- 10:05: Keep the old format [frame 120]\n"));
            assert!(
                digest.contains("2 lines were removed because their source could not be checked.")
            );
        }
        // The weekly item keeps the daily run id it cites.
        let digest = body_of(&weekly_saved_run(cited_body(items)));
        assert!(digest.contains("- 2026-10-13 11:00: Ask about the release [frame 121] (daily run 11111111-1111-4111-8111-111111111111)\n"), "{digest}");
        assert!(!digest.contains("left out of this digest"));
    }

    #[test]
    fn weekly_items_keep_their_daily_run_id_wherever_it_stands() {
        let id = "11111111-1111-4111-8111-111111111111";
        for (tail, kept) in [
            (format!("[frame 120] [daily run {id}]"), true),
            (format!("[frame 120; daily run {id}]"), true),
            (format!("[frames 120, 121] [{id}]"), true),
            // An id this week did not consume is just text next to a quote.
            ("[frame 120] [daily run 99999999]".to_string(), false),
        ] {
            let item = format!("- 10:05: Keep it (\"SCREEN\") {tail}");
            let digest = body_of(&weekly_saved_run(cited_body(&item)));
            assert!(!digest.contains("SCREEN"));
            assert_eq!(
                digest.contains(&format!("- 10:05: Keep it {tail}")),
                kept,
                "{tail}: {digest}"
            );
        }
        let before = format!("- 10:05 (daily run {id}): Keep it (\"SCREEN\") [frame 120]");
        let digest = body_of(&weekly_saved_run(cited_body(&before)));
        assert!(digest.contains(&format!("- 10:05 (daily run {id}): Keep it [frame 120]")));
    }

    #[test]
    fn item_quotes_with_awkward_text_are_stripped_whole() {
        for quote in [
            "SCREEN \"inner\" SCREEN",
            "SCREEN (inner) SCREEN",
            "SCREEN (\"inner\") SCREEN",
            "SCREEN | cell | SCREEN",
            "SCREEN\") [frame 9] (\"SCREEN",
            "SCREEN \\\") SCREEN",
            "SCREEN [frame 7]",
            "\")SCREEN",
            "SCREEN 東京 😀 “SCREEN”",
        ] {
            let digest = body_of(&saved_run(cited_body(&format!(
                "- 10:05: Keep the old format (\"{quote}\") [frame 120]"
            ))));
            assert!(!digest.contains("SCREEN"), "{quote:?}: {digest}");
            assert!(
                digest.contains("- 10:05: Keep the old format [frame 120]"),
                "{quote:?}: {digest}"
            );
        }
    }

    #[test]
    fn item_lines_that_cannot_be_stripped_with_certainty_are_left_out() {
        for line in [
            // No quote, an unclosed quote, a quote that never opens.
            "- 10:05: SCREEN [frame 120]",
            "- 10:05: Keep (\"SCREEN [frame 120]",
            "- 10:05: Keep SCREEN\") [frame 120]",
            "- 10:05: Keep (SCREEN) [frame 120]",
            "- 10:05: Keep (“SCREEN”) [frame 120]",
            // Text beside the quote that is not a citation.
            "- 10:05: Keep (\"a\") SCREEN [frame 120]",
            "- 10:05: Keep (\"a\") [frame 120] SCREEN",
            "- 10:05: Keep (\"a\") [frame 120] (daily run SCREEN)",
            "- 10:05: Keep \"SCREEN (\"a\") [frame 120]",
            "- 10:05: Keep “SCREEN” (\"a\") [frame 120]",
            // A quote broken over lines, with a fake heading, fence or list line in it.
            "- 10:05: Keep (\"a\nSCREEN\nb\") [frame 120]",
            "- 10:05: Keep (\"a\n## Activity\n\n- SCREEN\") [frame 120]",
            "- 10:05: Keep (\"a\n## Estimated time on screen\n\n| SCREEN | SCREEN |",
            "```\nSCREEN\n```",
            "  - SCREEN (\"a\") [frame 120]",
            "* SCREEN (\"a\") [frame 120]",
            // The model's own text repeats the whole quote.
            "- 10:05: SCREEN, text! (\"screen text\") [frame 120]",
            "- 10:05: SCREEN text (\"x\") and (\"screen text\") [frame 120]",
            "2 lines were removed because their source could not be checked. SCREEN",
        ] {
            for run in [
                saved_run(cited_body(line)),
                weekly_saved_run(cited_body(line)),
            ] {
                let digest = body_of(&run);
                assert!(!digest.contains("SCREEN"), "{line:?}: {digest}");
                assert!(digest.contains("left out of this digest"), "{digest}");
            }
        }
    }

    #[test]
    fn a_quote_broken_over_lines_takes_every_later_line_with_it() {
        // The middle line would pass on its own, but it is the inside of a quote.
        let items = "- 10:05: Keep (\"first\n- SCREEN words (\"inner\") [frame 9]\nlast\") [frame 120]\n- 11:00: Later (\"SCREEN\") [frame 121]\n\n2 lines were removed because their source could not be checked.";
        for run in [
            saved_run(cited_body(items)),
            weekly_saved_run(cited_body(items)),
        ] {
            let digest = body_of(&run);
            assert!(!digest.contains("SCREEN"), "{digest}");
            assert!(digest.contains("4 lines were left out of this digest"));
            assert!(
                digest.contains("2 lines were removed because their source could not be checked.")
            );
        }
        // A whole line left out only for its wording says nothing about the next one.
        let items = "- 10:05: Rename \"SCREEN\" (\"a\") [frame 120]\n- 10:06: SCREEN (\"screen\") [frame 120]\n- 11:00: Keep it (\"SCREEN\") [frame 121]";
        let digest = body_of(&saved_run(cited_body(items)));
        assert!(!digest.contains("SCREEN"), "{digest}");
        assert!(digest.contains("- 11:00: Keep it [frame 121]"));
        assert!(digest.contains("2 lines were left out of this digest"));
    }

    #[test]
    fn items_heading_is_recognized_whatever_precedes_or_decorates_it() {
        let item = "- 10:05: Keep (\"SCREEN\") [frame 120]";
        for body in [
            format!("## Activity\n\n```\n\n## Possible decisions and follow-ups\n\n{item}"),
            format!("## possible decisions and follow-ups ##\r\n\r\n{item}\r\n"),
            format!("  ### Possible Decisions and Follow-ups  \n{item}"),
            format!("Possible decisions and follow-ups\n{item}"),
        ] {
            let digest = body_of(&saved_run(body.clone()));
            assert!(!digest.contains("SCREEN"), "{body:?}: {digest}");
        }
    }

    #[test]
    fn credentials_in_a_quote_or_a_window_title_are_not_sent() {
        let body = cited_body("- 10:05: Rotate the key (\"password: hunter2\") [frame 120]")
            .replace("main.rs |", "api\\_key=abc123 |");
        let digest = body_of(&saved_run(body));
        assert!(!digest.contains("hunter2"));
        assert!(!digest.contains("abc123"), "{digest}");
        assert!(digest.contains("- 10:05: Rotate the key [frame 120]"));
    }

    #[test]
    fn partial_digest_names_its_reason_once() {
        const UNTRACED: &str =
            "the written part does not name any activity that can be traced to a capture";
        let banner = |cause: &str| format!("**Partial coverage:** {cause}.\n\n## Activity\n\nx");
        let digest = body_of(&saved_run(banner(UNTRACED)));
        assert!(
            digest.contains(&format!("\nReason: {UNTRACED}.\n")),
            "{digest}"
        );
        assert!(!digest.contains("incomplete coverage"), "{digest}");
        assert!(digest.contains("PARTIAL"));
        assert_eq!(digest.matches(UNTRACED).count(), 1);
        let loss = format!("the pass limit was reached; {UNTRACED}");
        let digest = body_of(&saved_run(banner(&loss)));
        assert!(digest.contains("PARTIAL — incomplete coverage\n"));
        assert!(digest.contains(&format!("Reason: {loss}.")));
        let digest = body_of(&weekly_saved_run(banner(&loss)));
        assert!(digest.contains(&format!("Reason: {loss}.")));
        // On an OK report a leading banner literal is model prose, never a reason.
        let mut ok = saved_run(banner(UNTRACED));
        ok.outcome = Some(ReportOutcome::Ok);
        assert!(!body_of(&ok).contains("Reason:"));
    }

    #[test]
    fn cited_digest_keeps_the_chunk_bounds() {
        let items = "- 10:05: Keep 東京 😀 (\"SCREEN\") [frame 120]\n".repeat(900);
        for run in [
            saved_run(cited_body(&items)),
            weekly_saved_run(cited_body(&items)),
        ] {
            let chunks = digest_chunks(&run).unwrap();
            assert!(chunks.len() > 1);
            assert!(chunks
                .iter()
                .all(|chunk| chunk.encode_utf16().count() <= 4096));
            let digest = body_of(&run);
            assert!(!digest.contains("SCREEN"));
            assert!(digest.ends_with("[Digest shortened; full report saved locally]"));
        }
    }

    #[test]
    fn screen_text_quoted_in_an_activity_line_is_not_sent() {
        for (line, sent) in [
            (
                "- 10:05: Read \"SCREEN words are secret here\" in Mail [frame 1]",
                "- 10:05: Read \"\u{2026}\" in Mail [frame 1]",
            ),
            (
                "- 10:05: Read \u{ab} SCREEN \"words\" are secret \u{bb} [frame 1] (daily run d1)",
                "- 10:05: Read \u{ab}\u{2026}\u{bb} [frame 1] (daily run d1)",
            ),
            (
                "- 10:05: Read \"SCREEN words are secret here [frame 1]",
                "- 10:05: Read \"\u{2026} [frame 1]",
            ),
            (
                "- 10:05: Tested the \"Blue Kite\" card on the user's phone [frame 1]",
                "- 10:05: Tested the \"Blue Kite\" card on the user's phone [frame 1]",
            ),
        ] {
            let body =
                format!("## Activity\n\n{line}\n\n## {REPORT_ITEMS_HEADING}\n\n{REPORT_NO_ITEMS}");
            let digest = digest_body(&body, &["d1".into()]);
            assert!(digest.contains(sent), "{digest}");
            assert!(!digest.contains("SCREEN"), "{digest}");
        }
    }
}
