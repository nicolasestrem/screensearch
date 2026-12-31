//! Notes, items and assembly of cited reports (`03 §8b` Labelled material, `§8c` body).
//! Pure: it reads model replies and decides what may be saved, it never calls a model.
//!
//! The model writes short notes per window, each naming the frame it rests on. This module
//! keeps a line only when that frame was really shown, keeps an item only when its quote
//! stands in that frame's stored text, and writes headings, clock times and references
//! itself, so none of those can be invented.

use std::collections::{HashMap, HashSet};

use traits::{REPORT_ACTIVITY_HEADING, REPORT_ITEMS_HEADING, REPORT_NO_ACTIVITY, REPORT_NO_ITEMS};

/// Most lines the item list holds (`03 §8c`).
pub(crate) const ITEMS_CAP: usize = 10;
/// Shortest quote that proves anything, in letters and digits: a shorter one ("OK", "Next")
/// stands in almost every capture.
const MIN_QUOTE_CHARS: usize = 15;
/// Longest quote a saved report shows.
const MAX_QUOTE_CHARS: usize = 200;
/// Longest model-written line kept.
const MAX_LINE_CHARS: usize = 400;
/// References shown on one bullet.
const MAX_REFERENCES: usize = 4;

/// MAP step of a cited report: notes on one window.
pub(crate) const NOTES_SYSTEM_PROMPT: &str = "You take notes on what happened in one window \
of the user's screen. Each snippet starts with its frame id, app and window title. Write 1 to \
5 activity lines that sum up the work shown, then item lines if there are any. Do not copy \
menus, buttons, tab names or lists of titles.\n\
An activity line looks like this:\n\
- [frame ID] what was worked on, with names, versions and numbers\n\
An item line looks like this, starting with DECISION, OPEN or NEXT:\n\
NEXT [frame ID] the item in your own words | \"exact quote\"\n\
ID is the number of the snippet the line comes from. The quote is 5 to 25 words copied letter \
for letter from that snippet. DECISION: something settled, by the user's own words or recorded \
as decided. A proposal, a fact or a status is not a decision. OPEN: a question still waiting \
for an answer. NEXT: something still to be done. In a chat with an AI assistant most of the \
text is written by the assistant: write 'the assistant proposed', 'the assistant reported', \
and write 'the user' only for the user's own messages. Use ONLY the snippets. No times, no \
heading, no introduction.";

/// Writes one part of the Activity section from notes.
pub(crate) const ACTIVITY_SYSTEM_PROMPT: &str = "You write the activity part of the user's \
report from notes taken window by window, in time order. Use ONLY the notes and be specific: \
names, versions, numbers. End every bullet with the [frame ID] reference of the note it rests \
on. Never invent a reference. Keep who did what as the note says it. Never write pending work \
as done. Write no clock times.";

/// Sorts candidate items. The model answers with numbers and one word; code copies the lines.
pub(crate) const SELECT_SYSTEM_PROMPT: &str = "You check candidate items for a person's \
report. The candidates come from their screen, in time order. For each number write one line: \
number, a space, one word. The word is:\n\
DECISION - the person or their team settled something: chose, approved, paused, cancelled or \
recorded a choice\n\
QUESTION - someone asked the person something and no later candidate answers it\n\
TODO - concrete work that the person still has to do, and no later candidate shows it done\n\
DROP - everything else: page instructions, buttons, sign-in steps, notifications, mail \
subjects, status or facts, work an assistant says it will do itself, work in progress or \
finished later, repeats, unreadable text\n\
Most candidates are DROP. Write only the lines, nothing else.";

/// A frame the run showed to the model: what the checks and the reference need.
#[derive(Debug, Clone)]
pub(crate) struct ShownFrame {
    pub captured_at: i64,
    /// Stored text reduced to lower-case letters and digits ([`normalize`]).
    pub text: String,
    /// Extra reference written after the frame, such as the daily run of a weekly line.
    pub source: Option<String>,
}

pub(crate) type ShownFrames = HashMap<i64, ShownFrame>;

/// What an item claims to be, in the order the list prefers when it is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ItemKind {
    Decision,
    Question,
    Todo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    pub kind: ItemKind,
    pub frame_id: i64,
    pub text: String,
    pub quote: String,
}

/// One model-written line and the shown frames it cites, never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CitedLine {
    pub frame_ids: Vec<i64>,
    pub text: String,
}

/// The usable content of one notes reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WindowNotes {
    pub lines: Vec<CitedLine>,
    pub items: Vec<Item>,
    /// Items whose frame or quote did not hold.
    pub removed: u32,
    /// Activity lines that cite no frame of their pass, or name a clock time that is not in the
    /// frame they cite. They only matter when they were to stand in the report themselves.
    pub uncited: u32,
}

/// `keep` of `list`, evenly spread and in order.
pub(crate) fn spread<T>(list: Vec<T>, keep: usize) -> Vec<T> {
    let total = list.len();
    if total <= keep {
        return list;
    }
    let wanted: HashSet<usize> = (0..keep).map(|index| index * total / keep).collect();
    list.into_iter()
        .enumerate()
        .filter(|(index, _)| wanted.contains(index))
        .map(|(_, entry)| entry)
        .collect()
}

/// The text behind a list marker (`-`, `*`, `•`, `1.`, `1)`), or `None` for any other line.
fn bullet_text(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if let Some(text) = ["- ", "* ", "• "].iter().find_map(|m| line.strip_prefix(m)) {
        return Some(text);
    }
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == line.len() {
        return None;
    }
    rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
}

/// Text reduced to what survives re-typing and line wrapping: letters and digits, lower case.
pub(crate) fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Splits a line into the frame ids it cites and its text without them. `[frame 12]`,
/// `[12]`, `[frames 12, 13]`, an echoed `[frame 12 | app: title]` and a bare `frame 12` are
/// citations; any other bracket stays text. A looser form counts only when the line has no
/// stricter one, or `frames 1 to 240` and `issue [12]` in the text would be read as sources.
fn split_citations(line: &str) -> (Vec<i64>, String) {
    let mut brackets: Vec<(usize, usize, Vec<i64>, bool)> = Vec::new();
    let mut from = 0;
    while let Some(open) = line[from..].find('[').map(|at| from + at) {
        let Some(close) = line[open..].find(']').map(|at| open + at) else {
            break;
        };
        let inner = &line[open + 1..close];
        if let Some(ids) = bracket_ids(inner) {
            let named = inner.to_ascii_lowercase().contains("frame");
            brackets.push((open, close + 1, ids, named));
        }
        from = close + 1;
    }
    let any_named = brackets.iter().any(|(.., named)| *named);
    let mut ids: Vec<i64> = Vec::new();
    let mut text = String::with_capacity(line.len());
    let mut from = 0;
    for (open, close, found, named) in brackets {
        if named || !any_named {
            text.push_str(&line[from..open]);
            ids.extend(found);
            from = close;
        }
    }
    text.push_str(&line[from..]);
    let text = if ids.is_empty() {
        take_bare_citations(&text, &mut ids)
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(*id));
    (ids, text.replace("()", " "))
}

fn bracket_ids(inner: &str) -> Option<Vec<i64>> {
    let head = inner.split('|').next().unwrap_or_default();
    let mut ids = Vec::new();
    for token in head.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        match token.to_ascii_lowercase().as_str() {
            "" | "frame" | "frames" | "and" | "&" => {}
            number => ids.push(number.parse().ok()?),
        }
    }
    (!ids.is_empty()).then_some(ids)
}

/// Collects `frame 12` written without brackets and takes it out of the text.
fn take_bare_citations(text: &str, ids: &mut Vec<i64>) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let is_frame = matches!(
            word.trim_start_matches('(').to_ascii_lowercase().as_str(),
            "frame" | "frames"
        );
        let id = words.peek().and_then(|next| {
            let digits = next.trim_end_matches([')', '.', ',', ';', ':']);
            digits.parse::<i64>().ok()
        });
        match (is_frame, id) {
            (true, Some(id)) => {
                ids.push(id);
                words.next();
            }
            _ => out.push(word),
        }
    }
    out.join(" ")
}

/// The frame ids a line cites, in any form [`split_citations`] reads.
pub(crate) fn cited_frames(line: &str) -> Vec<i64> {
    split_citations(line).0
}

/// Whether free prose cites one of `frame_ids` in any form [`split_citations`] reads.
pub(crate) fn cites_any(prose: &str, frame_ids: &[i64]) -> bool {
    let wanted: HashSet<i64> = frame_ids.iter().copied().collect();
    prose
        .lines()
        .any(|line| split_citations(line).0.iter().any(|id| wanted.contains(id)))
}

/// Takes list markers, emphasis and a repeated format name off a model line.
fn clean_line(text: &str) -> String {
    // Model and screen text cannot start a tag or fetch an image from the saved note.
    let text = text.replace("**", "").replace('<', &NOT_A_TAG.to_string());
    let mut line = text.replace("![", "[").trim().to_string();
    loop {
        let next = line
            .trim_start_matches(['-', '*', '•', '#', ':', ' ', '\t'])
            .to_string();
        let lower = next.to_ascii_lowercase();
        let next = ["activity line", "item line"]
            .iter()
            .find(|name| lower.starts_with(**name))
            .map_or(next.clone(), |name| next[name.len()..].to_string());
        if next == line {
            break;
        }
        line = next;
    }
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = without_leading_clock(&line).trim_end_matches([' ', '-', ',', ';', ':']);
    cut(line, MAX_LINE_CHARS)
}

/// At most `max` characters, with an ellipsis when something was cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

/// The kind an item line opens with and what follows. `sure`: the line has an item's quote, so
/// the word counts in any case.
fn item_kind(text: &str, sure: bool) -> Option<(ItemKind, &str)> {
    let text = text.trim_start_matches(['[', '(']);
    let end = text
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (word, rest) = text.split_at(end);
    let kind = match word.to_ascii_uppercase().as_str() {
        "DECISION" => ItemKind::Decision,
        "OPEN" | "QUESTION" => ItemKind::Question,
        "NEXT" | "TODO" => ItemKind::Todo,
        _ => return None,
    };
    // "Next, the user opened..." is an activity line.
    let shouted = word.chars().all(|c| c.is_ascii_uppercase());
    (sure || shouted || rest.starts_with([':', ']', ')']))
        .then(|| (kind, rest.trim_start_matches([':', '-', ' ', ']', ')'])))
}

/// An item line taken apart: the model's words, the quote it gives as proof, and what follows.
/// The quote comes off first, so that nothing inside it is read as a citation or a bar.
#[derive(Clone, Copy)]
struct Quoted<'a> {
    head: &'a str,
    quote: &'a str,
    tail: &'a str,
}

/// The first bar outside brackets that `accept` takes, given the text behind it.
fn bar(line: &str, accept: impl Fn(&str) -> bool) -> Option<usize> {
    line.match_indices('|').map(|(at, _)| at).find(|&at| {
        let head = &line[..at];
        head.matches('[').count() == head.matches(']').count() && accept(&line[at + 1..])
    })
}

/// `words | "quote"`. Such a line is never activity, whatever it opens with: its quote is
/// screen text that nothing has checked yet (`03 §8d`).
fn marked_quote(line: &str) -> Option<Quoted<'_>> {
    let at = bar(line, |rest| rest.trim_start().starts_with(QUOTE_MARKS))?;
    let rest = line[at + 1..].trim_start();
    let quote = &rest[rest.chars().next()?.len_utf8()..];
    let (quote, tail) = match quote.rfind(QUOTE_MARKS) {
        Some(end) => {
            let mark = quote[end..].chars().next()?.len_utf8();
            (&quote[..end], &quote[end + mark..])
        }
        None => (quote, ""),
    };
    Some(Quoted {
        head: &line[..at],
        quote,
        tail,
    })
}

/// `words | quote` without quotation marks, or words that end in a quoted part. Only for a line
/// that opens with an item kind.
fn plain_quote(line: &str) -> Option<Quoted<'_>> {
    let (body, tail) = match line.trim_end().strip_suffix(']').map(|_| line.rfind('[')) {
        Some(Some(open)) if !split_citations(&line[open..]).0.is_empty() => line.split_at(open),
        _ => (line, ""),
    };
    if let Some(at) = bar(body, |_| true) {
        return Some(Quoted {
            head: &body[..at],
            quote: &body[at + 1..],
            tail,
        });
    }
    let quoted = body.trim_end().strip_suffix(QUOTE_MARKS)?;
    let open = quoted.rfind(QUOTE_MARKS)?;
    let mark = quoted[open..].chars().next()?.len_utf8();
    Some(Quoted {
        head: &quoted[..open],
        quote: &quoted[open + mark..],
        tail,
    })
}

/// The clock times a line names (`9:15`, `17h48`, `3 pm`), as [`normalize`] writes them.
fn clock_times(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let digits = |from: usize| {
        let run = chars[from..].iter().take_while(|c| c.is_ascii_digit());
        run.count()
    };
    let mut times = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let hour = digits(at);
        if hour == 0 {
            at += 1;
            continue;
        }
        let mut end = at + hour;
        if hour <= 2 {
            let next = chars.get(end).copied().unwrap_or(' ');
            let word: String = chars[end..]
                .iter()
                .skip_while(|c| **c == ' ')
                .take_while(|c| c.is_alphabetic() || **c == '.')
                .filter(|c| **c != '.')
                .flat_map(|c| c.to_lowercase())
                .collect();
            if matches!(next, ':' | 'h' | 'H') && digits(end + 1) == 2 {
                end += 3;
                times.push(normalize(&chars[at..end].iter().collect::<String>()));
            } else if word == "am" || word == "pm" {
                let hour: String = chars[at..end].iter().collect();
                times.push(format!("{hour}{word}"));
            }
        }
        at = end;
    }
    times
}

/// Whether every clock time in `text` stands in one of the cited frames. The model does not
/// know when something happened (`03 §8b`); code writes that in front of the line.
fn clocks_hold(text: &str, frame_ids: &[i64], shown: &ShownFrames) -> bool {
    clock_times(text).iter().all(|time| {
        frame_ids
            .iter()
            .filter_map(|id| shown.get(id))
            .any(|frame| frame.text.contains(time))
    })
}

/// Takes a clock time off the start of a line, where code writes the real one.
fn without_leading_clock(line: &str) -> &str {
    let head: String = line
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, ':' | 'h'))
        .collect();
    let head = head.trim_end_matches(':');
    if clock_times(head).len() == 1 && head.len() <= 5 {
        line[head.len()..].trim_start_matches([' ', '-', '\u{2013}', ':', ',', ']', ')'])
    } else {
        line
    }
}

/// Stands in for `<`, so that screen text cannot put HTML into a saved note.
const NOT_A_TAG: char = '\u{2039}';
const QUOTE_MARKS: [char; 5] = ['"', '\u{201c}', '\u{201d}', '\u{ab}', '\u{bb}'];

/// Reads one notes reply. `batch` holds the frames of that pass: a line may only cite what
/// its own pass was shown, so an id seen elsewhere proves nothing.
pub(crate) fn parse_notes(reply: &str, batch: &[i64], shown: &ShownFrames) -> WindowNotes {
    let mut notes = WindowNotes::default();
    let of_batch =
        |ids: Vec<i64>| -> Vec<i64> { ids.into_iter().filter(|id| batch.contains(id)).collect() };
    for raw in reply.lines().filter(|line| !line.trim().is_empty()) {
        let bullet = bullet_text(raw);
        let line = bullet.unwrap_or(raw);
        let marked = marked_quote(line);
        let (ids, text) = split_citations(line);
        let (ids, text) = (of_batch(ids), clean_line(&text));
        if marked.is_some() || item_kind(&text, false).is_some() {
            let item = marked.or_else(|| plain_quote(line)).and_then(|quoted| {
                let (mut ids, words) = split_citations(quoted.head);
                ids.extend(split_citations(quoted.tail).0);
                let words = clean_line(&words);
                let (kind, words) = item_kind(&words, true)?;
                checked_item(kind, words, quoted.quote, &of_batch(ids), shown)
            });
            match item {
                Some(item) => notes.items.push(item),
                None => notes.removed += 1,
            }
        } else if !ids.is_empty()
            && text.chars().any(char::is_alphanumeric)
            && clocks_hold(&text, &ids, shown)
        {
            notes.lines.push(CitedLine {
                frame_ids: ids,
                text,
            });
        } else if bullet.is_some() {
            notes.uncited += 1;
        }
    }
    notes
}

fn checked_item(
    kind: ItemKind,
    text: &str,
    quote: &str,
    ids: &[i64],
    shown: &ShownFrames,
) -> Option<Item> {
    let needle = normalize(quote);
    if needle.chars().count() < MIN_QUOTE_CHARS {
        return None;
    }
    let frame_id = *ids.iter().find(|id| {
        shown
            .get(id)
            .is_some_and(|frame| frame.text.contains(&needle))
    })?;
    let text = clean_line(text);
    (!text.is_empty() && clocks_hold(&text, &[frame_id], shown)).then(|| Item {
        kind,
        frame_id,
        text,
        quote: display_quote(quote),
    })
}

/// The quote as a saved report shows it. Double quotes and brackets are replaced so the
/// quote cannot end early, imitate a reference or become a link: the Telegram digest relies
/// on finding exactly where it ends (`03 §8d`).
fn display_quote(quote: &str) -> String {
    let flat = quote
        .chars()
        .map(|c| match c {
            '[' => '(',
            ']' => ')',
            '<' => NOT_A_TAG,
            c if QUOTE_MARKS.contains(&c) => '\'',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cut(&flat, MAX_QUOTE_CHARS)
}

/// Reads one activity reply: the bullets that hold, and how many did not. `given` holds the
/// frames the notes of that pass cite: only those can be behind a bullet.
pub(crate) fn parse_activity(
    reply: &str,
    given: &HashSet<i64>,
    shown: &ShownFrames,
) -> (Vec<CitedLine>, u32) {
    let mut lines = Vec::new();
    let mut removed = 0;
    for raw in reply.lines() {
        let Some(bullet) = bullet_text(raw) else {
            continue;
        };
        let (ids, text) = split_citations(bullet);
        // Only the references the saved line shows count: a window or a day behind a later one
        // would pass as told and get no note of its own.
        let frame_ids: Vec<i64> = ids
            .into_iter()
            .filter(|id| given.contains(id))
            .take(MAX_REFERENCES)
            .collect();
        let text = clean_line(&text);
        if frame_ids.is_empty()
            || !text.chars().any(char::is_alphanumeric)
            || marked_quote(bullet).is_some()
            || !clocks_hold(&text, &frame_ids, shown)
        {
            removed += 1;
        } else {
            lines.push(CitedLine { frame_ids, text });
        }
    }
    (lines, removed)
}

/// Drops items whose quote was already given, keeping the first.
pub(crate) fn dedupe_items(items: Vec<Item>) -> Vec<Item> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(normalize(&item.quote)))
        .collect()
}

/// The numbered candidate list a selection pass reads.
pub(crate) fn candidate_list(items: &[Item]) -> String {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| format!("{}. {} (\"{}\")", index + 1, item.text, item.quote))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Applies a selection reply. A candidate the reply does not mention is dropped; a reply
/// that classifies nothing at all is unusable, and the notes' own kinds are kept.
pub(crate) fn select_items(items: Vec<Item>, reply: Option<&str>) -> Vec<Item> {
    let verdicts: HashMap<usize, Option<ItemKind>> = reply
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches(|c: char| !c.is_ascii_digit());
            let end = line.find(|c: char| !c.is_ascii_digit())?;
            let number: usize = line[..end].parse().ok()?;
            let word = line[end..].trim_start_matches(|c: char| !c.is_ascii_alphabetic());
            let word = word.split(|c: char| !c.is_ascii_alphabetic()).next()?;
            let verdict = match word.to_ascii_uppercase().as_str() {
                "DECISION" => Some(ItemKind::Decision),
                "QUESTION" => Some(ItemKind::Question),
                "TODO" => Some(ItemKind::Todo),
                "DROP" => None,
                _ => return None,
            };
            (1..=items.len())
                .contains(&number)
                .then_some((number, verdict))
        })
        .collect();
    let mut kept: Vec<Item> = if verdicts.is_empty() {
        items
    } else {
        items
            .into_iter()
            .enumerate()
            .filter_map(|(index, mut item)| {
                item.kind = (*verdicts.get(&(index + 1))?)?;
                Some(item)
            })
            .collect()
    };
    // A full list takes the kinds in order; the kind that no longer fits is thinned evenly, so
    // a long window does not list its first days only.
    let mut list: Vec<Item> = Vec::new();
    for kind in [ItemKind::Decision, ItemKind::Question, ItemKind::Todo] {
        let (of_kind, rest) = kept.into_iter().partition(|item: &Item| item.kind == kind);
        list.extend(spread(of_kind, ITEMS_CAP - list.len()));
        kept = rest;
    }
    list
}

/// The references of a line: its frames, then the sources those frames belong to.
fn references(frame_ids: &[i64], shown: &ShownFrames) -> String {
    let mut out = String::new();
    for id in frame_ids {
        out.push_str(&format!(" [frame {id}]"));
    }
    let mut sources: Vec<&str> = Vec::new();
    for id in frame_ids {
        if let Some(source) = shown.get(id).and_then(|frame| frame.source.as_deref()) {
            if !sources.contains(&source) {
                sources.push(source);
                out.push_str(&format!(" ({source})"));
            }
        }
    }
    out
}

fn first_seen(frame_ids: &[i64], shown: &ShownFrames) -> i64 {
    frame_ids
        .iter()
        .filter_map(|id| shown.get(id))
        .map(|frame| frame.captured_at)
        .min()
        .unwrap_or_default()
}

/// Activity lines with the time they sort by. `clock` renders a capture time.
pub(crate) fn activity_bullets(
    lines: Vec<CitedLine>,
    shown: &ShownFrames,
    clock: impl Fn(i64) -> String,
) -> Vec<(i64, String)> {
    let mut bullets: Vec<(i64, String)> = lines
        .iter()
        .map(|line| {
            // The time and the sources come from the frames the line shows.
            let frame_ids = &line.frame_ids[..line.frame_ids.len().min(MAX_REFERENCES)];
            let at = first_seen(frame_ids, shown);
            let references = references(frame_ids, shown);
            (at, format!("{}: {}{references}", clock(at), line.text))
        })
        .collect();
    bullets.sort_by_key(|(at, _)| *at);
    bullets
}

/// Item lines in time order, each with its quote.
pub(crate) fn item_bullets(
    mut items: Vec<Item>,
    shown: &ShownFrames,
    clock: impl Fn(i64) -> String,
) -> Vec<String> {
    items.sort_by_key(|item| first_seen(&[item.frame_id], shown));
    items
        .iter()
        .map(|item| {
            format!(
                "{}: {} (\"{}\"){}",
                clock(first_seen(&[item.frame_id], shown)),
                item.text,
                item.quote,
                references(&[item.frame_id], shown)
            )
        })
        .collect()
}

/// The report body (`03 §8c`). Code writes every heading, so they never vary.
pub(crate) fn assemble(
    time_section: &str,
    activity: &[String],
    items: &[String],
    removed: u32,
) -> String {
    let list = |bullets: &[String], none: &str| {
        if bullets.is_empty() {
            none.to_string()
        } else {
            let lines: Vec<String> = bullets.iter().map(|line| format!("- {line}")).collect();
            lines.join("\n")
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if !time_section.is_empty() {
        parts.push(time_section.to_string());
    }
    parts.push(format!("## {REPORT_ACTIVITY_HEADING}"));
    parts.push(list(activity, REPORT_NO_ACTIVITY));
    parts.push(format!("## {REPORT_ITEMS_HEADING}"));
    parts.push(list(items, REPORT_NO_ITEMS));
    match removed {
        0 => {}
        1 => parts.push("1 line was removed because its source could not be checked.".to_string()),
        n => parts.push(format!(
            "{n} lines were removed because their source could not be checked."
        )),
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(rows: &[(i64, i64, &str)]) -> ShownFrames {
        rows.iter()
            .map(|(id, at, text)| {
                (
                    *id,
                    ShownFrame {
                        captured_at: *at,
                        text: normalize(text),
                        source: None,
                    },
                )
            })
            .collect()
    }

    fn cited(ids: &[i64], text: &str) -> CitedLine {
        CitedLine {
            frame_ids: ids.to_vec(),
            text: text.into(),
        }
    }

    /// [`parse_activity`] over notes that cite every shown frame.
    fn activity(reply: &str, shown: &ShownFrames) -> (Vec<CitedLine>, u32) {
        parse_activity(reply, &shown.keys().copied().collect(), shown)
    }

    const MINUTES: fn(i64) -> String = |ms| format!("{:02}:{:02}", ms / 3600, ms % 3600 / 60);

    #[test]
    fn every_citation_form_the_model_uses_is_read() {
        for (line, ids, text) in [
            ("[frame 12] built it", vec![12], "built it"),
            ("[12] built it", vec![12], "built it"),
            (
                "built it [frames 12, 13 and 14]",
                vec![12, 13, 14],
                "built it",
            ),
            ("[frame 12 | Code: main.rs] built it", vec![12], "built it"),
            ("built it (frame 12).", vec![12], "built it"),
            ("built it [draft] now", vec![], "built it [draft] now"),
            ("built [frame 12] and [frame 12]", vec![12], "built and"),
            ("an open [bracket", vec![], "an open [bracket"),
        ] {
            let (found, rest) = split_citations(line);
            assert_eq!(found, ids, "{line}");
            assert_eq!(clean_line(&rest), text, "{line}");
        }
    }

    #[test]
    fn a_note_citing_a_frame_its_pass_was_not_shown_is_dropped() {
        let shown = shown(&[(1, 0, "alpha"), (2, 0, "beta")]);
        let notes = parse_notes(
            "- [frame 1] kept\n- [frame 2] other window\n- none",
            &[1],
            &shown,
        );
        assert_eq!(notes.lines, vec![cited(&[1], "kept")]);
        assert_eq!(notes.removed, 0);
    }

    #[test]
    fn an_item_is_kept_only_when_its_quote_stands_in_its_frame() {
        let shown = shown(&[
            (1, 0, "We will KEEP the old\nformat, for now."),
            (2, 0, "Something else entirely on this one"),
        ]);
        let reply =
            "DECISION [frame 1] Keep the old format | \"we will keep the old format for now\"\n\
             NEXT [frame 2] Keep the old format | \"we will keep the old format for now\"\n\
             OPEN [frame 1] Too short | \"format\"\n\
             NEXT [frame 1] No quote at all\n\
             NEXT [frame 9] Unknown frame | \"we will keep the old format for now\"";
        let notes = parse_notes(reply, &[1, 2], &shown);
        assert_eq!(
            notes.items,
            vec![Item {
                kind: ItemKind::Decision,
                frame_id: 1,
                text: "Keep the old format".into(),
                quote: "we will keep the old format for now".into(),
            }]
        );
        assert_eq!(notes.removed, 4);
    }

    #[test]
    fn a_repeated_format_name_does_not_hide_a_line() {
        let shown = shown(&[(1, 0, "ship the release on friday morning")]);
        let notes = parse_notes(
            "Activity line: - [1] prepared the release\n\
             - **NEXT** [1] Ship it \u{201c}ship the release on Friday\u{201d}\n\
             Next, [1] the user opened the notes",
            &[1],
            &shown,
        );
        assert_eq!(notes.lines.len(), 2);
        assert_eq!(notes.lines[0].text, "prepared the release");
        assert_eq!(notes.items[0].quote, "ship the release on Friday");
    }

    #[test]
    fn a_quote_cannot_end_early_or_imitate_a_reference() {
        assert_eq!(
            display_quote("he said \"stop\") [frame 9](http://x)\n now"),
            "he said 'stop') (frame 9)(http://x) now"
        );
        assert_eq!(display_quote(&"é".repeat(500)).chars().count(), 200);
    }

    #[test]
    fn uncited_activity_bullets_are_removed_and_counted() {
        let shown = shown(&[(1, 0, "a"), (2, 0, "b")]);
        let (lines, removed) = activity(
            "Here is the report:\n- Worked on A [frame 1] [frame 77]\n* Invented\n- Bad [frame 9]\n• Worked on B [2]",
            &shown,
        );
        assert_eq!(
            lines,
            vec![cited(&[1], "Worked on A"), cited(&[2], "Worked on B")]
        );
        assert_eq!(removed, 2);
    }

    fn candidate(kind: ItemKind, id: i64) -> Item {
        Item {
            kind,
            frame_id: id,
            text: format!("item {id}"),
            quote: format!("quoted words number {id}"),
        }
    }

    #[test]
    fn selection_keeps_what_the_reply_names_and_caps_the_list() {
        let items: Vec<Item> = (1..=4).map(|id| candidate(ItemKind::Todo, id)).collect();
        let kept = select_items(
            items,
            Some("1 DROP\n2. TODO\n3 - DECISION\n99 TODO\nnonsense"),
        );
        let got: Vec<_> = kept.iter().map(|item| (item.frame_id, item.kind)).collect();
        assert_eq!(got, vec![(3, ItemKind::Decision), (2, ItemKind::Todo)]);

        let many: Vec<Item> = (1..=30).map(|id| candidate(ItemKind::Todo, id)).collect();
        assert_eq!(select_items(many, None).len(), ITEMS_CAP);
    }

    #[test]
    fn an_unusable_selection_keeps_decisions_first() {
        let mut items: Vec<Item> = (1..=12).map(|id| candidate(ItemKind::Todo, id)).collect();
        items.push(candidate(ItemKind::Decision, 13));
        let kept = select_items(items, Some("I cannot do that."));
        assert_eq!(kept.len(), ITEMS_CAP);
        assert_eq!(kept[0].frame_id, 13);
    }

    #[test]
    fn a_selection_that_drops_everything_leaves_an_empty_list() {
        let items = vec![candidate(ItemKind::Todo, 1)];
        assert!(select_items(items, Some("1 DROP")).is_empty());
    }

    #[test]
    fn repeated_quotes_give_one_item() {
        let mut twice = vec![candidate(ItemKind::Todo, 1), candidate(ItemKind::Todo, 1)];
        twice[1].text = "said again".into();
        assert_eq!(dedupe_items(twice).len(), 1);
    }

    #[test]
    fn code_writes_times_order_references_and_headings() {
        let mut shown = shown(&[(1, 36_000, "a"), (2, 32_400, "b")]);
        shown.get_mut(&2).unwrap().source = Some("daily run abc".into());
        let activity = activity_bullets(
            vec![cited(&[1], "later"), cited(&[2, 1], "earlier")],
            &shown,
            MINUTES,
        );
        let activity: Vec<String> = activity.into_iter().map(|(_, bullet)| bullet).collect();
        assert_eq!(
            activity,
            vec![
                "09:00: earlier [frame 2] [frame 1] (daily run abc)",
                "10:00: later [frame 1]"
            ]
        );
        let items = item_bullets(vec![candidate(ItemKind::Todo, 1)], &shown, MINUTES);
        let body = assemble("## Time\n\ntable", &activity, &items, 2);
        assert_eq!(
            body,
            "## Time\n\ntable\n\n## Activity\n\n\
             - 09:00: earlier [frame 2] [frame 1] (daily run abc)\n- 10:00: later [frame 1]\n\n\
             ## Possible decisions and follow-ups\n\n\
             - 10:00: item 1 (\"quoted words number 1\") [frame 1]\n\n\
             2 lines were removed because their source could not be checked."
        );
    }

    #[test]
    fn an_empty_report_says_so_under_both_headings() {
        let body = assemble("", &[], &[], 1);
        assert!(body.starts_with("## Activity\n\nThe model wrote no activity"));
        assert!(body.contains("None found in the captured text."));
        assert!(body.ends_with("1 line was removed because its source could not be checked."));
    }

    #[test]
    fn numbered_bullets_and_verdicts_in_any_case_are_read() {
        let shown = shown(&[(2, 0, "alpha")]);
        let (lines, removed) = activity("1. built it [frame 2]\n2) no source\n3 plain", &shown);
        assert_eq!(lines, vec![cited(&[2], "built it")]);
        assert_eq!(removed, 1);

        let items = ["a", "b"].map(|text| Item {
            kind: ItemKind::Decision,
            frame_id: 2,
            text: text.into(),
            quote: text.into(),
        });
        let kept = select_items(items.to_vec(), Some("1 Todo\n2 decision"));
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].text, "b");
    }

    #[test]
    fn a_full_list_covers_the_whole_window() {
        let items: Vec<Item> = (0..30)
            .map(|id| Item {
                kind: ItemKind::Todo,
                frame_id: id,
                text: "do it".into(),
                quote: format!("quote {id}"),
            })
            .collect();
        let kept = select_items(items, None);
        assert_eq!(kept.len(), ITEMS_CAP);
        assert!(kept.last().unwrap().frame_id >= 25);
    }

    /// Any shape of an item line goes through the quote check, or its quote would reach the
    /// Activity section, and Telegram, unchecked.
    #[test]
    fn an_item_line_in_another_shape_is_never_activity() {
        let shown = shown(&[(1, 0, "We will ship the release on Friday")]);
        for (line, kept) in [
            (
                "Decision [frame 1] Ship | \"ship the release on Friday\"",
                1,
            ),
            (
                "Decision [frame 1] Cancel | \"cancel the release on Friday\"",
                0,
            ),
            (
                "[DECISION] [frame 1] Cancel | \"cancel the release on Friday\"",
                0,
            ),
            (
                "- **Next:** [frame 1] Cancel \"cancel the release on Friday\"",
                0,
            ),
            (
                "- [frame 1] Follow up | \u{201c}cancel the release on Friday\u{201d}",
                0,
            ),
        ] {
            let notes = parse_notes(line, &[1], &shown);
            assert_eq!(notes.lines, vec![], "{line}");
            assert_eq!(
                (notes.items.len(), notes.removed),
                (kept, 1 - kept as u32),
                "{line}"
            );
        }
        let (lines, removed) = activity("- Cancel | \"cancel the release\" [frame 1]", &shown);
        assert_eq!((lines, removed), (vec![], 1));
        let notes = parse_notes("- [frame 1] Next, the user opened \"Plan\"", &[1], &shown);
        assert_eq!(notes.lines.len(), 1, "an activity line may start with Next");
    }

    #[test]
    fn a_clock_time_is_kept_only_when_the_capture_shows_it() {
        let shown = shown(&[(1, 0, "Meeting moved to 14:30, call at 3 PM")]);
        for (line, expected) in [
            ("- 09:15 [frame 1] reviewed it", Some("reviewed it")),
            ("- 09:15: reviewed it [frame 1]", Some("reviewed it")),
            ("- moved to 14:30 [frame 1]", Some("moved to 14:30")),
            ("- call at 3 pm [frame 1]", Some("call at 3 pm")),
            ("- At 14:32 fixed the parser [frame 1]", None),
            ("- worked until 5 p.m. [frame 1]", None),
            ("- since 17h48 [frame 1]", None),
            (
                "- 3 passes, 16 files, v1:2 [frame 1]",
                Some("3 passes, 16 files, v1:2"),
            ),
        ] {
            let (lines, _) = activity(line, &shown);
            assert_eq!(lines.first().map(|l| l.text.as_str()), expected, "{line}");
            let notes = parse_notes(line, &[1], &shown);
            assert_eq!(
                notes.lines.first().map(|l| l.text.as_str()),
                expected,
                "{line}"
            );
        }
    }

    #[test]
    fn the_time_of_a_line_comes_from_a_frame_it_shows() {
        let rows: Vec<(i64, i64, &str)> = (1..=5).map(|id| (id, 3600 * (6 - id), "x")).collect();
        let bullets = activity_bullets(
            vec![cited(&[1, 2, 3, 4, 5], "work")],
            &shown(&rows),
            MINUTES,
        );
        assert_eq!(
            bullets[0].1,
            "02:00: work [frame 1] [frame 2] [frame 3] [frame 4]"
        );
    }

    #[test]
    fn a_quote_is_taken_off_before_anything_in_it_is_read() {
        let text = "Fix issue [12] before the release on Friday. Export frame 60 of the \
                    animation before Friday. Invoice 42 | due on Friday 3 October 2026. \
                    replace <img src=\"https://example.test/a.png\"> before release";
        let shown = shown(&[(1, 0, text)]);
        for (line, words, quote) in [
            (
                "NEXT [frame 1] Fix it | \"Fix issue [12] before the release on Friday\"",
                "Fix it",
                "Fix issue (12) before the release on Friday",
            ),
            (
                "NEXT Export | \"Export frame 60 of the animation before Friday\" [frame 1]",
                "Export",
                "Export frame 60 of the animation before Friday",
            ),
            (
                "NEXT [frame 1] Pay it | \"Invoice 42 | due on Friday 3 October 2026\"",
                "Pay it",
                "Invoice 42 | due on Friday 3 October 2026",
            ),
            (
                "NEXT [frame 1] Pay it | Invoice 42 | due on Friday 3 October 2026",
                "Pay it",
                "Invoice 42 | due on Friday 3 October 2026",
            ),
            (
                "NEXT [frame 1 | Shop: Cart] Replace it | \"replace <img src=\"https://example.test/a.png\"> before release\"",
                "Replace it",
                "replace \u{2039}img src='https://example.test/a.png'> before release",
            ),
        ] {
            let notes = parse_notes(line, &[1], &shown);
            assert_eq!(notes.removed, 0, "{line}");
            assert_eq!(notes.items[0].text, words, "{line}");
            assert_eq!(notes.items[0].quote, quote, "{line}");
        }
    }

    #[test]
    fn numbers_in_the_text_are_not_sources_of_a_cited_line() {
        let shown = shown(&[(120, 0, "a"), (12, 0, "b"), (5001, 9, "c")]);
        for (line, text) in [
            (
                "- Rendered frames 120 to 240 [frame 5001]",
                "Rendered frames 120 to 240",
            ),
            ("- Closed issue [12] [frame 5001]", "Closed issue [12]"),
        ] {
            assert_eq!(activity(line, &shown).0, vec![cited(&[5001], text)]);
        }
    }

    #[test]
    fn model_text_cannot_start_a_tag_or_load_an_image() {
        let shown = shown(&[(1, 0, "a")]);
        let line = "- saw <img src=x> and ![pic](https://example.test/a.png) [frame 1]";
        let (lines, _) = activity(line, &shown);
        assert_eq!(
            lines[0].text,
            "saw \u{2039}img src=x> and [pic](https://example.test/a.png)"
        );
    }

    #[test]
    fn only_frames_of_the_pass_can_be_behind_a_bullet() {
        let shown = shown(&[(1, 0, "a"), (2, 0, "b")]);
        let (lines, removed) = parse_activity(
            "- mine [frame 1] [frame 2]\n- other part [frame 2]",
            &HashSet::from([1]),
            &shown,
        );
        assert_eq!(lines, vec![cited(&[1], "mine")]);
        assert_eq!(removed, 1);
    }

    #[test]
    fn a_quote_needs_fifteen_letters_or_digits() {
        let shown = shown(&[(1, 0, "abcdefghijklmno and more")]);
        let items = |quote: &str| {
            parse_notes(
                &format!("DECISION [frame 1] Do it | \"{quote}\""),
                &[1],
                &shown,
            )
            .items
            .len()
        };
        assert_eq!(
            (
                items("a b c d e f g h i j k l m n"),
                items("a b c d e f g h i j k l m n o")
            ),
            (0, 1)
        );
    }

    #[test]
    fn a_saved_item_holds_the_safe_quote_and_a_checked_time() {
        let shown = shown(&[(1, 0, "he said \"ship it on Friday\") [frame 9] now")]);
        let notes = parse_notes("DECISION [frame 1] Ship *it* | \"he said \"ship it on Friday\") [frame 9] now\"\nNEXT [frame 1] Call at 14:32 | \"ship it on Friday\"", &[1], &shown);
        assert_eq!(notes.items.len(), 1);
        assert_eq!(
            notes.items[0].quote,
            "he said 'ship it on Friday') (frame 9) now"
        );
        assert_eq!(notes.removed, 1, "a clock the capture does not show");
        let line = &item_bullets(notes.items, &shown, MINUTES)[0];
        assert_eq!(line.matches('"').count(), 2, "{line}");
        assert!(line.ends_with("\") [frame 1]"), "{line}");
    }

    /// The words of a quote without a bar stay, as the model may quote the screen in activity;
    /// the digest takes them out (`03 §8d`), so the line must keep its quotation marks.
    #[test]
    fn an_activity_line_keeps_the_marks_around_quoted_text() {
        let shown = shown(&[(1, 0, "SCREEN words are secret here")]);
        let line = "- [frame 1] Read a message: \"SCREEN words are secret here\"";
        let read = parse_notes(line, &[1], &shown).lines;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].text.matches('"').count(), 2, "{}", read[0].text);
        let written = activity(line, &shown).0;
        assert_eq!(written[0].text.matches('"').count(), 2);
    }
}
