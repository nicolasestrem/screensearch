//! Notes, items and assembly of cited reports (`03 §8b` Labelled material, `§8c` body).
//! Pure: it reads model replies and decides what may be saved, it never calls a model.
//!
//! The model writes short notes per window, each naming the frame it rests on. This module
//! keeps a line only when that frame was really shown, keeps an item only when its quote
//! stands in that frame's stored text, and writes headings, clock times and references
//! itself, so none of those can be invented.

use std::collections::{HashMap, HashSet};

use traits::{REPORT_ACTIVITY_HEADING, REPORT_ITEMS_HEADING, REPORT_NO_ITEMS};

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
    /// Activity lines that cite no frame of their pass. They only matter when a window has no
    /// other line.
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
/// citations; any other bracket stays text.
fn split_citations(line: &str) -> (Vec<i64>, String) {
    let mut ids: Vec<i64> = Vec::new();
    let mut text = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let Some(len) = rest[open..].find(']') else {
            break;
        };
        let inner = &rest[open + 1..open + len];
        match bracket_ids(inner) {
            Some(found) => {
                text.push_str(&rest[..open]);
                ids.extend(found);
            }
            None => text.push_str(&rest[..=open + len]),
        }
        rest = &rest[open + len + 1..];
    }
    text.push_str(rest);
    let text = take_bare_citations(&text, &mut ids);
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

/// Whether free prose cites one of `frame_ids` in any form [`split_citations`] reads.
pub(crate) fn cites_any(prose: &str, frame_ids: &[i64]) -> bool {
    let wanted: HashSet<i64> = frame_ids.iter().copied().collect();
    prose
        .lines()
        .any(|line| split_citations(line).0.iter().any(|id| wanted.contains(id)))
}

/// Takes list markers, emphasis and a repeated format name off a model line.
fn clean_line(text: &str) -> String {
    let mut line = text.replace("**", "").trim().to_string();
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
    let line = line.trim_end_matches([' ', '-', ',', ';', ':']).to_string();
    cut(&line, MAX_LINE_CHARS)
}

/// At most `max` characters, with an ellipsis when something was cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

fn item_kind(text: &str) -> Option<(ItemKind, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    // Upper case only: "Next, the user opened..." is an activity line.
    let kind = match &text[..end] {
        "DECISION" => ItemKind::Decision,
        "OPEN" | "QUESTION" => ItemKind::Question,
        "NEXT" | "TODO" => ItemKind::Todo,
        _ => return None,
    };
    Some((kind, text[end..].trim_start_matches([':', '-', ' '])))
}

const QUOTE_MARKS: [char; 5] = ['"', '\u{201c}', '\u{201d}', '\u{ab}', '\u{bb}'];

/// `text | "quote"`: the item in the model's words and the quote it gives as proof. Without
/// a bar, a trailing quoted part counts.
fn split_quote(text: &str) -> Option<(&str, &str)> {
    if let Some((head, quote)) = text.rsplit_once('|') {
        return Some((head, quote.trim().trim_matches(QUOTE_MARKS)));
    }
    let body = text.trim_end().strip_suffix(QUOTE_MARKS)?;
    let open = body.rfind(QUOTE_MARKS)?;
    let mark = body[open..].chars().next()?.len_utf8();
    Some((&body[..open], &body[open + mark..]))
}

/// Reads one notes reply. `batch` holds the frames of that pass: a line may only cite what
/// its own pass was shown, so an id seen elsewhere proves nothing.
pub(crate) fn parse_notes(reply: &str, batch: &[i64], shown: &ShownFrames) -> WindowNotes {
    let mut notes = WindowNotes::default();
    for raw in reply.lines().filter(|line| !line.trim().is_empty()) {
        let bullet = bullet_text(raw);
        let (ids, text) = split_citations(bullet.unwrap_or(raw));
        let ids: Vec<i64> = ids.into_iter().filter(|id| batch.contains(id)).collect();
        let text = clean_line(&text);
        if let Some((kind, body)) = item_kind(&text) {
            match checked_item(kind, body, &ids, shown) {
                Some(item) => notes.items.push(item),
                None => notes.removed += 1,
            }
        } else if !ids.is_empty() && text.chars().any(char::is_alphanumeric) {
            notes.lines.push(CitedLine {
                frame_ids: ids,
                text,
            });
        } else if bullet.is_some() && ids.is_empty() {
            notes.uncited += 1;
        }
    }
    notes
}

fn checked_item(kind: ItemKind, body: &str, ids: &[i64], shown: &ShownFrames) -> Option<Item> {
    let (text, quote) = split_quote(body)?;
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
    (!text.is_empty()).then(|| Item {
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
            c if QUOTE_MARKS.contains(&c) => '\'',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cut(&flat, MAX_QUOTE_CHARS)
}

/// Reads one activity reply: bullets that cite a shown frame, and how many cited none.
pub(crate) fn parse_activity(reply: &str, shown: &ShownFrames) -> (Vec<CitedLine>, u32) {
    let mut lines = Vec::new();
    let mut removed = 0;
    for raw in reply.lines() {
        let Some(bullet) = bullet_text(raw) else {
            continue;
        };
        let (ids, text) = split_citations(bullet);
        let frame_ids: Vec<i64> = ids
            .into_iter()
            .filter(|id| shown.contains_key(id))
            .collect();
        let text = clean_line(&text);
        if frame_ids.is_empty() || !text.chars().any(char::is_alphanumeric) {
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
    for id in frame_ids.iter().take(MAX_REFERENCES) {
        out.push_str(&format!(" [frame {id}]"));
    }
    let mut sources: Vec<&str> = Vec::new();
    for id in frame_ids.iter().take(MAX_REFERENCES) {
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
            let at = first_seen(&line.frame_ids, shown);
            let references = references(&line.frame_ids, shown);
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
    parts.push(list(
        activity,
        "The model wrote no activity that can be traced to a capture.",
    ));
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
        let (lines, removed) = parse_activity(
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
        let (lines, removed) =
            parse_activity("1. built it [frame 2]\n2) no source\n3 plain", &shown);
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
}
