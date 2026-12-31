//! Time-on-screen facts and window selection for reports (`03 §8b`). Pure: no store, no model.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use traits::{FrameFocus, ReportFrame, REPORT_TIME_HEADING};

/// Windows shell surfaces that are never material, compared by [`app_id`].
const EXCLUDED_APPS: [&str; 4] = [
    LOCK_APP,
    "searchhost",
    "shellhost",
    "startmenuexperiencehost",
];
const LOCK_APP: &str = "lockapp";
/// A title that names one of these as a word is a film or video window.
const VIDEO_TITLES: [&str; 5] = ["youtube", "netflix", "prime video", "twitch", "disney+"];
const VIDEO_APP: &str = "vlc";
/// Most frames one period gives from other screens.
pub(crate) const OTHER_SCREEN_FRAMES: usize = 3;
/// Longest window title shown, in characters.
const TITLE_CHARS: usize = 80;
const MINUTE_MS: i64 = 60_000;
/// Shortest time that gets its own row in the table of a week (`03 §8e`).
const WEEKLY_ROW_MIN_MS: i64 = 5 * MINUTE_MS;

/// Time knobs, from ReportConfig.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FactsConfig {
    pub dwell_cap_ms: i64,
    pub group_min_ms: i64,
    pub windows_per_app: usize,
}

impl From<&traits::ReportConfig> for FactsConfig {
    fn from(cfg: &traits::ReportConfig) -> Self {
        Self {
            dwell_cap_ms: i64::from(cfg.dwell_cap_secs) * 1_000,
            group_min_ms: i64::from(cfg.group_min_secs) * 1_000,
            windows_per_app: cfg.windows_per_app as usize,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum WindowKey {
    Window { app: String, title: String },
    OtherWindows { app: String },
    BriefVisits,
    OtherScreen,
}

impl WindowKey {
    fn app(&self) -> Option<&str> {
        match self {
            Self::Window { app, .. } | Self::OtherWindows { app } => Some(app),
            Self::BriefVisits | Self::OtherScreen => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WindowGroup {
    pub key: WindowKey,
    /// Estimated on-screen time; 0 for OtherScreen.
    pub est_ms: i64,
    /// Every window of the group is a film or video window.
    pub video: bool,
    /// Text-bearing frames of the group, oldest first.
    pub frames: Vec<ReportFrame>,
}

impl WindowGroup {
    /// Heading for the notes prompt: "Code: main.rs (about 12 min)", "chrome: other windows
    /// (about 5 min)", "Several apps (about 3 min)", "Another screen". Square
    /// brackets are taken out of stored text so it cannot imitate a `[frame N]` header.
    pub fn heading(&self) -> String {
        let clean = |text: &str| cut(&one_line(&text.replace(['[', ']'], " ")));
        let name = match &self.key {
            WindowKey::Window { app, title } => match clean(title) {
                title if title.is_empty() => clean(app),
                title => format!("{}: {title}", clean(app)),
            },
            WindowKey::OtherWindows { app } => format!("{}: other windows", clean(app)),
            WindowKey::BriefVisits => "Several apps".to_string(),
            WindowKey::OtherScreen => return "Another screen".to_string(),
        };
        let about = if self.est_ms < MINUTE_MS {
            ""
        } else {
            "about "
        };
        format!("{name} ({about}{})", duration(self.est_ms))
    }
}

/// App and title of one window, whitespace collapsed.
type Window = (String, String);

#[derive(Debug, Clone, Copy)]
struct ScreenTime {
    est_ms: i64,
    first_ms: i64,
    last_ms: i64,
}

/// What the groups and the table are both built from, so they always agree.
struct Facts<'a> {
    /// All frames, oldest first.
    frames: Vec<&'a ReportFrame>,
    /// The group each window belongs to. Excluded windows are absent.
    keys: BTreeMap<Window, WindowKey>,
    /// Time per group, windows without any text included.
    times: BTreeMap<WindowKey, ScreenTime>,
}

impl<'a> Facts<'a> {
    fn new(frames: &'a [ReportFrame], cfg: FactsConfig) -> Self {
        let mut frames: Vec<&ReportFrame> = frames.iter().collect();
        frames.sort_by_key(|frame| time_order(frame));
        let windows = window_times(&frames, cfg.dwell_cap_ms);
        let keys = window_keys(&windows, cfg);
        let mut times: BTreeMap<WindowKey, ScreenTime> = BTreeMap::new();
        for (window, time) in &windows {
            times
                .entry(keys[window].clone())
                .and_modify(|sum| {
                    sum.est_ms += time.est_ms;
                    sum.first_ms = sum.first_ms.min(time.first_ms);
                    sum.last_ms = sum.last_ms.max(time.last_ms);
                })
                .or_insert(*time);
        }
        Self {
            frames,
            keys,
            times,
        }
    }

    fn key_of(&self, frame: &ReportFrame) -> Option<WindowKey> {
        if is_left_out(frame) {
            return None;
        }
        if frame.focus == FrameFocus::Elsewhere {
            return Some(WindowKey::OtherScreen);
        }
        self.keys.get(&window_of(frame)?).cloned()
    }
}

/// Whether reports leave this capture out whatever its text says (`03 §8b` Selection by
/// window). The label of another screen's frame is not its own, so only the lock screen, which
/// covers every monitor, leaves such a frame out.
pub(crate) fn is_left_out(frame: &ReportFrame) -> bool {
    if frame.focus == FrameFocus::Elsewhere {
        app_id(frame.app_hint.as_deref().unwrap_or_default()) == LOCK_APP
    } else {
        window_of(frame).is_none()
    }
}

/// Frames of one capture cycle share the time and are ordered by monitor.
fn time_order(frame: &ReportFrame) -> (i64, i64, i64) {
    (frame.captured_at, frame.monitor_index, frame.frame_id)
}

/// The focused window stored with a frame; `None` for an excluded capture.
fn window_of(frame: &ReportFrame) -> Option<Window> {
    let app = one_line(frame.app_hint.as_deref().unwrap_or_default());
    if app.is_empty() || EXCLUDED_APPS.contains(&app_id(&app).as_str()) {
        return None;
    }
    let title = one_line(frame.window_title.as_deref().unwrap_or_default());
    Some((app, title))
}

/// Estimated time of each window over `frames`, oldest first. A cycle lasts until the next one,
/// whatever that shows, so an excluded or text-less capture ends the time before it.
fn window_times(frames: &[&ReportFrame], dwell_cap_ms: i64) -> BTreeMap<Window, ScreenTime> {
    let cycles: Vec<&[&ReportFrame]> = frames
        .chunk_by(|a, b| a.captured_at == b.captured_at)
        .collect();
    let mut times: BTreeMap<Window, ScreenTime> = BTreeMap::new();
    for (n, cycle) in cycles.iter().enumerate() {
        let at = cycle[0].captured_at;
        let dwell = cycles.get(n + 1).map_or(0, |next| {
            next[0].captured_at.saturating_sub(at).min(dwell_cap_ms)
        });
        // The frames of a cycle share one window. Should a row ever differ, it keeps its place
        // in a group and only the first frame counts the time.
        for (monitor, frame) in cycle.iter().enumerate() {
            let Some(window) = window_of(frame) else {
                continue;
            };
            let time = times.entry(window).or_insert(ScreenTime {
                est_ms: 0,
                first_ms: at,
                last_ms: at,
            });
            time.last_ms = at;
            if monitor == 0 {
                time.est_ms += dwell;
            }
        }
    }
    times
}

/// Decides which windows stand alone. Ties go to the window seen first, then by title.
fn window_keys(
    windows: &BTreeMap<Window, ScreenTime>,
    cfg: FactsConfig,
) -> BTreeMap<Window, WindowKey> {
    let mut apps: BTreeMap<&str, Vec<(&Window, &ScreenTime)>> = BTreeMap::new();
    for (window, time) in windows {
        apps.entry(&window.0).or_default().push((window, time));
    }
    let mut keys = BTreeMap::new();
    for (app, mut windows) in apps {
        let app_ms: i64 = windows.iter().map(|(_, time)| time.est_ms).sum();
        windows.sort_by_key(|(window, time)| (Reverse(time.est_ms), time.first_ms, *window));
        for (rank, (window, time)) in windows.into_iter().enumerate() {
            let key = if app_ms < cfg.group_min_ms {
                WindowKey::BriefVisits
            } else if rank < cfg.windows_per_app && time.est_ms >= cfg.group_min_ms {
                WindowKey::Window {
                    app: app.to_string(),
                    title: window.1.clone(),
                }
            } else {
                WindowKey::OtherWindows {
                    app: app.to_string(),
                }
            };
            keys.insert(window.clone(), key);
        }
    }
    keys
}

/// Groups of ONE active period, ordered by their first frame. Frames without text, and excluded
/// captures, are in no group; a window that has only such frames has no group.
pub(crate) fn window_groups(frames: &[ReportFrame], cfg: FactsConfig) -> Vec<WindowGroup> {
    let facts = Facts::new(frames, cfg);
    let mut members: BTreeMap<WindowKey, Vec<ReportFrame>> = BTreeMap::new();
    for frame in facts.frames.iter().filter(|frame| frame.text_len > 0) {
        if let Some(key) = facts.key_of(frame) {
            members.entry(key).or_default().push((*frame).clone());
        }
    }
    let mut groups: Vec<WindowGroup> = members
        .into_iter()
        .map(|(key, frames)| WindowGroup {
            est_ms: facts.times.get(&key).map_or(0, |time| time.est_ms),
            video: frames.iter().all(is_video),
            key,
            frames,
        })
        .collect();
    sort_by_first_frame(&mut groups);
    groups
}

/// Replaces each group's frames by its share of `quota`. Never empty for a non-empty input.
/// Keeps group order.
pub(crate) fn select_frames(mut groups: Vec<WindowGroup>, quota: usize) -> Vec<WindowGroup> {
    for group in &mut groups {
        thin_video_windows(&mut group.frames);
    }
    let shares = frame_shares(&groups, quota);
    for (group, share) in groups.iter_mut().zip(shares) {
        group.frames = spread(&group.frames, share);
    }
    groups
}

/// Frames each group gives. Another screen takes its few first; every other group starts with
/// one, then each further frame goes to the group with the most time per frame that still has
/// frames. That is a proportional split, and passes on what a full group cannot use.
fn frame_shares(groups: &[WindowGroup], quota: usize) -> Vec<usize> {
    let most: Vec<usize> = groups
        .iter()
        .map(|group| match group.key {
            WindowKey::OtherScreen => group.frames.len().min(OTHER_SCREEN_FRAMES),
            _ if group.video => group.frames.len().min(1),
            _ => group.frames.len(),
        })
        .collect();
    let mut shares: Vec<usize> = groups
        .iter()
        .zip(&most)
        .map(|(group, most)| match group.key {
            WindowKey::OtherScreen => *most,
            _ => 1.min(*most),
        })
        .collect();
    for _ in shares.iter().sum::<usize>()..quota {
        let next = (0..groups.len())
            .filter(|&n| shares[n] < most[n])
            .min_by(|&a, &b| {
                // Time per frame with one more frame each, compared without division.
                let (time_a, time_b) = (groups[a].est_ms as i128, groups[b].est_ms as i128);
                let (next_a, next_b) = (shares[a] as i128 + 1, shares[b] as i128 + 1);
                (time_b * next_a)
                    .cmp(&(time_a * next_b))
                    .then(shares[a].cmp(&shares[b]))
            });
        let Some(next) = next else { break };
        shares[next] += 1;
    }
    shares
}

/// Splits `frames` in time order into `parts` equal parts and takes the one with the most text
/// from each, the first on a tie. `parts` is at most `frames.len()`.
fn spread(frames: &[ReportFrame], parts: usize) -> Vec<ReportFrame> {
    (0..parts)
        .filter_map(|part| {
            let from = part * frames.len() / parts;
            let to = (part + 1) * frames.len() / parts;
            frames[from..to]
                .iter()
                .min_by_key(|frame| Reverse(frame.text_len))
                .cloned()
        })
        .collect()
}

/// Leaves one frame, the one with the most text, of each video window, so a film inside a
/// shared group cannot take that group's frames.
fn thin_video_windows(frames: &mut Vec<ReportFrame>) {
    let mut longest: BTreeMap<Window, (u32, i64)> = BTreeMap::new();
    for frame in frames.iter().filter(|frame| is_video(frame)) {
        if let Some(window) = window_of(frame) {
            let best = longest
                .entry(window)
                .or_insert((frame.text_len, frame.frame_id));
            if frame.text_len > best.0 {
                *best = (frame.text_len, frame.frame_id);
            }
        }
    }
    frames
        .retain(|frame| !is_video(frame) || longest.values().any(|(_, id)| *id == frame.frame_id));
}

/// Folds the smallest groups together until at most `max_groups` remain. Keeps order by first
/// frame. Another screen is never folded in, or its text would take the frames of the focused
/// windows: when a single group may remain, it is left out instead.
pub(crate) fn merge_smallest(groups: Vec<WindowGroup>, max_groups: usize) -> Vec<WindowGroup> {
    let max_groups = max_groups.max(1);
    if groups.len() <= max_groups {
        return groups;
    }
    let (mut kept, mut rest): (Vec<_>, Vec<_>) = groups
        .into_iter()
        .partition(|group| group.key == WindowKey::OtherScreen);
    if max_groups <= kept.len() {
        kept.clear();
    }
    let room = max_groups - kept.len();
    if rest.len() > room {
        rest.sort_by_key(|group| Reverse(group.est_ms));
        let mut folded = rest.split_off(room - 1);
        let key = folded_key(&folded);
        // A larger group that already has the new key joins, so no key appears twice.
        let (same, larger): (Vec<_>, Vec<_>) = rest.into_iter().partition(|group| group.key == key);
        folded.extend(same);
        rest = larger;
        rest.push(WindowGroup {
            key,
            est_ms: folded.iter().map(|group| group.est_ms).sum(),
            video: folded.iter().all(|group| group.video),
            frames: {
                let mut frames: Vec<_> =
                    folded.into_iter().flat_map(|group| group.frames).collect();
                frames.sort_by_key(time_order);
                frames
            },
        });
    }
    kept.extend(rest);
    sort_by_first_frame(&mut kept);
    kept
}

fn folded_key(groups: &[WindowGroup]) -> WindowKey {
    match groups.first().and_then(|group| group.key.app()) {
        Some(app) if groups.iter().all(|group| group.key.app() == Some(app)) => {
            WindowKey::OtherWindows {
                app: app.to_string(),
            }
        }
        _ => WindowKey::BriefVisits,
    }
}

fn sort_by_first_frame(groups: &mut [WindowGroup]) {
    groups.sort_by_key(|group| group.frames.first().map(time_order));
}

/// The computed section, heading included, ending without a trailing newline. Empty string when
/// nothing is left to list. The figures are an estimate, never a score or a share of the day
/// (`03 §7f.2`), so there is no percentage and no total of the listed rows.
pub(crate) fn computed_section(
    frames: &[ReportFrame],
    cfg: FactsConfig,
    timezone: Option<&str>,
) -> String {
    section_with_fold(frames, cfg, timezone, 0)
}

/// [`computed_section`] for a week, whose table would run to dozens of rows: those under
/// [`WEEKLY_ROW_MIN_MS`] are only counted and summed in a closing line (`03 §8e`).
pub(crate) fn weekly_computed_section(
    frames: &[ReportFrame],
    cfg: FactsConfig,
    timezone: Option<&str>,
) -> String {
    section_with_fold(frames, cfg, timezone, WEEKLY_ROW_MIN_MS)
}

/// Rows under `fold_below_ms` go into one closing line, unless no row would be left to list.
fn section_with_fold(
    frames: &[ReportFrame],
    cfg: FactsConfig,
    timezone: Option<&str>,
    fold_below_ms: i64,
) -> String {
    let facts = Facts::new(frames, cfg);
    let (Some(first), Some(last)) = (facts.frames.first(), facts.frames.last()) else {
        return String::new();
    };
    if facts.times.is_empty() {
        return String::new();
    }
    let date = |frame: &ReportFrame| local_format(frame.captured_at, timezone, "%Y-%m-%d");
    let with_date = date(first) != date(last);
    let mut rows: Vec<(&WindowKey, &ScreenTime)> = facts.times.iter().collect();
    rows.sort_by_key(|(key, time)| {
        let brief = **key == WindowKey::BriefVisits;
        (brief, Reverse(time.est_ms), time.first_ms)
    });
    let long = |(_, time): &(&WindowKey, &ScreenTime)| time.est_ms >= fold_below_ms;
    let mut folded = Vec::new();
    if rows.iter().any(long) {
        (rows, folded) = rows.into_iter().partition(long);
    }
    let mut section = format!(
        "## {REPORT_TIME_HEADING}\n\nThese times are estimated from the time between captures; \
         when two captures are more than {} seconds apart, the time beyond that is not counted, \
         and nothing here is a measure of work.\n\n\
         | App | Window | Estimated time | First seen | Last seen |\n\
         | --- | --- | --- | --- | --- |",
        cfg.dwell_cap_ms / 1_000
    );
    for (key, time) in rows {
        let (app, window) = match key {
            WindowKey::Window { app, title } if title.is_empty() => {
                (table_text(app), "(no title)".to_string())
            }
            WindowKey::Window { app, title } => (table_text(app), table_text(title)),
            WindowKey::OtherWindows { app } => (table_text(app), "other windows".to_string()),
            WindowKey::BriefVisits => (
                "Brief visits".to_string(),
                "apps seen only briefly".to_string(),
            ),
            // Has no time of its own, so it is never in `times`.
            WindowKey::OtherScreen => continue,
        };
        section.push_str(&format!(
            "\n| {app} | {window} | {} | {} | {} |",
            duration(time.est_ms),
            local_clock(time.first_ms, timezone, with_date),
            local_clock(time.last_ms, timezone, with_date)
        ));
    }
    if !folded.is_empty() {
        let (rows, verb) = if folded.len() == 1 {
            ("row", "is")
        } else {
            ("rows", "are")
        };
        let total: i64 = folded.iter().map(|(_, time)| time.est_ms).sum();
        let about = if total < MINUTE_MS { "" } else { "about " };
        section.push_str(&format!(
            "\n\n{} {rows} under {} {verb} not listed; together {about}{}.",
            folded.len(),
            duration(fold_below_ms),
            duration(total)
        ));
    }
    section
}

/// Local wall-clock of an instant: "14:05", or "2026-12-29 14:05" with `with_date`. `None` or an
/// unknown timezone = the PC's zone.
pub(crate) fn local_clock(ms: i64, timezone: Option<&str>, with_date: bool) -> String {
    let format = if with_date { "%Y-%m-%d %H:%M" } else { "%H:%M" };
    local_format(ms, timezone, format)
}

/// An instant outside the calendar reads "unknown time", never a guessed one.
fn local_format(ms: i64, timezone: Option<&str>, format: &str) -> String {
    let Some(at) = chrono::DateTime::from_timestamp_millis(ms) else {
        return "unknown time".to_string();
    };
    match timezone.and_then(|name| name.parse::<chrono_tz::Tz>().ok()) {
        Some(zone) => at.with_timezone(&zone).format(format).to_string(),
        None => at.with_timezone(&chrono::Local).format(format).to_string(),
    }
}

/// Whole minutes, rounded down: "1 h 05 min", "12 min", "under 1 min".
fn duration(ms: i64) -> String {
    match ms / MINUTE_MS {
        0 => "under 1 min".to_string(),
        minutes @ 1..60 => format!("{minutes} min"),
        minutes => format!("{} h {:02} min", minutes / 60, minutes % 60),
    }
}

/// A process name for comparison. Capture stores the file stem in its own case.
fn app_id(app: &str) -> String {
    let app = app.trim().to_lowercase();
    app.strip_suffix(".exe").unwrap_or(&app).to_string()
}

/// Whether the frame shows a film or video window. A frame of another screen carries the focused
/// window's title, which says nothing about it.
fn is_video(frame: &ReportFrame) -> bool {
    if frame.focus == FrameFocus::Elsewhere {
        return false;
    }
    let Some((app, title)) = window_of(frame) else {
        return false;
    };
    let title = title.to_lowercase();
    app_id(&app) == VIDEO_APP || VIDEO_TITLES.iter().any(|name| has_word(&title, name))
}

/// `word` stands in `text` with no letter, digit or underscore on either side.
fn has_word(text: &str, word: &str) -> bool {
    let inside = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        !text[..at].ends_with(inside) && !text[at + word.len()..].starts_with(inside)
    })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(text: &str) -> String {
    text.chars().take(TITLE_CHARS).collect()
}

/// Stored text as a table cell: cut first, then escaped, so the cut never splits an escape. The
/// backslash is escaped too, or a stored one would undo the escape after it.
fn table_text(text: &str) -> String {
    let mut cell = String::new();
    for c in cut(&one_line(text)).chars() {
        if matches!(
            c,
            '\\' | '|' | '`' | '[' | ']' | '<' | '>' | '*' | '_' | '~'
        ) {
            cell.push('\\');
        }
        cell.push(c);
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;
    use traits::FrameFocus;

    const CFG: FactsConfig = FactsConfig {
        dwell_cap_ms: 120_000,
        group_min_ms: 120_000,
        windows_per_app: 3,
    };
    const MIN: i64 = 60_000;
    /// 2026-12-29 09:00 UTC, 10:00 in Paris.
    const NINE_UTC: i64 = 1_798_534_800_000;
    const PARIS: Option<&str> = Some("Europe/Paris");

    fn frame(id: i64, at: i64, app: &str, title: &str) -> ReportFrame {
        ReportFrame {
            frame_id: id,
            captured_at: at,
            monitor_index: 0,
            app_hint: Some(app.into()),
            window_title: Some(title.into()),
            text_len: 100,
            focus: FrameFocus::Here,
        }
    }

    fn other_screen(id: i64, at: i64, app: &str, title: &str) -> ReportFrame {
        ReportFrame {
            monitor_index: 1,
            focus: FrameFocus::Elsewhere,
            ..frame(id, at, app, title)
        }
    }

    /// One capture a minute, each window for as many minutes as given, then a closing cycle
    /// without an app that ends the last window.
    fn day(spans: &[(&str, &str, i64)]) -> Vec<ReportFrame> {
        let mut frames = Vec::new();
        for (app, title, minutes) in spans {
            for _ in 0..*minutes {
                let n = frames.len() as i64;
                frames.push(frame(n + 1, NINE_UTC + n * MIN, app, title));
            }
        }
        let n = frames.len() as i64;
        frames.push(ReportFrame {
            app_hint: None,
            ..frame(n + 1, NINE_UTC + n * MIN, "", "")
        });
        frames
    }

    fn window(app: &str, title: &str) -> WindowKey {
        WindowKey::Window {
            app: app.into(),
            title: title.into(),
        }
    }

    fn other_windows(app: &str) -> WindowKey {
        WindowKey::OtherWindows { app: app.into() }
    }

    fn group(key: WindowKey, est_ms: i64, frames: Vec<ReportFrame>) -> WindowGroup {
        WindowGroup {
            key,
            est_ms,
            video: false,
            frames,
        }
    }

    /// `count` frames of one window, a minute apart, ids and times starting at `from`.
    fn run(from: i64, count: i64, app: &str, title: &str) -> Vec<ReportFrame> {
        (from..from + count)
            .map(|n| frame(n, n * MIN, app, title))
            .collect()
    }

    fn times(groups: &[WindowGroup]) -> Vec<(WindowKey, i64)> {
        groups.iter().map(|g| (g.key.clone(), g.est_ms)).collect()
    }

    fn ids(group: &WindowGroup) -> Vec<i64> {
        group.frames.iter().map(|f| f.frame_id).collect()
    }

    fn rows(section: &str) -> Vec<&str> {
        section
            .lines()
            .filter(|line| line.starts_with('|'))
            .skip(2)
            .collect()
    }

    #[test]
    fn config_seconds_become_milliseconds() {
        let settings = traits::ReportsAdvanced {
            dwell_cap_secs: 90,
            group_min_secs: 30,
            windows_per_app: 5,
            ..Default::default()
        };
        let cfg = FactsConfig::from(&traits::ReportConfig::from_settings(8, &settings));
        assert_eq!(
            (cfg.dwell_cap_ms, cfg.group_min_ms, cfg.windows_per_app),
            (90_000, 30_000, 5)
        );
    }

    #[test]
    fn dwell_is_the_capped_gap_and_the_last_cycle_gets_none() {
        let frames = [
            frame(1, 0, "Code", "a"),
            frame(2, MIN, "Code", "a"),
            // An hour without captures counts as the cap.
            frame(3, 61 * MIN, "Code", "b"),
        ];
        let cfg = FactsConfig {
            group_min_ms: 0,
            ..CFG
        };
        assert_eq!(
            times(&window_groups(&frames, cfg)),
            [(window("Code", "a"), 3 * MIN), (window("Code", "b"), 0)]
        );
    }

    #[test]
    fn a_cycle_counts_once_whatever_the_number_of_monitors() {
        let mut frames = Vec::new();
        for n in 0..4 {
            frames.push(frame(n * 2 + 1, n * MIN, "Code", "a"));
            frames.push(ReportFrame {
                monitor_index: 1,
                ..frame(n * 2 + 2, n * MIN, "Code", "a")
            });
        }
        // Input order does not matter.
        frames.reverse();
        let groups = window_groups(&frames, CFG);
        assert_eq!(times(&groups), [(window("Code", "a"), 3 * MIN)]);
        assert_eq!(ids(&groups[0]), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn an_excluded_or_textless_cycle_ends_the_previous_time() {
        let mut frames = vec![
            frame(1, 0, "Code", "a"),
            frame(2, MIN, "LockApp", "Lock"),
            frame(3, 3 * MIN, "Code", "a"),
            frame(4, 4 * MIN, "Code", "b"),
            frame(5, 6 * MIN, "Code", "a"),
        ];
        frames[3].text_len = 0;
        let cfg = FactsConfig {
            group_min_ms: 0,
            ..CFG
        };
        // Window b keeps its two minutes in the table, but has no frame to give a group.
        assert_eq!(
            times(&window_groups(&frames, cfg)),
            [(window("Code", "a"), 2 * MIN)]
        );
        let section = computed_section(&frames, cfg, PARIS);
        assert_eq!(rows(&section).len(), 2);
        assert!(section.contains("| Code | b | 2 min |"), "{section}");
        assert!(!section.contains("LockApp"), "{section}");
    }

    #[test]
    fn shell_surfaces_and_captures_without_an_app_are_left_out() {
        for app in [
            "LockApp",
            "lockapp.EXE",
            "SearchHost",
            "searchhost.exe",
            "ShellHost",
            "StartMenuExperienceHost",
            "  ",
            "",
        ] {
            let frames = day(&[(app, "x", 10)]);
            assert!(window_groups(&frames, CFG).is_empty(), "{app}");
            assert_eq!(computed_section(&frames, CFG, PARIS), "", "{app}");
        }
        assert_eq!(computed_section(&[], CFG, PARIS), "");
        assert!(window_groups(&[], CFG).is_empty());
    }

    #[test]
    fn another_screen_has_its_own_group_except_at_the_lock_screen() {
        let mut frames = day(&[
            ("Code", "a", 5),
            ("SearchHost", "s", 1),
            ("LockApp", "l", 1),
        ]);
        frames.push(other_screen(100, NINE_UTC, "Code", "a"));
        frames.push(other_screen(101, NINE_UTC + 5 * MIN, "SearchHost", "s"));
        frames.push(other_screen(102, NINE_UTC + 6 * MIN, "LockApp", "l"));
        frames.push(ReportFrame {
            app_hint: None,
            ..other_screen(103, NINE_UTC + 7 * MIN, "", "")
        });
        let groups = window_groups(&frames, CFG);
        assert_eq!(
            times(&groups),
            [(window("Code", "a"), 5 * MIN), (WindowKey::OtherScreen, 0)]
        );
        assert_eq!(ids(&groups[0]), [1, 2, 3, 4, 5]);
        assert_eq!(ids(&groups[1]), [100, 101, 103]);
        let section = computed_section(&frames, CFG, PARIS);
        assert_eq!(rows(&section), ["| Code | a | 5 min | 10:00 | 10:04 |"]);
    }

    #[test]
    fn an_undetermined_frame_stays_under_its_window() {
        let mut frames = day(&[("Code", "a", 3)]);
        frames[1].focus = FrameFocus::Undetermined;
        assert_eq!(ids(&window_groups(&frames, CFG)[0]), [1, 2, 3]);
    }

    #[test]
    fn titles_differ_only_by_more_than_whitespace() {
        let frames = day(&[
            ("Code", " a \n b ", 2),
            ("Code", "a b", 2),
            ("Code", "A b", 2),
        ]);
        assert_eq!(
            times(&window_groups(&frames, CFG)),
            [
                (window("Code", "a b"), 4 * MIN),
                (window("Code", "A b"), 2 * MIN)
            ]
        );
    }

    #[test]
    fn the_largest_windows_stand_alone_and_the_rest_share() {
        let frames = day(&[
            ("notepad", "n", 1),
            ("Code", "a", 3),
            ("Code", "b", 5),
            ("Code", "c", 4),
            ("Code", "d", 3),
            ("Code", "e", 1),
            ("chrome", "x", 1),
            ("chrome", "y", 1),
            ("calc", "z", 1),
        ]);
        assert_eq!(
            times(&window_groups(&frames, CFG)),
            [
                (WindowKey::BriefVisits, 2 * MIN),
                // a and d tie; the one seen first wins.
                (window("Code", "a"), 3 * MIN),
                (window("Code", "b"), 5 * MIN),
                (window("Code", "c"), 4 * MIN),
                (other_windows("Code"), 4 * MIN),
                (other_windows("chrome"), 2 * MIN),
            ]
        );
    }

    #[test]
    fn video_is_named_as_a_word_or_is_vlc() {
        let video = |app: &str, title: &str| {
            let groups = window_groups(&day(&[(app, title, 3)]), CFG);
            assert_eq!(groups.len(), 1);
            groups[0].video
        };
        for title in [
            "Some clip - YouTube - Browser",
            "netflix",
            "PRIME  VIDEO: a film",
            "(2) Twitch",
            "Home | Disney+",
        ] {
            assert!(video("chrome", title), "{title}");
        }
        for title in [
            "YouTubers of the year",
            "twitching",
            "my_youtube_client.py",
            "Disney history",
            "Prime videography",
            "",
        ] {
            assert!(!video("chrome", title), "{title}");
        }
        assert!(video("vlc", "film.mkv"));
        assert!(video("VLC.exe", ""));
        assert!(!video("vlcsnap", ""));
    }

    #[test]
    fn a_shared_group_is_video_only_when_every_window_is() {
        let films = day(&[("chrome", "a - YouTube", 1), ("chrome", "b - Netflix", 1)]);
        assert!(window_groups(&films, CFG)[0].video);
        let mixed = day(&[("chrome", "a - YouTube", 1), ("chrome", "docs", 1)]);
        assert!(!window_groups(&mixed, CFG)[0].video);
    }

    #[test]
    fn quota_follows_time_and_leftovers_go_to_groups_with_frames() {
        let sizes = |groups: Vec<WindowGroup>, quota| -> Vec<usize> {
            select_frames(groups, quota)
                .iter()
                .map(|g| g.frames.len())
                .collect()
        };
        let a = || group(window("a", ""), 60 * MIN, run(0, 60, "a", ""));
        let b = || group(window("b", ""), 30 * MIN, run(100, 30, "b", ""));
        let c = || group(window("c", ""), 10 * MIN, run(200, 10, "c", ""));
        assert_eq!(sizes(vec![a(), b(), c()], 10), [6, 3, 1]);
        // Two frames at most from a, so the others share what it cannot use.
        let short = || group(window("a", ""), 60 * MIN, run(0, 2, "a", ""));
        assert_eq!(sizes(vec![short(), b(), c()], 10), [2, 6, 2]);
        let film = WindowGroup { video: true, ..a() };
        assert_eq!(sizes(vec![film, b(), c()], 10), [1, 7, 2]);
        // Another screen takes its three first.
        let other = || {
            let frames = (300..310).map(|n| other_screen(n, n * MIN, "a", ""));
            group(WindowKey::OtherScreen, 0, frames.collect())
        };
        assert_eq!(sizes(vec![a(), b(), c(), other()], 13), [6, 3, 1, 3]);
        // No time at all: even shares.
        let zero = |from| group(window("z", ""), 0, run(from, 9, "z", ""));
        assert_eq!(sizes(vec![zero(0), zero(10), zero(20)], 7), [3, 2, 2]);
        assert_eq!(sizes(vec![a(), b(), c()], 0), [1, 1, 1]);
        assert!(select_frames(Vec::new(), 10).is_empty());
    }

    #[test]
    fn selection_bounds_hold_for_every_shape() {
        for quota in 0..60 {
            for shape in 0..64_i64 {
                let mut groups = Vec::new();
                for n in 0..=(shape % 6) {
                    let held = 1 + (shape * 7 + n * 5) % 23;
                    let mut one = group(
                        window("app", &n.to_string()),
                        ((shape * 13 + n * 17) % 40) * MIN,
                        run(n * 100, held, "app", &n.to_string()),
                    );
                    one.video = (shape + n) % 5 == 0;
                    groups.push(one);
                }
                if shape % 2 == 0 {
                    let frames = (900..901 + shape % 5).map(|n| other_screen(n, n, "app", ""));
                    groups.push(group(WindowKey::OtherScreen, 0, frames.collect()));
                }
                let picked = select_frames(groups.clone(), quota);
                let sum: usize = picked.iter().map(|g| g.frames.len()).sum();
                assert!(sum <= quota.max(groups.len() + 2), "{quota} {shape}");
                assert_eq!(times(&picked), times(&groups));
                for (after, before) in picked.iter().zip(&groups) {
                    let held = before.frames.len();
                    let most = match before.key {
                        WindowKey::OtherScreen => held.min(3),
                        _ if before.video => 1,
                        _ => held,
                    };
                    assert!((1..=most).contains(&after.frames.len()), "{quota} {shape}");
                    assert!(after.frames.is_sorted_by_key(|f| f.captured_at));
                }
                // The quota is used up unless every group is full.
                let most: usize = groups
                    .iter()
                    .map(|g| match g.key {
                        WindowKey::OtherScreen => g.frames.len().min(3),
                        _ if g.video => 1,
                        _ => g.frames.len(),
                    })
                    .sum();
                assert!(sum >= quota.min(most), "{quota} {shape}");
            }
        }
    }

    #[test]
    fn each_part_of_a_group_gives_its_longest_text() {
        let mut frames = run(0, 6, "Code", "a");
        for (frame, len) in frames.iter_mut().zip([10, 30, 20, 5, 5, 5]) {
            frame.text_len = len;
        }
        let picked = select_frames(vec![group(window("Code", "a"), MIN, frames)], 2);
        // Frame 1 is the longest of the first half; the second half ties, so the first wins.
        assert_eq!(ids(&picked[0]), [1, 3]);
    }

    #[test]
    fn a_video_window_gives_one_frame_inside_a_shared_group_too() {
        let mut frames = run(0, 20, "chrome", "clip - YouTube");
        frames[7].text_len = 900;
        frames.extend(run(20, 4, "chrome", "docs"));
        let picked = select_frames(vec![group(other_windows("chrome"), MIN, frames)], 20);
        assert_eq!(ids(&picked[0]), [7, 20, 21, 22, 23]);
    }

    #[test]
    fn the_smallest_groups_merge_until_the_limit_holds() {
        let groups = || {
            vec![
                group(window("Code", "a"), 9 * MIN, run(0, 2, "Code", "a")),
                group(window("chrome", "x"), 3 * MIN, run(10, 2, "chrome", "x")),
                group(
                    WindowKey::OtherScreen,
                    0,
                    vec![other_screen(15, 15 * MIN, "Code", "a")],
                ),
                group(window("Code", "b"), 5 * MIN, run(20, 2, "Code", "b")),
                group(window("chrome", "y"), 2 * MIN, run(30, 2, "chrome", "y")),
            ]
        };
        assert_eq!(times(&merge_smallest(groups(), 5)), times(&groups()));
        assert_eq!(
            times(&merge_smallest(groups(), 4)),
            [
                (window("Code", "a"), 9 * MIN),
                (other_windows("chrome"), 5 * MIN),
                (WindowKey::OtherScreen, 0),
                (window("Code", "b"), 5 * MIN),
            ]
        );
        let three = merge_smallest(groups(), 3);
        assert_eq!(
            times(&three),
            [
                (window("Code", "a"), 9 * MIN),
                (WindowKey::BriefVisits, 10 * MIN),
                (WindowKey::OtherScreen, 0),
            ]
        );
        assert_eq!(ids(&three[1]), [10, 11, 20, 21, 30, 31]);
        assert_eq!(
            times(&merge_smallest(groups(), 2)),
            [
                (WindowKey::BriefVisits, 19 * MIN),
                (WindowKey::OtherScreen, 0)
            ]
        );
        for max_groups in [0, 1] {
            let one = merge_smallest(groups(), max_groups);
            assert_eq!(times(&one), [(WindowKey::BriefVisits, 19 * MIN)]);
            // Another screen (frame 15) never takes the frames of the focused windows.
            assert_eq!(ids(&one[0]), [0, 1, 10, 11, 20, 21, 30, 31]);
        }
        assert!(merge_smallest(Vec::new(), 3).is_empty());
        // Groups of two periods put together still respect every limit.
        let two_periods = [groups(), groups()].concat();
        for max_groups in 1..=10 {
            let merged = merge_smallest(two_periods.clone(), max_groups);
            assert!(merged.len() <= max_groups);
            let held: usize = merged.iter().map(|g| g.frames.len()).sum();
            assert_eq!(held, if max_groups <= 2 { 16 } else { 18 });
        }
    }

    #[test]
    fn merging_never_leaves_two_groups_with_one_key() {
        let groups = vec![
            group(other_windows("chrome"), 9 * MIN, run(0, 2, "chrome", "x")),
            group(window("Code", "a"), 8 * MIN, run(10, 2, "Code", "a")),
            group(window("chrome", "y"), 3 * MIN, run(20, 2, "chrome", "y")),
            group(window("chrome", "z"), 2 * MIN, run(30, 2, "chrome", "z")),
        ];
        assert_eq!(
            times(&merge_smallest(groups, 3)),
            [
                (other_windows("chrome"), 14 * MIN),
                (window("Code", "a"), 8 * MIN)
            ]
        );
    }

    #[test]
    fn headings_name_the_window_and_its_time() {
        let heading = |key, est_ms| group(key, est_ms, Vec::new()).heading();
        assert_eq!(
            heading(window("Code", "main.rs"), 12 * MIN),
            "Code: main.rs (about 12 min)"
        );
        assert_eq!(
            heading(window("Code", ""), 65 * MIN),
            "Code (about 1 h 05 min)"
        );
        assert_eq!(
            heading(other_windows("chrome"), 5 * MIN),
            "chrome: other windows (about 5 min)"
        );
        assert_eq!(
            heading(WindowKey::BriefVisits, 3 * MIN),
            "Several apps (about 3 min)"
        );
        assert_eq!(heading(WindowKey::OtherScreen, 0), "Another screen");
        // A title cannot imitate a frame header, and is cut by characters.
        assert_eq!(
            heading(window("Code", "[frame 12] x"), MIN - 1),
            "Code: frame 12 x (under 1 min)"
        );
        assert_eq!(
            heading(window("Code", &"é".repeat(200)), 0),
            format!("Code: {} (under 1 min)", "é".repeat(80))
        );
    }

    #[test]
    fn the_section_lists_windows_by_time_with_brief_visits_last() {
        let frames = day(&[
            ("calc", "z", 1),
            ("notepad", "n", 1),
            ("chrome", "", 3),
            ("Code", "main.rs", 65),
            ("chrome", "x", 1),
            ("chrome", "y", 1),
        ]);
        assert_eq!(
            computed_section(&frames, CFG, PARIS),
            "## Estimated time on screen\n\
             \n\
             These times are estimated from the time between captures; when two captures are more \
             than 120 seconds apart, the time beyond that is not counted, and nothing here is a \
             measure of work.\n\
             \n\
             | App | Window | Estimated time | First seen | Last seen |\n\
             | --- | --- | --- | --- | --- |\n\
             | Code | main.rs | 1 h 05 min | 10:05 | 11:09 |\n\
             | chrome | (no title) | 3 min | 10:02 | 10:04 |\n\
             | chrome | other windows | 2 min | 11:10 | 11:11 |\n\
             | Brief visits | apps seen only briefly | 2 min | 10:00 | 10:01 |"
        );
    }

    #[test]
    fn a_single_capture_is_under_a_minute() {
        let section = computed_section(&[frame(1, NINE_UTC, "Code", "a")], CFG, PARIS);
        assert_eq!(
            rows(&section),
            ["| Brief visits | apps seen only briefly | under 1 min | 10:00 | 10:00 |"]
        );
    }

    #[test]
    fn stored_text_cannot_break_the_table_or_add_markdown() {
        let hostile = "a|b `c` [d](e) <f> *g* _h_ ~i~\r\n## j \\| k \\";
        let section = computed_section(&day(&[("we|rd_app", hostile, 5)]), CFG, PARIS);
        assert_eq!(
            rows(&section),
            [
                "| we\\|rd\\_app | a\\|b \\`c\\` \\[d\\](e) \\<f\\> \\*g\\* \\_h\\_ \\~i\\~ ## j \
              \\\\\\| k \\\\ | 5 min | 10:00 | 10:04 |"
            ]
        );
        // The cut counts stored characters, so it never splits an escape.
        let section = computed_section(&day(&[("Code", &"|".repeat(200), 5)]), CFG, PARIS);
        assert_eq!(
            rows(&section),
            [format!(
                "| Code | {} | 5 min | 10:00 | 10:04 |",
                "\\|".repeat(80)
            )]
        );
    }

    #[test]
    fn dates_show_only_when_the_local_date_changes() {
        // 22:30 to 00:30 UTC: two dates in UTC, one in Kolkata.
        let late = NINE_UTC + 13 * 60 * MIN + 30 * MIN;
        let mut frames = run(1, 120, "Code", "a");
        for (n, frame) in frames.iter_mut().enumerate() {
            frame.captured_at = late + n as i64 * MIN;
        }
        let utc = computed_section(&frames, CFG, Some("UTC"));
        assert_eq!(
            rows(&utc),
            ["| Code | a | 1 h 59 min | 2026-12-29 22:30 | 2026-12-30 00:29 |"]
        );
        let kolkata = computed_section(&frames, CFG, Some("Asia/Kolkata"));
        assert_eq!(
            rows(&kolkata),
            ["| Code | a | 1 h 59 min | 04:00 | 05:59 |"]
        );
    }

    #[test]
    fn local_clock_uses_the_zone_and_survives_a_dst_day() {
        assert_eq!(local_clock(NINE_UTC, PARIS, false), "10:00");
        assert_eq!(local_clock(NINE_UTC, PARIS, true), "2026-12-29 10:00");
        // Paris, 2026-10-25: 02:30 happens twice, an hour apart.
        let first = 1_792_888_200_000;
        for at in [first, first + 60 * MIN] {
            assert_eq!(local_clock(at, PARIS, true), "2026-10-25 02:30");
        }
        // Paris, 2026-03-29: 01:59 is followed by 03:00.
        let before = 1_774_745_940_000;
        assert_eq!(local_clock(before, PARIS, true), "2026-03-29 01:59");
        assert_eq!(local_clock(before + MIN, PARIS, true), "2026-03-29 03:00");
        // An unknown zone reads as the PC's zone.
        assert_eq!(
            local_clock(NINE_UTC, Some("Nowhere/Land"), true),
            local_clock(NINE_UTC, None, true)
        );
        // Outside the calendar there is no clock time to show, and nothing panics.
        assert_eq!(local_clock(i64::MAX, PARIS, true), "unknown time");
    }

    #[test]
    fn time_across_the_repeated_hour_is_elapsed_time() {
        // Paris, 2026-10-25, 02:30 summer time to 02:30 winter time.
        let mut frames = run(0, 61, "Code", "a");
        for (n, frame) in frames.iter_mut().enumerate() {
            frame.captured_at = 1_792_888_200_000 + n as i64 * MIN;
        }
        assert_eq!(
            rows(&computed_section(&frames, CFG, PARIS)),
            ["| Code | a | 1 h 00 min | 02:30 | 02:30 |"]
        );
    }

    #[test]
    fn a_day_of_600_windows_stays_in_few_groups() {
        let apps = ["Code", "chrome", "explorer", "slack"];
        let mut frames = Vec::new();
        for n in 0..600_i64 {
            let app = apps[(n % 4) as usize];
            for step in 0..2 {
                let id = n * 2 + step;
                frames.push(frame(id, id * 40_000, app, &format!("window {n}")));
            }
        }
        // At most three windows and one shared group per app.
        let groups = window_groups(&frames, CFG);
        assert_eq!(groups.len(), 4);
        let low_minimum = FactsConfig {
            group_min_ms: 0,
            ..CFG
        };
        let groups = window_groups(&frames, low_minimum);
        assert_eq!(groups.len(), 16);
        let held: usize = groups.iter().map(|g| g.frames.len()).sum();
        assert_eq!(held, 1_200);
        let picked = select_frames(groups, 60);
        assert_eq!(picked.iter().map(|g| g.frames.len()).sum::<usize>(), 60);
        assert_eq!(
            rows(&computed_section(&frames, low_minimum, PARIS)).len(),
            16
        );
    }

    #[test]
    fn a_week_folds_rows_under_five_minutes_into_one_line() {
        let frames = day(&[
            ("Code", "a", 6),
            ("Code", "b", 5),
            ("chrome", "c", 4),
            ("slack", "d", 3),
        ]);
        let section = weekly_computed_section(&frames, CFG, PARIS);
        assert_eq!(rows(&section).len(), 2, "{section}");
        assert!(!section.contains("chrome") && !section.contains("slack"));
        assert!(section.ends_with("|\n\n2 rows under 5 min are not listed; together about 7 min."));
        // A day lists them all.
        assert_eq!(rows(&computed_section(&frames, CFG, PARIS)).len(), 4);

        let one = weekly_computed_section(&day(&[("Code", "a", 6), ("slack", "d", 3)]), CFG, PARIS);
        assert!(
            one.ends_with("1 row under 5 min is not listed; together about 3 min."),
            "{one}"
        );
        // Half a minute reads "under 1 min", without "about".
        let mut frames = day(&[("Code", "a", 6), ("slack", "d", 1)]);
        let last = frames.len() - 1;
        frames[last].captured_at -= MIN / 2;
        let short = weekly_computed_section(&frames, CFG, PARIS);
        assert!(short.ends_with("; together under 1 min."), "{short}");
        // Nothing to fold, or nothing left to list: the table as it is.
        for spans in [
            &[("Code", "a", 6)][..],
            &[("Code", "a", 4), ("slack", "d", 3)],
        ] {
            let frames = day(spans);
            assert_eq!(
                weekly_computed_section(&frames, CFG, PARIS),
                computed_section(&frames, CFG, PARIS)
            );
        }
    }

    /// The two readings of "left out" must agree, or a day with something to read is reported empty.
    #[test]
    fn a_capture_is_left_out_exactly_when_it_has_no_group() {
        for app in [
            "LockApp",
            "SearchHost",
            "ShellHost",
            "StartMenuExperienceHost",
            " ",
            "Code",
        ] {
            for frame in [frame(1, 0, app, "a"), other_screen(1, 0, app, "a")] {
                let grouped = !window_groups(std::slice::from_ref(&frame), CFG).is_empty();
                assert_eq!(is_left_out(&frame), !grouped, "{app} {:?}", frame.focus);
            }
        }
    }
}
