//! Read Claude Desktop's local Code sessions and navigate through its native UI.
use crate::{
    antigravity::navigation::{accessible_title_matches, elements, invoke},
    data::{Activity, Catalog, Row},
    host::{cached_document_route, focus, CachedElements},
    replies::{excerpt, Preview},
    tags::{Kind, Tag},
    State, Stop,
};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant, SystemTime},
};
use windows::{
    core::{BSTR, PWSTR, VARIANT},
    Win32::{
        Foundation::*,
        System::{Com::*, Threading::*},
        UI::{Accessibility::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

const PREFIX: &str = "claude:";
const REVERSE_CHUNK: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 128 * 1024 * 1024;

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn id(key: &str) -> Option<&str> {
    key.strip_prefix(PREFIX)
        .filter(|value| value.strip_prefix("local_").is_some_and(uuid))
}

fn route_id(url: &str) -> Option<&str> {
    url.strip_prefix("https://claude.ai/epitaxy/")?
        .split(['?', '#'])
        .next()
        .filter(|value| value.strip_prefix("local_").is_some_and(uuid))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub period: &'static str,
    pub remaining: u8,
    pub detail: String,
    pub reset_at: Option<i64>,
    pub stale: bool,
    pub(crate) observed_at: Option<i64>,
}

impl Usage {
    pub fn reset_fraction(&self, window_seconds: f64) -> Option<f64> {
        let until_reset = || self.reset_at.map(|at| at as f64 - crate::now());
        let seconds = if self.observed_at.is_some() {
            until_reset()
        } else {
            self.reset_seconds().map(|seconds| seconds as f64).or_else(until_reset)
        };
        seconds.map(|seconds| (seconds / window_seconds).clamp(0., 1.))
    }

    fn reset_seconds(&self) -> Option<u64> {
        let (_, detail) = self.detail.split_once(" · Resets in ")?;
        Self::parse_reset_seconds(detail)
    }

    fn parse_reset_seconds(detail: &str) -> Option<u64> {
        let duration = detail.split(['(', '·']).next()?.trim();
        if duration.is_empty() { return None; }
        let mut seconds = 0u64;
        let mut rest = duration;
        while !rest.is_empty() {
            let first_unit = rest.bytes().position(|byte| !byte.is_ascii_digit())?;
            let (digits, unit) = rest.split_at(first_unit);
            let quantity = digits.parse::<u64>().ok()?;
            let multiplier = match unit.as_bytes()[0] {
                b'd' => 86_400, b'h' => 3600, b'm' => 60, b's' => 1, _ => return None,
            };
            seconds = seconds.saturating_add(quantity.saturating_mul(multiplier));
            rest = unit[1..].trim_start();
        }
        Some(seconds)
    }

    fn capture_reset(&mut self, at: i64, previous: Option<&Usage>) {
        use chrono::{Datelike, Local, NaiveDateTime, NaiveTime};
        let Some(seconds) = self.reset_seconds().filter(|seconds| *seconds > 0 && *seconds <= 7 * 86400) else {
            return;
        };
        let estimate = at + seconds as i64;
        let exact = self.detail.split_once('(').and_then(|(_, tail)| tail.split_once(')'))
            .and_then(|(hint, _)| {
                let local = chrono::DateTime::from_timestamp(estimate, 0)?.with_timezone(&Local);
                let date = if let Ok(time) = NaiveTime::parse_from_str(hint, "%H:%M") {
                    local.date_naive().and_time(time)
                } else {
                    NaiveDateTime::parse_from_str(&format!("{} {hint}", local.year()), "%Y %m/%d %H:%M").ok()?
                };
                let nearest = date.and_local_timezone(Local).earliest()?.timestamp();
                (nearest > at && (nearest - estimate).abs() <= 3600).then_some(nearest)
            });
        self.reset_at = exact.or_else(|| {
            previous.and_then(|usage| usage.reset_at)
                .filter(|old| *old > at && (*old - estimate).abs() <= 120)
        }).or(Some(estimate));
    }
}

fn usage(name: &str) -> Option<Usage> {
    let (head, detail) = name.split_once(" · ")?;
    let (window, percent) = head.split_once(' ')?;
    let period = match window {
        "5h" => "5h",
        "7D" | "7d" => "7d",
        _ => return None,
    };
    if !detail.starts_with("Resets in ") {
        return None;
    }
    // The old widget can continue advertising an already expired window.
    if detail.strip_prefix("Resets in ").and_then(Usage::parse_reset_seconds) == Some(0) {
        return None;
    }
    let remaining: u8 = percent.strip_suffix('%')?.parse().ok()?;
    (remaining <= 100).then(|| Usage {
        period,
        remaining,
        detail: name.into(),
        ..Usage::default()
    })
}

fn native_period(label: &str) -> Option<&'static str> {
    match label.trim() {
        "5-hour limit" => Some("5h"),
        "Weekly · all models" => Some("7d"),
        _ => None,
    }
}

fn native_usage(period: &'static str, used: f64, reset: &str, at: i64) -> Option<Usage> {
    if !(0. ..=100.).contains(&used) { return None; }
    let remaining = 100 - used.round() as u8;
    let mut detail = format!("{period} · {remaining}% remaining");
    if !reset.is_empty() { detail.push_str(&format!(" · {reset}")); }
    Some(Usage { period, remaining, detail, reset_at: native_reset(reset, period, at),
        observed_at: Some(at / 60 * 60), ..Usage::default() })
}

fn native_badge(text: &str, at: i64) -> Option<Usage> {
    let (label, usage) = text.strip_prefix("Usage: ")?.split_once(": ")?;
    let (percent, reset) = usage.split_once(", ").unwrap_or((usage, ""));
    native_usage(native_period(label)?, percent.strip_suffix('%')?.parse().ok()?, reset, at)
}

fn native_reset(text: &str, period: &str, at: i64) -> Option<i64> {
    use chrono::{DateTime, Days, Local, NaiveTime, Weekday};
    let text = text.strip_prefix("Resets ")?;
    let limit = if period == "5h" { 5 * 3600 } else { 7 * 86_400 };
    if let Some(duration) = text.strip_prefix("in ") {
        let seconds = Usage::parse_reset_seconds(duration)?;
        return (seconds > 0 && seconds <= limit as u64).then(|| at + seconds as i64);
    }
    let local = DateTime::from_timestamp(at, 0)?.with_timezone(&Local);
    let (weekday, clock) = text.split_once(' ')
        .and_then(|(day, clock)| Some((day.parse::<Weekday>().ok()?, clock)))
        .map_or((None, text), |(day, clock)| (Some(day), clock));
    let clock = clock.trim_start_matches("today ").trim_start_matches("at ");
    let time = ["%I:%M %p", "%H:%M"].into_iter().find_map(|f| NaiveTime::parse_from_str(clock, f).ok())?;
    (0..=7).filter_map(|days| {
        use chrono::Datelike;
        let day = local.date_naive().checked_add_days(Days::new(days))?;
        if weekday.is_some_and(|wanted| day.weekday() != wanted) { return None; }
        day.and_time(time).and_local_timezone(Local).earliest().map(|time| time.timestamp())
    }).find(|&time| time > at && time - at <= limit)
}

fn native_panel<'a>(items: impl IntoIterator<Item = (&'a str, Option<f64>)>, at: i64) -> Vec<Usage> {
    let mut found = Vec::new();
    let mut row = None;
    let mut reset = "";
    for (label, value) in items {
        if let Some(used) = value {
            if let Some(period) = native_period(label) {
                if let Some(usage) = native_usage(period, used, if row == Some(period) { reset } else { "" }, at) {
                    found.push(usage);
                }
            }
            row = None;
            reset = "";
        } else if let Some(period) = native_period(label) {
            row = Some(period);
            reset = "";
        } else if label.starts_with("Resets ") || label == "Starts with your first message" {
            reset = label;
        }
    }
    found
}

fn retain_native_usage(current: &mut Vec<Usage>, previous: &[Usage], at: i64) {
    for item in previous {
        if current.iter().any(|value| value.period == item.period)
            || !item.observed_at.is_some_and(|seen| (0..900).contains(&(at - seen)))
            || item.reset_at.is_some_and(|reset| reset <= at)
        {
            continue;
        }
        let mut last = item.clone();
        last.stale = true;
        current.push(last);
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Desktop {
    pub hwnd: isize,
    pub conversation: Option<String>,
    pub label: String,
    pub slot: Option<[i32; 4]>,
    pub usage: Vec<Usage>,
    pub speed: Option<String>,
    pub totals: Option<String>,
    header_width: i32,
    waiting: bool,
    running: bool,
    speed_running: bool,
    sidebar_waiting: Vec<String>,
    sidebar_running: Vec<String>,
}

#[derive(Default)]
pub struct View {
    pub detected: bool,
    pub available: bool,
    pub revision: u64,
    pub rows: Vec<Row>,
    pub desktops: Vec<Desktop>,
    pub observer_error: String,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SpawnedFrom {
    btw: bool,
    side_session: bool,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Session {
    session_id: String,
    cli_session_id: String,
    history_only_cli_session_id: Option<String>,
    prior_cli_session_ids: Vec<String>,
    forked_from_session_id: Option<String>,
    spawned_from: Option<SpawnedFrom>,
    title: String,
    cwd: String,
    model: String,
    effort: String,
    last_activity_at: f64,
    last_turn_edge_at: f64,
    latest_user_frame_at: Option<f64>,
    error_at: Option<f64>,
    created_at: f64,
    completed_turns: Option<u64>,
    is_archived: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct MobileSession {
    session_id: String,
    bridge_session_ids: Option<Vec<String>>,
    remote_control_user_enabled: Option<bool>,
    remote_control_spawn: Option<RemoteControlSpawn>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteControlSpawn {
    ccr_session_id: Option<String>,
}

impl MobileSession {
    fn mobile_session_id(&self) -> Option<&str> {
        if self.remote_control_user_enabled == Some(false) { return None; }
        let valid = |id: &str| {
            id.strip_prefix("session_").or_else(|| id.strip_prefix("cse_")).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.len() <= 128
                    && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            })
        };
        if let Some(id) = self.remote_control_spawn.as_ref()
            .and_then(|spawn| spawn.ccr_session_id.as_deref()).filter(|id| valid(id))
        {
            return Some(id);
        }
        let mut bridges = self.bridge_session_ids.as_deref()?.iter().map(String::as_str);
        let id = bridges.next()?;
        (valid(id) && bridges.all(|other| other == id)).then_some(id)
    }
}

fn stores() -> Vec<PathBuf> {
    let mut stores = Vec::new();
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local).join("Claude-Data");
        if let Ok(dirs) = fs::read_dir(base) {
            stores.extend(
                dirs.flatten()
                    .filter(|entry| {
                        entry.file_name().to_string_lossy().starts_with("claude_")
                            && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    })
                    .map(|entry| entry.path().join("claude-code-sessions")),
            );
        }
    }
    if let Some(path) = env::var_os("APPDATA") {
        stores.push(PathBuf::from(path).join("Claude/claude-code-sessions"));
    }
    stores.retain(|path| path.is_dir());
    stores
}

fn directories(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

fn session_files(stores: &[PathBuf]) -> impl Iterator<Item = (String, PathBuf)> + '_ {
    stores
        .iter()
        .flat_map(|root| directories(root))
        .flat_map(|org| directories(&org))
        .flat_map(|profile| fs::read_dir(profile).into_iter().flatten())
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let native = name.to_str()?.strip_suffix(".json")?;
            if !native.strip_prefix("local_").is_some_and(uuid)
                || !entry.file_type().ok()?.is_file()
            {
                return None;
            }
            Some((native.into(), entry.path()))
        })
}

fn read_session_file<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 256 * 1024 { return None; }
    serde_json::from_slice(&bytes).ok()
}

fn read_session(native: &str, path: &Path) -> Option<Session> {
    let session: Session = read_session_file(path)?;
    (session.session_id == native).then_some(session)
}

fn sessions(stores: &[PathBuf]) -> HashMap<String, Session> {
    session_files(stores)
        .filter_map(|(native, path)| Some((native.clone(), read_session(&native, &path)?)))
        .collect()
}

fn unique_session_file(native: &str) -> Option<PathBuf> {
    let roots = stores();
    let mut paths = session_files(&roots).filter(|(id, _)| id == native);
    let (_, path) = paths.next()?;
    paths.next().is_none().then_some(path)
}

pub(crate) fn reply_directory(native: &str) -> Option<String> {
    Some(read_session(native, &unique_session_file(native)?)?.cwd)
}

pub(crate) fn mobile_session_id(native: &str) -> Option<String> {
    let path = unique_session_file(native)?;
    let session: MobileSession = read_session_file(&path)?;
    (session.session_id == native).then_some(())?;
    session.mobile_session_id().map(str::to_owned)
}

#[derive(Default)]
struct SessionIndex(HashMap<PathBuf, ((u64, SystemTime), Session)>);

impl SessionIndex {
    fn refresh(&mut self, stores: &[PathBuf], force: bool) -> HashMap<String, Session> {
        let mut visible = HashSet::new();
        let sessions = session_files(stores).filter_map(|(native, path)| {
            let metadata = path.metadata().ok()?;
            let stamp = (metadata.len(), metadata.modified().ok()?);
            visible.insert(path.clone());
            if force || self.0.get(&path).is_none_or(|(previous, _)| *previous != stamp) {
                let session = read_session(&native, &path)?;
                self.0.insert(path.clone(), (stamp, session));
            }
            self.0.get(&path).map(|(_, session)| (native, session.clone()))
        }).collect();
        self.0.retain(|path, _| visible.contains(path));
        sessions
    }
}

fn transcripts() -> HashMap<String, PathBuf> {
    let mut roots: Vec<_> = env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join(".claude"))
        .into_iter()
        .collect();
    roots.extend(
        env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()),
    );
    let mut found = HashMap::new();
    for root in roots {
        for directory in directories(&root.join("projects")) {
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                if let Some(id) = path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .filter(|id| uuid(id))
                {
                    found.insert(id.into(), path);
                }
            }
        }
    }
    found
}

fn visible_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.into();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_non_dialogue_prefix(line: &[u8]) -> bool {
    let Some(start) = line.iter().position(|byte| !byte.is_ascii_whitespace()) else {
        return true;
    };
    let Some(rest) = line[start..].strip_prefix(b"{\"type\":\"") else {
        return false;
    };
    !(rest.starts_with(b"user\"")
        || rest.starts_with(b"assistant\"")
        || rest.starts_with(b"last-prompt\""))
}

fn scan_transcript_reverse(
    path: &Path,
    max_scan: u64,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> Result<()> {
    let mut file = fs::File::open(path)?;
    let mut remaining = file.metadata()?.len();
    let floor = remaining.saturating_sub(max_scan);
    let mut tail: Vec<u8> = Vec::new();
    let mut tail_oversized = false;
    while remaining > floor {
        let read_len = ((remaining - floor) as usize).min(REVERSE_CHUNK);
        remaining -= read_len as u64;
        file.seek(SeekFrom::Start(remaining))?;
        let mut buf = vec![0u8; read_len];
        file.read_exact(&mut buf)?;
        let mut end = buf.len();
        while let Some(pos) = buf[..end].iter().rposition(|&byte| byte == b'\n') {
            let seg = &buf[pos + 1..end];
            if !tail_oversized {
                if tail.is_empty() {
                    if !seg.is_empty() && visit(seg) {
                        return Ok(());
                    }
                } else if seg.len() + tail.len() <= MAX_LINE_BYTES {
                    let mut combined = Vec::with_capacity(seg.len() + tail.len());
                    combined.extend_from_slice(seg);
                    combined.extend_from_slice(&tail);
                    if visit(&combined) {
                        return Ok(());
                    }
                }
            }
            tail.clear();
            tail_oversized = false;
            end = pos;
        }
        let seg = &buf[..end];
        if !tail_oversized && !seg.is_empty() {
            if seg.len() + tail.len() > MAX_LINE_BYTES {
                tail.clear();
                tail_oversized = true;
            } else {
                let mut combined = Vec::with_capacity(seg.len() + tail.len());
                combined.extend_from_slice(seg);
                combined.extend_from_slice(&tail);
                tail = combined;
            }
        }
    }
    if floor == 0 && !tail_oversized && !tail.is_empty() {
        let _ = visit(&tail);
    }
    Ok(())
}

fn strip_tagged_blocks(input: &str, open_prefix: &str, close_tag: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open_prefix) {
        let after_prefix = &rest[start + open_prefix.len()..];
        let is_tag = after_prefix
            .as_bytes()
            .first()
            .is_some_and(|byte| *byte == b'>' || byte.is_ascii_whitespace());
        if !is_tag {
            let split = start + open_prefix.len();
            out.push_str(&rest[..split]);
            rest = after_prefix;
            continue;
        }
        out.push_str(&rest[..start]);
        let Some(open_end) = after_prefix.find('>') else {
            return out;
        };
        let body = &after_prefix[open_end + 1..];
        let Some(close_pos) = body.find(close_tag) else {
            return out;
        };
        rest = &body[close_pos + close_tag.len()..];
    }
    out.push_str(rest);
    out
}

fn unwrap_tag_prefix(input: &str, tag_prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(tag_prefix) {
        let after_prefix = &rest[start + tag_prefix.len()..];
        let is_tag = after_prefix
            .as_bytes()
            .first()
            .is_some_and(|byte| *byte == b'>' || byte.is_ascii_whitespace());
        if !is_tag {
            let split = start + tag_prefix.len();
            out.push_str(&rest[..split]);
            rest = after_prefix;
            continue;
        }
        out.push_str(&rest[..start]);
        let Some(end) = after_prefix.find('>') else {
            rest = "";
            break;
        };
        rest = &after_prefix[end + 1..];
    }
    out.push_str(rest);
    out
}

fn clean_user_text(raw: &str) -> String {
    let without_reminders = strip_tagged_blocks(raw, "<system-reminder", "</system-reminder>");
    let unwrapped = unwrap_tag_prefix(&without_reminders, "<pasted_content");
    let unwrapped = unwrap_tag_prefix(&unwrapped, "</pasted_content");
    let lines: Vec<&str> = unwrapped
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !(trimmed.starts_with("<!-- reply") && trimmed.ends_with("-->"))
        })
        .collect();
    let cleaned = lines.join("\n");
    let text = cleaned.trim();
    const HIDDEN_PREFIXES: &[&str] = &[
        "<local-command-",
        "<command-name>",
        "<command-message>",
        "<task-notification>",
        "<side-sessions-event>",
        "<ci-monitor-event>",
        "<github-webhook-activity>",
        "<fabled-glacier-event>",
    ];
    if text.is_empty()
        || HIDDEN_PREFIXES.iter().any(|prefix| text.starts_with(prefix))
        || matches!(
            text,
            "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
        )
    {
        String::new()
    } else {
        text.to_owned()
    }
}

impl Session {
    fn is_btw_side_chat(&self) -> bool {
        self.spawned_from.as_ref().is_some_and(|spawn| spawn.btw)
    }

    fn transcript<'a>(&'a self, paths: &'a HashMap<String, PathBuf>) -> Option<(&'a str, &'a PathBuf)> {
        std::iter::once(self.cli_session_id.as_str())
            .chain(self.history_only_cli_session_id.as_deref())
            .chain(self.prior_cli_session_ids.iter().rev().map(String::as_str))
            .find_map(|id| paths.get(id).map(|path| (id, path)))
    }

    fn has_pending_turn(&self) -> bool {
        self.latest_user_frame_at.is_some_and(|at| at > self.last_turn_edge_at)
    }

    fn completion_at(&self) -> Option<f64> {
        (self.completed_turns.unwrap_or(0) > 0 && self.last_turn_edge_at > 0.
            && !self.has_pending_turn()).then_some(self.last_turn_edge_at / 1000.)
    }

    fn failure_at(&self) -> Option<f64> {
        self.error_at.filter(|at| *at > 0. && *at + 1000. >= self.last_turn_edge_at)
    }

    fn parent_cli<'a>(&self, records: &'a HashMap<String, Session>) -> Option<&'a str> {
        self.forked_from_session_id.as_ref().and_then(|id| records.get(id))
            .map(|record| record.cli_session_id.as_str()).filter(|id| uuid(id))
    }
}

pub(crate) fn completion_is_current(key: &str, turns: u64, at: f64) -> bool {
    id(key).and_then(|native| read_session(native, &unique_session_file(native)?))
        .is_some_and(|session| !session.is_archived && !session.is_btw_side_chat()
            && session.completed_turns == Some(turns)
            && session.completion_at() == Some(at) && session.failure_at().is_none())
}

fn message(event: &Value) -> Option<(bool, String)> {
    if event["isSidechain"] == true || event["isMeta"] == true || event["isVisibleInTranscriptOnly"] == true {
        return None;
    }
    let role = event["message"]["role"].as_str()?;
    if let Some(kind) = event["type"].as_str() {
        if kind != role {
            return None;
        }
    }
    let user = match role {
        "user" => true, "assistant" => false, _ => return None,
    };
    if user {
        if let Some(kind) = event["origin"]["kind"].as_str() {
            if kind != "human" {
                return None;
            }
        }
        let cleaned = clean_user_text(&visible_text(&event["message"]["content"]));
        if cleaned.is_empty() {
            return None;
        }
        Some((true, cleaned))
    } else {
        let value = visible_text(&event["message"]["content"]);
        if value.trim().is_empty() {
            return None;
        }
        Some((false, value))
    }
}

fn last_prompt_event(event: &Value, cli: &str, parent: Option<&str>) -> Option<String> {
    if event["type"] != "last-prompt" {
        return None;
    }
    let source = event["sessionId"].as_str()?;
    if source != cli && Some(source) != parent {
        return None;
    }
    let cleaned = clean_user_text(event["lastPrompt"].as_str()?);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn preview(path: &Path, cli: &str, parent: Option<&str>, full_reply: bool) -> Result<(String, Preview)> {
    let mut local_prompt = String::new();
    let mut local_answer = String::new();
    let mut local_previous = String::new();
    let mut local_user_after_reply = false;
    let mut parent_prompt = String::new();
    let mut parent_answer = String::new();
    let mut parent_previous = String::new();
    let mut parent_user_after_reply = false;
    let mut fallback_last_prompt = String::new();
    scan_transcript_reverse(path, MAX_SCAN_BYTES, |line| {
        if is_non_dialogue_prefix(line) {
            return false;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        if fallback_last_prompt.is_empty() {
            if let Some(lp) = last_prompt_event(&event, cli, parent) {
                fallback_last_prompt = excerpt(&lp);
                return false;
            }
        }
        let source = event["sessionId"].as_str();
        let Some((user, text)) = message(&event) else {
            return false;
        };
        if source == Some(cli) {
            if user {
                if local_prompt.is_empty() {
                    local_prompt = excerpt(&text);
                    if local_answer.is_empty() {
                        local_user_after_reply = true;
                    }
                }
            } else {
                let reply_text = if full_reply { text.trim().to_owned() } else { excerpt(&text) };
                if !local_user_after_reply && local_answer.is_empty() {
                    local_answer = reply_text;
                } else if local_user_after_reply && local_previous.is_empty() {
                    local_previous = reply_text;
                }
            }
        } else if parent.is_some() && source == parent {
            if user {
                if local_prompt.is_empty() && !local_answer.is_empty() {
                    local_prompt = excerpt(&text);
                } else if parent_prompt.is_empty() {
                    parent_prompt = excerpt(&text);
                    if parent_answer.is_empty() {
                        parent_user_after_reply = true;
                    }
                }
            } else {
                let reply_text = if full_reply { text.trim().to_owned() } else { excerpt(&text) };
                if local_user_after_reply && local_previous.is_empty() {
                    local_previous = reply_text.clone();
                }
                if !parent_user_after_reply && parent_answer.is_empty() {
                    parent_answer = reply_text;
                } else if parent_user_after_reply && parent_previous.is_empty() {
                    parent_previous = reply_text;
                }
            }
        }
        (!local_prompt.is_empty() && (!local_answer.is_empty() || !local_previous.is_empty()))
            || (local_prompt.is_empty()
                && local_answer.is_empty()
                && !parent_prompt.is_empty()
                && (!parent_answer.is_empty() || !parent_previous.is_empty()))
    })?;
    let prompt = if !local_prompt.is_empty() {
        local_prompt
    } else if !parent_prompt.is_empty() {
        parent_prompt
    } else {
        fallback_last_prompt
    };
    let reply = if !local_answer.is_empty() {
        Preview::Text(local_answer)
    } else if !local_previous.is_empty() {
        Preview::Previous(local_previous)
    } else if !parent_answer.is_empty() {
        Preview::Text(parent_answer)
    } else if !parent_previous.is_empty() {
        Preview::Previous(parent_previous)
    } else {
        Preview::Empty
    };
    Ok((prompt, reply))
}

pub fn read_preview(native: &str) -> Result<(String, Preview)> {
    read_exchange(native, false)
}

pub(crate) fn read_full_reply(native: &str) -> Result<(String, Preview)> {
    read_exchange(native, true)
}

fn read_exchange(native: &str, full_reply: bool) -> Result<(String, Preview)> {
    let records = sessions(&stores());
    let session = records.get(native).context("Claude Desktop session unavailable")?;
    let paths = transcripts();
    let (cli, path) = session
        .transcript(&paths)
        .context("Claude Code transcript unavailable")?;
    preview(path, cli, session.parent_cli(&records), full_reply)
}

// The Desktop observer shares the transcript format with hover previews and
// only rereads when the underlying file changes.
#[derive(Default)]
struct ListPrompts(HashMap<String, CachedPrompt>);

struct CachedPrompt {
    path: PathBuf,
    parent: Option<String>,
    stamp: (u64, Option<SystemTime>),
    prompt: String,
}

fn prompt_from_line(line: &[u8], cli: &str, parent: Option<&str>) -> Option<String> {
    if is_non_dialogue_prefix(line) {
        return None;
    }
    let event: Value = serde_json::from_slice(line).ok()?;
    if let Some(text) = last_prompt_event(&event, cli, parent) {
        return Some(crate::replies::prompt_excerpt(&text));
    }
    let source = event["sessionId"].as_str()?;
    if (source != cli && Some(source) != parent) || event["message"]["role"] != "user" {
        return None;
    }
    match message(&event) {
        Some((true, text)) => Some(crate::replies::prompt_excerpt(&text)),
        _ => None,
    }
}

#[cfg(test)]
fn latest_list_prompt(bytes: &[u8], cli: &str, parent: Option<&str>) -> String {
    bytes
        .rsplit(|&byte| byte == b'\n')
        .find_map(|line| prompt_from_line(line, cli, parent))
        .unwrap_or_default()
}

fn scan_latest_list_prompt(path: &Path, cli: &str, parent: Option<&str>) -> Result<String> {
    let mut found = String::new();
    scan_transcript_reverse(path, MAX_SCAN_BYTES, |line| {
        if let Some(prompt) = prompt_from_line(line, cli, parent) {
            found = prompt;
            true
        } else {
            false
        }
    })?;
    Ok(found)
}

impl ListPrompts {
    fn get(&mut self, path: &Path, metadata: &fs::Metadata, cli: &str, parent: Option<&str>, force: bool) -> String {
        let stamp = (metadata.len(), metadata.modified().ok());
        let cached = self.0.get(cli).filter(|cached| cached.path == path && cached.parent.as_deref() == parent);
        if let Some(cached) = cached.filter(|cached| !force && cached.stamp == stamp) {
            return cached.prompt.clone();
        }
        let Ok(mut prompt) = scan_latest_list_prompt(path, cli, parent) else {
            return cached.map(|cached| cached.prompt.clone()).unwrap_or_default();
        };
        if prompt.is_empty() {
            if let Some(cached) = cached.filter(|cached| stamp.0 >= cached.stamp.0) {
                prompt.clone_from(&cached.prompt);
            }
        }
        self.0.insert(cli.to_owned(), CachedPrompt {
            path: path.to_owned(), parent: parent.map(str::to_owned), stamp, prompt: prompt.clone(),
        });
        prompt
    }
}

fn normalize_title(title: &str) -> String {
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn rows(
    records: &HashMap<String, Session>,
    paths: &HashMap<String, PathBuf>,
    desktops: &[Desktop],
    previous: &[Row],
    previous_turns: &HashMap<String, u64>,
    foreground: isize,
    prompts: &mut ListPrompts,
    force: bool,
) -> Vec<Row> {
    let previous: HashMap<_, _> = previous.iter().map(|row| (row.id.as_str(), row)).collect();
    let visible_records: Vec<_> = records
        .values()
        .filter(|record| {
            let key = format!("{PREFIX}{}", record.session_id);
            let open_in_desktop = desktops
                .iter()
                .any(|desktop| desktop.conversation.as_deref() == Some(&key));
            !record.is_archived && (!record.is_btw_side_chat() || open_in_desktop)
        })
        .collect();
    let mut title_counts: HashMap<String, usize> = HashMap::new();
    for record in &visible_records {
        let norm = normalize_title(&record.title);
        if !norm.is_empty() {
            *title_counts.entry(norm).or_insert(0) += 1;
        }
    }
    let mut result: Vec<_> = visible_records
        .into_iter()
        .map(|record| {
            let key = format!("{PREFIX}{}", record.session_id);
            let desktop = desktops
                .iter()
                .find(|desktop| desktop.conversation.as_deref() == Some(&key));
            let norm_title = normalize_title(&record.title);
            let is_unique_title = !norm_title.is_empty() && title_counts.get(&norm_title) == Some(&1);
            let sidebar_waiting = is_unique_title
                && desktops.iter().any(|d| {
                    d.sidebar_waiting
                        .iter()
                        .any(|title| normalize_title(title) == norm_title)
                });
            let sidebar_running = is_unique_title
                && desktops.iter().any(|d| {
                    d.sidebar_running
                        .iter()
                        .any(|title| normalize_title(title) == norm_title)
                });
            let failure = record.failure_at();
            let state = match desktop {
                Some(d) if d.waiting => "Waiting",
                _ if sidebar_waiting => "Waiting",
                Some(d) if d.running => "Busy",
                _ if sidebar_running => "Busy",
                _ if failure.is_some() => "Failed",
                Some(d) if d.speed_running && record.has_pending_turn() => "Busy",
                _ if record.has_pending_turn() => "Unknown",
                _ if record.completed_turns.unwrap_or(0) > 0 => "Done",
                _ => "Unknown",
            };
            let (disk_bytes, prompt) = record.transcript(paths)
                .and_then(|(cli, path)| Some((cli, path, fs::metadata(path).ok()?)))
                .map(|(cli, path, metadata)| (
                    Some(metadata.len()),
                    prompts.get(path, &metadata, cli, record.parent_cli(records), force),
                )).unwrap_or_default();
            let last_at = (record.last_activity_at > 0.).then_some(record.last_activity_at / 1000.);
            let project = Path::new(&record.cwd)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let viewed = desktops.iter().any(|desktop|
                desktop.hwnd == foreground && desktop.conversation.as_deref() == Some(&key));
            let is_unread = unread_result(previous.get(key.as_str()).copied(),
                previous_turns.get(&record.session_id).copied(), record.completed_turns, viewed);
            let completion = record.completion_at().filter(|_| state == "Done");
            Row {
                id: key,
                label: if record.title.trim().is_empty() {
                    "Claude Code".into()
                } else {
                    record.title.clone()
                },
                state: state.into(),
                claude_completed_turns: record.completed_turns,
                is_unread: Some(is_unread),
                disk_bytes,
                prompt,
                execution: crate::telemetry::Execution {
                    model: record.model.clone(),
                    effort: record.effort.clone(),
                    service_tier: None,
                },
                tags: (!project.is_empty())
                    .then(|| Tag {
                        key: format!("project:claude:{}", record.cwd),
                        label: project.into(),
                        kind: Kind::Project,
                        color: 0,
                    })
                    .into_iter()
                    .collect(),
                updated_at: last_at.unwrap_or_default(),
                total_seconds: last_at
                    .filter(|_| record.created_at > 0.)
                    .map(|t| (t - record.created_at / 1000.).max(0.)),
                activity: Activity {
                    last_at: failure.filter(|_| state == "Failed").map(|at| at / 1000.).or(completion).or(last_at),
                    last_kind: if completion.is_some() {
                        "completed".into()
                    } else {
                        "response".into()
                    },
                    ..Default::default()
                },
                ..Default::default()
            }
        })
        .collect();
    result.sort_by(|a, b| {
        b.updated_at
            .total_cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    result
}

fn unread_result(previous: Option<&Row>, previous_turns: Option<u64>, turns: Option<u64>, viewed: bool) -> bool {
    !viewed && (previous.is_some_and(|row| row.is_unread == Some(true))
        || previous_turns.zip(turns).is_some_and(|(before, after)| after > before))
}

fn windows() -> Vec<isize> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool()
            || GetWindowTextLengthW(hwnd) == 0
            || GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid())
        {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok()
            {
                let file = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
                if (file.contains(r"\windowsapps\claude_") && file.ends_with(r"\app\claude.exe"))
                    || file.ends_with(r"\anthropicclaude\claude.exe")
                    || file.ends_with(r"\programs\claude\claude.exe")
                {
                    (*(data.0 as *mut Vec<isize>)).push(hwnd.0 as isize);
                }
            }
            let _ = CloseHandle(process);
        }
        true.into()
    }
    let mut found = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

fn unique_conversation(mut docs: impl Iterator<Item = (String, String)>) -> Option<(String, String)> {
    let first = docs.next()?;
    docs.all(|(id, _)| id == first.0).then_some(first)
}

fn conversation_label(name: &str) -> String {
    name.strip_suffix(" - Claude Code").unwrap_or(name).to_owned()
}

unsafe fn current(ui: &IUIAutomation, root: &IUIAutomationElement) -> Option<(String, String)> {
    unique_conversation(elements(ui, root, UIA_DocumentControlTypeId)
        .ok()?
        .filter_map(|doc| {
            if doc.CurrentIsOffscreen().ok()?.as_bool() {
                return None;
            }
            let value = doc
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()?
                .CurrentValue()
                .ok()?
                .to_string();
            let id = route_id(&value)?.to_string();
            let name = doc.CurrentName().ok()?.to_string();
            Some((id, conversation_label(&name)))
        }))
}

struct DesktopQueries {
    documents: CachedElements,
    buttons: CachedElements,
    quota_panel: Option<(IUIAutomationCondition, CachedElements)>,
}

impl DesktopQueries {
    unsafe fn new(ui: &IUIAutomation) -> Result<Self> {
        let quota_panel = (|| -> Result<_> {
            let name = VARIANT::from(BSTR::from("Usage limits"));
            let named = ui.CreatePropertyCondition(UIA_NamePropertyId, &name)?;
            let group = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_GroupControlTypeId.0))?;
            let entries = CachedElements::new(ui, &[UIA_TextControlTypeId, UIA_ProgressBarControlTypeId],
                &[UIA_NamePropertyId, UIA_IsOffscreenPropertyId, UIA_ControlTypePropertyId, UIA_RangeValueValuePropertyId])?;
            Ok((ui.CreateAndCondition(&named, &group)?, entries))
        })().ok();
        Ok(Self {
            documents: CachedElements::new(ui, &[UIA_DocumentControlTypeId],
                &[UIA_IsOffscreenPropertyId, UIA_NamePropertyId, UIA_ValueValuePropertyId])
                .context("Claude document properties")?,
            buttons: CachedElements::new(ui, &[UIA_ButtonControlTypeId, UIA_HyperlinkControlTypeId],
                &[UIA_NamePropertyId, UIA_IsOffscreenPropertyId, UIA_ExpandCollapseExpandCollapseStatePropertyId])
                .context("Claude button properties")?,
            quota_panel,
        })
    }

    unsafe fn read_quota_panel(&self, root: &IUIAutomationElement, at: i64) -> Option<Vec<Usage>> {
        let (condition, entries) = self.quota_panel.as_ref()?;
        let group = root.FindFirst(TreeScope_Descendants, condition).ok()?;
        let rows: Vec<_> = entries.find(&group).ok()?.filter_map(|item| {
            if item.CachedIsOffscreen().ok()?.as_bool() { return None; }
            let name = item.CachedName().ok()?.to_string();
            let value = if item.CachedControlType().ok()? == UIA_ProgressBarControlTypeId {
                let value = item.GetCachedPropertyValueEx(UIA_RangeValueValuePropertyId, true).ok()?;
                Some(f64::try_from(&value).ok()?)
            } else { None };
            Some((name, value))
        }).collect();
        Some(native_panel(rows.iter().map(|(name, value)| (name.as_str(), *value)), at))
    }
}

unsafe fn window_snapshot(hwnd: isize, previous: Option<&Desktop>) -> Desktop {
    let mut result = Desktop { hwnd, ..Default::default() };
    if !crate::host::shown(hwnd) {
        if let Some(previous) = previous {
            retain_native_usage(&mut result.usage, &previous.usage, crate::now() as i64);
        }
        return result;
    }
    if let Some(frame) = crate::host::bounds(hwnd) {
        let scale = GetDpiForWindow(HWND(hwnd as *mut _)).max(96) as f32 / 96.;
        result.header_width = ((frame[2]-frame[0]) as f32 / scale).round() as i32;
        result.slot = previous.filter(|p| p.header_width == result.header_width).and_then(|p| p.slot);
    }
    result
}

unsafe fn desktop(
    ui: &IUIAutomation,
    queries: Option<&DesktopQueries>,
    mut desktop: Desktop,
    previous: Option<&Desktop>,
    refresh_slot: bool,
) -> Desktop {
    let hwnd = desktop.hwnd;
    let window = HWND(hwnd as *mut _);
    if desktop.header_width <= 0 {
        return desktop;
    }
    let Ok(root) = ui.ElementFromHandle(window) else {
        return desktop;
    };
    let Some(queries) = queries else {
        if let Some((id, label)) = current(ui, &root) {
            desktop.conversation = Some(format!("{PREFIX}{id}"));
            desktop.label = label;
        }
        return desktop;
    };
    if let Ok(documents) = queries.documents.find(&root) {
        let documents: Vec<_> = documents
            .filter(|doc| doc.CachedIsOffscreen().is_ok_and(|flag| !flag.as_bool()))
            .collect();
        if let Some((id, title)) = unique_conversation(documents.iter().filter_map(|doc| {
            let route = cached_document_route(doc)?;
            Some((route_id(&route)?.to_owned(), conversation_label(&doc.CachedName().ok()?.to_string())))
        })).or_else(|| current(ui, &root)) {
            desktop.conversation = Some(format!("{PREFIX}{id}"));
            desktop.label = title;
        }
        let mut periods = HashSet::new();
        for doc in documents {
            let Ok(name) = doc.CachedName().map(|name| name.to_string()) else {
                continue;
            };
            if let Some(mut usage) = usage(&name).filter(|u| periods.insert(u.period)) {
                let previous = previous.and_then(|d| d.usage.iter().find(|entry| entry.period == usage.period));
                usage.capture_reset(crate::now() as i64, previous);
                desktop.usage.push(usage);
            }
            if desktop.conversation.is_none() {
                continue;
            }
            if let Some(speed) = name
                .split_once(" t/s · Output speed")
                .map(|(speed, _)| speed)
                .filter(|speed| speed.len() <= 32 && speed.contains(" / "))
            {
                desktop.speed = Some(format!("{} t/s", speed.replace(" / ", "/")));
                desktop.speed_running = name.ends_with(" · running");
            }
            if let Some(total) = name
                .strip_prefix("This session: ")
                .filter(|text| text.len() < 80)
            {
                desktop.totals = Some(total.into());
            }
        }
    } else if let Some((id, label)) = current(ui, &root) {
        desktop.conversation = Some(format!("{PREFIX}{id}"));
        desktop.label = label;
    }
    let title_changed = previous.is_none_or(|old| old.conversation != desktop.conversation || old.label != desktop.label);
    if refresh_slot || title_changed || desktop.slot.is_none() {
        if let Some(frame) = crate::host::bounds(hwnd) {
            let scale = GetDpiForWindow(window).max(96) as f64 / 96.;
            if let Ok(slot) = claude_titlebar(ui, &root, frame, scale, desktop.header_width) {
                desktop.slot = Some(slot);
            } else if title_changed {
                desktop.slot = None;
            }
        }
    }
    let at = crate::now() as i64;
    let mut badge = None;
    let mut quota_open = false;
    if let Ok(buttons) = queries.buttons.find(&root) {
        for button in buttons {
            let Ok(name) = button.CachedName().map(|name| name.to_string()) else {
                continue;
            };
            let (running, waiting) = session_status_flags(&name, &desktop.label);
            desktop.running |= running;
            desktop.waiting |= waiting;
            if let Some((base, s_running, s_waiting)) = sidebar_session_status(&name) {
                if s_running && !desktop.sidebar_running.iter().any(|item| item == base) {
                    desktop.sidebar_running.push(base.to_owned());
                }
                if s_waiting && !desktop.sidebar_waiting.iter().any(|item| item == base) {
                    desktop.sidebar_waiting.push(base.to_owned());
                }
            }
            if (name == "Usage" || name.starts_with("Usage: "))
                && button.CachedIsOffscreen().is_ok_and(|offscreen| !offscreen.as_bool())
            {
                badge = badge.or_else(|| native_badge(&name, at));
                quota_open |= button.GetCachedPropertyValueEx(UIA_ExpandCollapseExpandCollapseStatePropertyId, true)
                    .ok().and_then(|state| i32::try_from(&state).ok()) == Some(ExpandCollapseState_Expanded.0);
            }
        }
    }
    let mut native = if quota_open {
        queries.read_quota_panel(&root, at).unwrap_or_default()
    } else {
        Vec::new()
    };
    if let Some(badge) = badge.filter(|badge| !native.iter().any(|item| item.period == badge.period)) {
        native.push(badge);
    }
    desktop.usage.retain(|old| !native.iter().any(|item| item.period == old.period));
    desktop.usage.extend(native);
    if let Some(previous) = previous { retain_native_usage(&mut desktop.usage, &previous.usage, at); }
    desktop.usage.sort_by_key(|u| u.period);
    desktop
}

unsafe fn claude_titlebar(
    ui: &IUIAutomation, root: &IUIAutomationElement, frame: [i32; 4], scale: f64, width: i32,
) -> Result<[i32; 4]> {
    // The Claude Code header lives inside a second desktop document.
    let mut occupied = crate::host::header_controls(ui, root, frame, scale, [1, 37], 2)?;
    ensure!(!occupied.is_empty(), "Claude window header is not ready");
    occupied.push([width.saturating_sub(144), 0, width, 36]);
    let mut slot = crate::host::titlebar_slot(width, &occupied);
    slot[1] = 1;
    slot[3] = 37;
    Ok(slot)
}

fn desktop_uia<T>(work: impl FnOnce(&IUIAutomation) -> Result<T>) -> Result<T> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(anyhow::Error::from)
                .and_then(|ui| work(&ui));
        CoUninitialize();
        result
    }
}

#[derive(Default)]
struct DesktopAutomation {
    com_ready: bool,
    ui: Option<IUIAutomation>,
    queries: Option<DesktopQueries>,
    retry_at: Option<Instant>,
    error: String,
}

impl DesktopAutomation {
    unsafe fn refresh(&mut self, now: Instant) {
        if self.queries.is_some() || self.retry_at.is_some_and(|retry| now < retry) {
            return;
        }
        let result = (|| -> Result<()> {
            if !self.com_ready {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok().context("Claude COM initialization")?;
                self.com_ready = true;
            }
            if self.ui.is_none() {
                self.ui = Some(CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .context("Claude UI Automation initialization")?);
            }
            self.queries = Some(DesktopQueries::new(self.ui.as_ref().unwrap())
                .context("Claude cached window queries")?);
            Ok(())
        })();
        self.error = result.err().map_or_else(String::new, |error| format!("{error:#}"));
        self.retry_at = Some(now + Duration::from_secs(12));
    }
}

impl Drop for DesktopAutomation {
    fn drop(&mut self) {
        drop(self.queries.take());
        drop(self.ui.take());
        if self.com_ready { unsafe { CoUninitialize() }; }
    }
}

pub fn start(state: &State, stop: &Stop) -> Option<thread::JoinHandle<()>> {
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new()
        .name("claude-desktop".into())
        .spawn(move || {
            let mut automation = DesktopAutomation::default();
            let mut last = Arc::new(View::default());
            let mut slot_due = Instant::now();
            let mut background_due = Instant::now();
            let mut projects = HashMap::new();
            let mut projects_due = Instant::now();
            let mut prompts = ListPrompts::default();
            let mut records_index = SessionIndex::default();
            let mut completed_turns = HashMap::new();
            let mut last_refresh = 0;
            while !stop.load(Ordering::Relaxed) {
                let (enabled, refresh) = {
                    let shared = state.lock().unwrap();
                    (shared.claude_enabled, shared.provider_list_refresh)
                };
                let forced = last_refresh != refresh;
                last_refresh = refresh;
                let roots = stores();
                let handles = if enabled { windows() } else { Vec::new() };
                let detected = !roots.is_empty() || !handles.is_empty();
                let now = Instant::now();
                if !handles.is_empty() {
                    unsafe { automation.refresh(now); }
                }
                let refresh_slot = now >= slot_due;
                if refresh_slot {
                    slot_due = now + Duration::from_secs(20);
                }
                let refresh_background = forced || now >= background_due;
                if refresh_background { background_due = now + Duration::from_secs(18); }
                let foreground = unsafe { GetForegroundWindow() }.0 as isize;
                let desktops: Vec<_> = handles
                    .into_iter()
                    .map(|hwnd| {
                        let before = last.desktops.iter().find(|previous| previous.hwnd == hwnd);
                        let snapshot = unsafe { window_snapshot(hwnd, before) };
                        if let Some(cached) = before.filter(|cached| {
                            hwnd != foreground && !refresh_background && !cached.running && !cached.waiting
                                && cached.sidebar_running.is_empty() && cached.sidebar_waiting.is_empty()
                                && snapshot.slot.is_some() && cached.header_width == snapshot.header_width
                        }) {
                            return cached.clone();
                        }
                        unsafe {
                            match automation.ui.as_ref() {
                                Some(ui) => desktop(ui, automation.queries.as_ref(), snapshot, before, refresh_slot || refresh_background),
                                None => snapshot,
                            }
                        }
                    })
                    .collect();
                if enabled && detected && (forced || Instant::now() >= projects_due) {
                    projects = transcripts();
                    projects_due = Instant::now() + Duration::from_secs(10);
                }
                let available = enabled && !roots.is_empty();
                let new_rows = if available {
                    let records = records_index.refresh(&roots, forced);
                    let active: HashSet<_> = records.values().filter(|s| !s.is_archived)
                        .map(|s| s.cli_session_id.as_str()).collect();
                    prompts.0.retain(|id, _| active.contains(id.as_str()));
                    let foreground_confirmed = unsafe { GetForegroundWindow() }.0 as isize == foreground;
                    let rows = rows(&records, &projects, &desktops, &last.rows, &completed_turns,
                        if foreground_confirmed { foreground } else { 0 }, &mut prompts, forced);
                    completed_turns.retain(|id, _| records.contains_key(id));
                    for (id, record) in &records {
                        let known = completed_turns.entry(id.clone()).or_insert(0);
                        if let Some(count) = record.completed_turns { *known = count; }
                    }
                    rows
                } else {
                    prompts.0.clear();
                    records_index.0.clear();
                    completed_turns.clear();
                    Vec::new()
                };
                let rows_changed = new_rows.len() != last.rows.len()
                    || new_rows.iter().zip(&last.rows).any(|(a, b)| {
                        a.id != b.id
                            || a.label != b.label
                            || a.prompt != b.prompt
                            || a.state != b.state
                            || a.updated_at != b.updated_at
                            || a.execution.model != b.execution.model
                            || a.execution.effort != b.execution.effort
                            || a.disk_bytes != b.disk_bytes
                            || a.tags != b.tags
                            || a.is_unread != b.is_unread
                            || a.claude_completed_turns != b.claude_completed_turns
                            || a.activity.last_at != b.activity.last_at
                            || a.activity.last_kind != b.activity.last_kind
                    });
                if rows_changed
                    || desktops != last.desktops
                    || detected != last.detected
                    || available != last.available
                    || automation.error != last.observer_error
                {
                    let next = Arc::new(View {
                        detected,
                        available,
                        revision: last.revision
                            + u64::from(rows_changed || available != last.available),
                        desktops,
                        rows: new_rows,
                        observer_error: automation.error.clone(),
                    });
                    let mut shared = state.lock().unwrap();
                    if enabled == shared.claude_enabled {
                        shared.claude = next.clone();
                        last = next;
                    }
                }
                let sleep_slices = if detected && enabled { 20 } else { 40 };
                for _ in 0..sleep_slices {
                    if stop.load(Ordering::Relaxed)
                        || state.lock().unwrap().provider_list_refresh != last_refresh
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .ok()
}

unsafe fn named_controls(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    role: UIA_CONTROLTYPE_ID,
    title: &str,
) -> Vec<IUIAutomationElement> {
    elements(ui, root, role)
        .into_iter()
        .flatten()
        .filter(|el| {
            el.CurrentName().is_ok_and(|name| name.to_string() == title)
                && el.CurrentIsOffscreen().is_ok_and(|flag| !flag.as_bool())
        })
        .collect()
}

unsafe fn show_code_sidebar(ui: &IUIAutomation, root: &IUIAutomationElement) -> Result<()> {
    let code = named_controls(ui, root, UIA_RadioButtonControlTypeId, "Code");
    if let [code] = code.as_slice() {
        let item = code
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)?;
        if !item.CurrentIsSelected()?.as_bool() {
            invoke(code)?;
            thread::sleep(Duration::from_millis(300));
        }
    }
    let sidebar = named_controls(ui, root, UIA_ButtonControlTypeId, "Show sidebar");
    if let [sidebar] = sidebar.as_slice() {
        invoke(sidebar)?;
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn session_base_matches(base: &str, title: &str) -> bool {
    accessible_title_matches(base, title)
        || base
            .split_once(" Forked from ")
            .is_some_and(|(head, _)| accessible_title_matches(head, title))
}

const STATUS_SUFFIXES: &[&str] = &[
    " Running",
    " Waiting for input",
    " Waiting for approval",
    " Needs approval",
    " Needs attention",
    " Unread response",
];

fn session_control_matches(name: &str, title: &str) -> bool {
    if session_base_matches(name, title) {
        return true;
    }
    let mut current = name;
    while let Some(next) = STATUS_SUFFIXES
        .iter()
        .find_map(|suffix| current.strip_suffix(suffix))
    {
        if session_base_matches(next, title) {
            return true;
        }
        current = next;
    }
    false
}

const WAITING_SUFFIXES: &[&str] = &[
    " Waiting for input",
    " Waiting for approval",
    " Needs approval",
    " Needs attention",
];

fn sidebar_session_status(name: &str) -> Option<(&str, bool, bool)> {
    let name = name.strip_suffix(" Unread response").unwrap_or(name);
    let (raw_base, running, waiting) = if let Some(base) = name.strip_suffix(" Running") {
        (base, true, false)
    } else if let Some(base) = WAITING_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
    {
        (base, false, true)
    } else {
        return None;
    };
    let base = raw_base
        .split_once(" Forked from ")
        .map_or(raw_base, |(head, _)| head)
        .trim();
    (!base.is_empty()).then_some((base, running, waiting))
}

fn session_status_flags(name: &str, label: &str) -> (bool, bool) {
    if label.is_empty() {
        return (false, false);
    }
    let name = name.strip_suffix(" Unread response").unwrap_or(name);
    if let Some(base) = name.strip_suffix(" Running") {
        (session_base_matches(base, label), false)
    } else if let Some(base) = WAITING_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
    {
        (false, session_base_matches(base, label))
    } else {
        (false, false)
    }
}

fn project_group_match_rank(name: &str, target: &Path) -> Option<(bool, usize)> {
    if let Some((_, folder)) = name.rsplit_once(" · ") {
        let folder = Path::new(folder);
        if folder.is_absolute() && target.starts_with(folder) {
            return Some((true, folder.components().count()));
        }
    }
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    target
        .ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .and_then(|part| part.to_str())
                .is_some_and(|part| part.eq_ignore_ascii_case(trimmed))
        })
        .map(|ancestor| (false, ancestor.components().count()))
}

unsafe fn expand_control(button: &IUIAutomationElement) -> Result<()> {
    if let Ok(pattern) =
        button.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
    {
        pattern.Expand()?;
        return Ok(());
    }
    invoke(button)
}

fn is_external_hyperlink_value(value: &str) -> bool {
    !value.trim().is_empty()
}

const RENAME_MENU_NAMES: &[&str] = &[
    "Rename",
    "重命名",
    "重新命名",
    "Umbenennen",
    "Renommer",
    "Renombrar",
    "Cambiar nombre",
    "Rinomina",
    "Mudar o nome",
    "名前を変更",
    "이름 변경",
    "Ganti nama",
    "नाम बदलें",
];

fn is_rename_menu_item(name: &str) -> bool {
    RENAME_MENU_NAMES.contains(&name.trim())
}

fn is_nested_sessions_toggle(name: &str) -> bool {
    name.starts_with("Show nested sessions ") || name.starts_with("Hide nested sessions ")
}

unsafe fn session_buttons(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    title: &str,
) -> Result<Vec<IUIAutomationElement>> {
    let mut matches = Vec::new();
    for role in [UIA_HyperlinkControlTypeId, UIA_ButtonControlTypeId] {
        for control in elements(ui, root, role)? {
            if role == UIA_HyperlinkControlTypeId
                && control
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok()
                    .and_then(|value| value.CurrentValue().ok())
                    .is_some_and(|value| is_external_hyperlink_value(&value.to_string()))
            {
                continue;
            }
            let name_matches = control
                .CurrentName()
                .is_ok_and(|name| session_control_matches(&name.to_string(), title));
            if name_matches
                && control
                    .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
                    .is_ok()
                && control
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .is_ok()
            {
                matches.push(control);
            }
        }
    }
    Ok(matches)
}

unsafe fn expand_session_project(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    cwd: &str,
) -> Result<()> {
    let target = Path::new(cwd);
    if !target.is_absolute() {
        return Ok(());
    }
    let mut collapsed = Vec::new();
    for button in elements(ui, root, UIA_ButtonControlTypeId)? {
        if !button
            .CurrentIsOffscreen()
            .is_ok_and(|value| !value.as_bool())
        {
            continue;
        }
        let expanded = button
            .GetCurrentPropertyValue(UIA_ExpandCollapseExpandCollapseStatePropertyId)
            .ok()
            .and_then(|state| i32::try_from(&state).ok());
        if expanded != Some(ExpandCollapseState_Collapsed.0) {
            continue;
        }
        let Ok(name) = button.CurrentName().map(|v| v.to_string()) else {
            continue;
        };
        if let Some(rank) = project_group_match_rank(&name, target) {
            collapsed.push((rank, button));
        }
    }
    collapsed.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
    if let Some((rank, button)) = collapsed.first() {
        if collapsed.get(1).is_none_or(|(other, _)| other != rank) {
            expand_control(button)?;
            thread::sleep(Duration::from_millis(220));
        }
    }
    Ok(())
}

unsafe fn expand_nested_parent(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    parent_title: &str,
) -> Result<()> {
    let mut matches = Vec::new();
    for button in elements(ui, root, UIA_ButtonControlTypeId)? {
        if !button
            .CurrentIsOffscreen()
            .is_ok_and(|value| !value.as_bool())
        {
            continue;
        }
        let expanded = button
            .GetCurrentPropertyValue(UIA_ExpandCollapseExpandCollapseStatePropertyId)
            .ok()
            .and_then(|state| i32::try_from(&state).ok());
        if expanded != Some(ExpandCollapseState_Collapsed.0) {
            continue;
        }
        let matched = button.CurrentName().is_ok_and(|name| {
            name.to_string()
                .strip_prefix("Show nested sessions ")
                .is_some_and(|rest| accessible_title_matches(rest, parent_title))
        });
        if matched {
            matches.push(button);
        }
    }
    if let [button] = matches.as_slice() {
        expand_control(button)?;
        thread::sleep(Duration::from_millis(220));
    }
    Ok(())
}

unsafe fn find_sidebar_session(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    session: &Session,
    parent_title: Option<&str>,
) -> Result<IUIAutomationElement> {
    let mut siblings = session_buttons(ui, root, &session.title)?;
    if siblings.is_empty() {
        expand_session_project(ui, root, &session.cwd)?;
        siblings = session_buttons(ui, root, &session.title)?;
    }
    if siblings.is_empty() {
        if let Some(parent_title) = parent_title {
            expand_nested_parent(ui, root, parent_title)?;
            siblings = session_buttons(ui, root, &session.title)?;
        }
    }
    ensure!(
        siblings.len() == 1,
        "Show the Claude Code sidebar and expand the session group, then try again"
    );
    Ok(siblings.remove(0))
}

unsafe fn row_more_options_button(
    ui: &IUIAutomation,
    link: &IUIAutomationElement,
) -> Result<IUIAutomationElement> {
    let walker = ui.ControlViewWalker()?;
    let row = walker.GetParentElement(link)?;
    let mut matches = Vec::new();
    let mut next = walker.GetFirstChildElement(&row).ok();
    while let Some(child) = next {
        let is_menu_button = child.CurrentControlType().ok() == Some(UIA_ButtonControlTypeId)
            && child
                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                .is_ok()
            && !child
                .CurrentName()
                .is_ok_and(|name| is_nested_sessions_toggle(&name.to_string()));
        if is_menu_button {
            matches.push(child.clone());
        }
        next = walker.GetNextSiblingElement(&child).ok();
    }
    ensure!(matches.len() == 1, "Claude Desktop session menu unavailable");
    Ok(matches.remove(0))
}

fn key_lparam(scan_code: u32, key_up: bool) -> LPARAM {
    let flags = 1u32 | (scan_code << 16) | if key_up { (1 << 30) | (1 << 31) } else { 0 };
    LPARAM(flags as isize)
}

unsafe fn post_key(hwnd: HWND, key: VIRTUAL_KEY) -> Result<()> {
    let scan = match key {
        VK_RETURN => 0x1C,
        VK_ESCAPE => 0x01,
        _ => MapVirtualKeyW(key.0 as u32, MAPVK_VK_TO_VSC),
    };
    PostMessageW(hwnd, WM_KEYDOWN, WPARAM(key.0 as usize), key_lparam(scan, false))?;
    PostMessageW(hwnd, WM_KEYUP, WPARAM(key.0 as usize), key_lparam(scan, true))?;
    Ok(())
}

unsafe fn non_topmost_prev_window(hwnd: HWND, skip: HWND) -> Option<HWND> {
    let mut cur = hwnd;
    for _ in 0..256 {
        let prev = GetWindow(cur, GW_HWNDPREV).ok()?;
        if prev.is_invalid() || prev == cur {
            return None;
        }
        cur = prev;
        if cur == skip || !IsWindowVisible(cur).as_bool() {
            continue;
        }
        if GetWindow(cur, GW_OWNER).ok() == Some(hwnd) {
            continue;
        }
        let ex_style = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOPMOST.0) == 0 {
            return Some(cur);
        }
    }
    None
}

struct RestoreWindowGuard {
    claude: HWND,
    claude_prev_above: Option<HWND>,
    prev_fg: HWND,
    restored: bool,
}

impl RestoreWindowGuard {
    unsafe fn capture(claude: HWND) -> Self {
        let prev_fg = GetForegroundWindow();
        let claude_prev_above = non_topmost_prev_window(claude, prev_fg);
        Self {
            claude,
            claude_prev_above,
            prev_fg,
            restored: false,
        }
    }

    unsafe fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        if let Some(after) = self.claude_prev_above {
            if IsWindow(after).as_bool() {
                let _ = SetWindowPos(
                    self.claude,
                    after,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        if !self.prev_fg.is_invalid() && self.prev_fg != self.claude {
            crate::host::restore_foreground(self.prev_fg);
        }
    }
}

impl Drop for RestoreWindowGuard {
    fn drop(&mut self) {
        unsafe { self.restore() };
    }
}

unsafe fn wait_rename_menu_item(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Result<IUIAutomationElement> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut matches: Vec<_> = elements(ui, root, UIA_MenuItemControlTypeId)?
            .filter(|item| {
                item.CurrentIsOffscreen().is_ok_and(|flag| !flag.as_bool())
                    && item
                        .CurrentName()
                        .is_ok_and(|name| is_rename_menu_item(&name.to_string()))
            })
            .collect();
        if matches.len() == 1 {
            return Ok(matches.remove(0));
        }
        ensure!(
            matches.is_empty(),
            "Claude Desktop returned multiple Rename menu items"
        );
        if Instant::now() >= deadline {
            bail!("Claude Desktop did not show the Rename menu item");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

unsafe fn matching_rename_edit(
    ui: &IUIAutomation,
    scope: &IUIAutomationElement,
    root: &IUIAutomationElement,
    expected_title: &str,
    check_root_fallback: bool,
) -> Option<(IUIAutomationElement, IUIAutomationValuePattern, String)> {
    let matches_editor = |editor: IUIAutomationElement| {
        if editor.CurrentControlType().ok() != Some(UIA_EditControlTypeId) {
            return None;
        }
        let value = editor
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()?;
        if value.CurrentIsReadOnly().ok()?.as_bool() {
            return None;
        }
        let original = value.CurrentValue().ok()?.to_string();
        accessible_title_matches(&original, expected_title).then_some((editor, value, original))
    };
    if let Ok(focused) = ui.GetFocusedElement() {
        if let Some(found) = matches_editor(focused) {
            return Some(found);
        }
    }
    if let Ok(edits) = elements(ui, scope, UIA_EditControlTypeId) {
        for edit in edits {
            if let Some(found) = matches_editor(edit) {
                return Some(found);
            }
        }
    }
    if check_root_fallback {
        if let Ok(edits) = elements(ui, root, UIA_EditControlTypeId) {
            for edit in edits {
                if let Some(found) = matches_editor(edit) {
                    return Some(found);
                }
            }
        }
    }
    None
}

unsafe fn commit_rename_editor(
    ui: &IUIAutomation,
    hwnd: HWND,
    scope: &IUIAutomationElement,
    root: &IUIAutomationElement,
    expected_title: &str,
    icon: &str,
    catalog: &Catalog,
    check_root_fallback: bool,
) -> Result<Option<String>> {
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        if let Some((_, value, original)) =
            matching_rename_edit(ui, scope, root, expected_title, check_root_fallback)
        {
            let renamed = catalog.rename(&original, icon);
            if renamed.is_empty() || renamed == original {
                let _ = post_key(hwnd, VK_ESCAPE);
                ensure!(!renamed.is_empty(), "Claude Desktop requires a title");
                return Ok(None);
            }
            value.SetValue(&BSTR::from(renamed.as_str()))?;
            thread::sleep(Duration::from_millis(60));
            post_key(hwnd, VK_RETURN)?;
            for _ in 0..7 {
                thread::sleep(Duration::from_millis(50));
                if matching_rename_edit(ui, scope, root, &renamed, check_root_fallback).is_none() {
                    break;
                }
            }
            return Ok(Some(renamed));
        }
        if Instant::now() >= deadline {
            bail!("Claude Desktop did not open the expected title editor");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

unsafe fn select_claude_window(
    ui: &IUIAutomation,
    handles: &[isize],
    native: &str,
) -> Result<(HWND, IUIAutomationElement)> {
    let mut choice = None;
    for &handle in handles {
        let hwnd = HWND(handle as *mut _);
        let Ok(root) = ui.ElementFromHandle(hwnd) else {
            continue;
        };
        if current(ui, &root).is_some_and(|(id, _)| id == native) {
            choice = Some((hwnd, root));
            break;
        }
        if choice.is_none() || hwnd == GetForegroundWindow() {
            choice = Some((hwnd, root));
        }
    }
    choice.context("Claude Desktop window unavailable")
}

unsafe fn navigate(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    native: &str,
    session: &Session,
    parent_title: Option<&str>,
    unique_title: bool,
) -> Result<()> {
    if current(ui, root).is_some_and(|(id, _)| id == native) {
        return Ok(());
    }
    ensure!(unique_title, "Claude has multiple local sessions with this title");
    show_code_sidebar(ui, root)?;
    let link = find_sidebar_session(ui, root, session, parent_title)?;
    invoke(&link)?;
    for _ in 0..24 {
        if current(ui, root).is_some_and(|(id, _)| id == native) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("Claude Desktop did not open the exact session")
}

fn with_session<T>(
    native: &str,
    work: impl FnOnce(&IUIAutomation, &IUIAutomationElement, HWND) -> Result<T>,
) -> Result<T> {
    let records = sessions(&stores());
    let session = records
        .get(native)
        .context("Claude Desktop session unavailable")?;
    let parent_title = session
        .forked_from_session_id
        .as_deref()
        .and_then(|pid| records.get(pid))
        .map(|parent| parent.title.as_str());
    let unique_title = !records.values().any(|other| !other.is_archived && !other.is_btw_side_chat()
        && other.session_id != native && accessible_title_matches(&other.title, &session.title));
    ensure!(
        !session.title.trim().is_empty(),
        "Claude Desktop has not titled this session yet"
    );
    let handles = windows();
    ensure!(
        !handles.is_empty(),
        "Open Claude Desktop to navigate to this local session"
    );
    desktop_uia(|ui| unsafe {
        let (hwnd, root) = select_claude_window(ui, &handles, native)?;
        ensure!(
            focus(hwnd),
            "Could not bring Claude Desktop to the foreground"
        );
        navigate(ui, &root, native, session, parent_title, unique_title)?;
        work(ui, &root, hwnd)
    })
}

pub fn open(native: &str) -> Result<()> {
    with_session(native, |_, _, _| Ok(()))
}

pub fn set_title_icon(native: &str, icon: &str, catalog: &Catalog) -> Result<String> {
    let records = sessions(&stores());
    let session = records
        .get(native)
        .context("Claude Desktop session unavailable")?;
    let session_path = unique_session_file(native);
    let parent_title = session
        .forked_from_session_id
        .as_deref()
        .and_then(|pid| records.get(pid))
        .map(|parent| parent.title.as_str());
    let unique_title = !records.values().any(|other| {
        !other.is_archived
            && !other.is_btw_side_chat()
            && other.session_id != native
            && accessible_title_matches(&other.title, &session.title)
    });
    ensure!(
        !session.title.trim().is_empty(),
        "Claude Desktop has not titled this session yet"
    );
    let preview_renamed = catalog.rename(&session.title, icon);
    ensure!(!preview_renamed.is_empty(), "Claude Desktop requires a title");
    if preview_renamed == session.title {
        return Ok(session.title.clone());
    }
    let handles = windows();
    ensure!(
        !handles.is_empty(),
        "Open Claude Desktop to rename this local session"
    );
    desktop_uia(|ui| unsafe {
        let (hwnd, root) = select_claude_window(ui, &handles, native)?;
        let mut guard = RestoreWindowGuard::capture(hwnd);

        let sidebar_target = if unique_title {
            (|| -> Result<(IUIAutomationElement, IUIAutomationElement)> {
                show_code_sidebar(ui, &root)?;
                let link = find_sidebar_session(ui, &root, session, parent_title)?;
                let row = ui.ControlViewWalker()?.GetParentElement(&link)?;
                let more = row_more_options_button(ui, &link)?;
                Ok((row, more))
            })()
        } else {
            Err(anyhow::anyhow!(
                "Claude has multiple local sessions with this title"
            ))
        };

        if let Ok((row, more)) = sidebar_target {
            if more.CurrentIsOffscreen().is_ok_and(|off| off.as_bool()) {
                if let Ok(scroll) = more
                    .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
                {
                    let _ = scroll.ScrollIntoView();
                    thread::sleep(Duration::from_millis(80));
                }
            }
            let menu = more.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )?;
            menu.Expand()?;
            let open_rename = wait_rename_menu_item(ui, &root).and_then(|item| invoke(&item));
            if let Err(error) = open_rename {
                let _ = menu.Collapse();
                return Err(error);
            }
            let Some(renamed) =
                commit_rename_editor(ui, hwnd, &row, &root, &session.title, icon, catalog, true)?
            else {
                guard.restore();
                return Ok(session.title.clone());
            };
            guard.restore();
            for _ in 0..40 {
                let confirmed = match session_path.as_deref() {
                    Some(path) => read_session(native, path)
                        .is_some_and(|updated| accessible_title_matches(&updated.title, &renamed)),
                    None => session_buttons(ui, &root, &renamed)
                        .is_ok_and(|buttons| !buttons.is_empty()),
                };
                if confirmed {
                    return Ok(renamed);
                }
                thread::sleep(Duration::from_millis(100));
            }
            bail!("Claude Desktop did not confirm the updated title");
        }

        let sidebar_err = sidebar_target.err().unwrap();
        if let Some((_, active_title)) = current(ui, &root).filter(|(id, _)| id == native) {
            let renamed = catalog.rename(&active_title, icon);
            if renamed == active_title {
                guard.restore();
                return Ok(active_title);
            }
            ensure!(!renamed.is_empty(), "Claude Desktop requires a title");
            let buttons: Vec<_> = elements(ui, &root, UIA_ButtonControlTypeId)?
                .filter(|button| {
                    button.CurrentName().is_ok_and(|name| {
                        name.to_string()
                            .strip_suffix(", rename session")
                            .is_some_and(|name| accessible_title_matches(name, &active_title))
                    }) && button
                        .CurrentIsOffscreen()
                        .is_ok_and(|flag| !flag.as_bool())
                })
                .collect();
            ensure!(
                buttons.len() == 1,
                "Claude Desktop title editor unavailable"
            );
            invoke(&buttons[0])?;
            let Some(renamed) =
                commit_rename_editor(ui, hwnd, &root, &root, &active_title, icon, catalog, false)?
            else {
                guard.restore();
                return Ok(active_title);
            };
            guard.restore();
            for _ in 0..35 {
                let ui_confirmed = current(ui, &root).is_some_and(|(id, title)| {
                    id == native && accessible_title_matches(&title, &renamed)
                });
                let disk_confirmed = session_path
                    .as_deref()
                    .and_then(|path| read_session(native, path))
                    .is_some_and(|updated| accessible_title_matches(&updated.title, &renamed));
                if ui_confirmed || disk_confirmed {
                    return Ok(renamed);
                }
                thread::sleep(Duration::from_millis(100));
            }
            bail!("Claude Desktop did not confirm the updated title");
        }

        Err(sidebar_err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_chat_uses_confirmed_cloud_or_bridge_ids() {
        let decode = |value| serde_json::from_value::<MobileSession>(value).unwrap();
        let bridge = decode(serde_json::json!({"bridgeSessionIds":["session_one","session_one"]}));
        assert_eq!(bridge.mobile_session_id(), Some("session_one"));
        let ambiguous = decode(serde_json::json!({"bridgeSessionIds":["session_one","session_two"]}));
        assert_eq!(ambiguous.mobile_session_id(), None);
        let spawn = decode(serde_json::json!({"bridgeSessionIds":["session_one","session_two"],
            "remoteControlSpawn":{"ccrSessionId":"cse_current"}}));
        assert_eq!(spawn.mobile_session_id(), Some("cse_current"));
        let disabled = decode(serde_json::json!({"bridgeSessionIds":["session_one"],"remoteControlUserEnabled":false}));
        assert_eq!(disabled.mobile_session_id(), None);
        let local = decode(serde_json::json!({"bridgeSessionIds":["local_ignored"]}));
        assert_eq!(local.mobile_session_id(), None);
    }

    #[test]
    fn an_old_completed_turn_does_not_make_a_new_prompt_done() {
        let mut records = HashMap::from([("local_fixture".into(), Session {
            session_id: "local_fixture".into(),
            completed_turns: Some(19),
            latest_user_frame_at: Some(110_000.),
            last_turn_edge_at: 100_000.,
            last_activity_at: 120_000.,
            ..Default::default()
        })]);
        let project_paths = HashMap::new();
        let mut prompts = ListPrompts::default();
        let mut read = |records: &HashMap<String, Session>| {
            rows(records, &project_paths, &[], &[], &HashMap::new(), 0, &mut prompts, false)
        };
        let running = read(&records);
        assert_eq!(running[0].state, "Unknown");
        assert_eq!(running[0].activity.last_kind, "response");
        assert_eq!(running[0].claude_completed_turns, Some(19));

        let record = records.get_mut("local_fixture").unwrap();
        record.completed_turns = Some(20);
        record.last_turn_edge_at = 125_000.;
        record.last_activity_at = 130_000.;
        let completed = read(&records);
        assert_eq!(completed[0].state, "Done");
        assert_eq!(completed[0].activity.last_at, Some(125.));
        assert_eq!(completed[0].activity.last_kind, "completed");
    }

    #[test]
    fn desktop_speed_cannot_keep_a_finished_session_busy() {
        let mut record = Session {
            session_id: "local_fixture".into(),
            latest_user_frame_at: Some(110_000.),
            last_turn_edge_at: 100_000.,
            completed_turns: Some(4),
            ..Default::default()
        };
        let mut desktop = Desktop {
            conversation: Some("claude:local_fixture".into()),
            speed_running: true,
            ..Default::default()
        };
        let mut prompts = ListPrompts::default();
        let mut status = |record: &Session, desktop: &Desktop| {
            rows(
                &HashMap::from([(record.session_id.clone(), record.clone())]),
                &HashMap::new(), std::slice::from_ref(desktop), &[], &HashMap::new(),
                0, &mut prompts, false,
            ).remove(0).state
        };
        assert_eq!(status(&record, &desktop), "Busy");
        record.last_turn_edge_at = 123_000.;
        record.completed_turns = Some(5);
        assert_eq!(status(&record, &desktop), "Done");
        desktop.running = true;
        assert_eq!(status(&record, &desktop), "Busy");
        desktop.waiting = true;
        assert_eq!(status(&record, &desktop), "Waiting");
        desktop.waiting = false;
        desktop.running = false;
        record.error_at = Some(123_000.);
        assert_eq!(status(&record, &desktop), "Failed");
    }

    #[test]
    fn unread_requires_a_new_completed_turn_and_clears_for_the_viewed_chat() {
        let busy = Row { state: "Busy".into(), ..Default::default() };
        let unread = Row { is_unread: Some(true), ..Default::default() };
        assert!(!unread_result(Some(&busy), Some(2), Some(2), false));
        assert!(!unread_result(None, None, Some(2), false));
        assert!(unread_result(Some(&busy), Some(2), Some(3), false));
        assert!(unread_result(Some(&unread), Some(3), Some(3), false));
        assert!(!unread_result(Some(&unread), Some(3), Some(4), true));
        assert!(unread_result(Some(&busy), Some(0), Some(1), false));
    }

    #[test]
    fn multiple_visible_documents_must_agree_on_the_claude_session() {
        let routes = || [("first".into(), "A".into()), ("first".into(), "A".into())];
        assert_eq!(unique_conversation(routes().into_iter()).unwrap().0, "first");
        let mut conflict = routes();
        conflict[1].0 = "second".into();
        assert!(unique_conversation(conflict.into_iter()).is_none());
    }

    #[test]
    fn native_usage_panel_converts_used_to_remaining_and_matches_reset_to_row() {
        use chrono::{Local, TimeZone};
        let at = Local.with_ymd_and_hms(2026, 11, 25, 12, 0, 0).single().unwrap().timestamp();
        let thursday = Local.with_ymd_and_hms(2026, 11, 26, 13, 0, 0).single().unwrap().timestamp();
        let entries = native_panel([
            ("5-hour limit", None),
            ("Starts with your first message", None),
            ("5-hour limit", Some(0.)),
            ("Weekly · all models", None),
            ("Resets Thu 1:00 PM", None),
            ("Weekly · all models", Some(79.)),
            ("Weekly · Sonnet only", Some(95.)),
        ], at);
        assert_eq!(entries.len(), 2);
        assert_eq!((entries[0].period, entries[0].remaining, entries[0].reset_at), ("5h", 100, None));
        assert_eq!((entries[1].period, entries[1].remaining, entries[1].reset_at), ("7d", 21, Some(thursday)));
        assert_eq!(native_badge("Usage: Weekly · all models: 79%, Resets Thu 1:00 PM", at), Some(entries[1].clone()));
        assert!(native_badge("Usage: 5-hour limit: 101%", at).is_none());
        assert_eq!(native_reset("Resets in 2h 5m", "5h", at), Some(at + 7500));
    }

    #[test]
    fn collapsed_usage_preserves_only_recent_unexpired_readings() {
        let at = 1_800_000_000;
        let badge = native_badge("Usage: Weekly · all models: 80%", at).unwrap();
        let five_hours = native_badge("Usage: 5-hour limit: 20%, Resets in 4m", at).unwrap();
        let mut current = vec![badge.clone()];
        retain_native_usage(&mut current, &[badge.clone(), five_hours.clone()], at + 60);
        assert_eq!(current.len(), 2);
        assert!(!current[0].stale);
        assert!(current[1].stale);
        let mut expired = vec![badge];
        retain_native_usage(&mut expired, &[five_hours], at + 240);
        assert_eq!(expired.len(), 1);
        let mut old = Vec::new();
        retain_native_usage(&mut old, &expired, at + 900);
        assert!(old.is_empty());
    }

    #[test]
    fn quota_ring_uses_the_displayed_reset_countdown() {
        let short = usage("5h 74% · Resets in 2h 30m (22:19)").unwrap();
        assert_eq!(short.reset_fraction(5. * 3600.), Some(0.5));
        let weekly = usage("7D 58% · Resets in 3d12h (11/24 14:10)").unwrap();
        assert_eq!(weekly.reset_fraction(7. * 86_400.), Some(0.5));
        let unknown = usage("5h 74% · Resets in —").unwrap();
        assert_eq!(unknown.reset_fraction(5. * 3600.), None);
    }

    #[test]
    fn weekly_reset_time_uses_the_clock_in_the_quota_label() {
        use chrono::{Local, TimeZone};
        let sample = Local.with_ymd_and_hms(2026, 11, 21, 1, 52, 12).single().unwrap();
        let expected = Local.with_ymd_and_hms(2026, 11, 21, 13, 45, 0).single().unwrap();
        let mut first = usage("7D 54% · Resets in 11h53m (11/21 13:45) · at this pace runs out in ~2h").unwrap();
        first.capture_reset(sample.timestamp(), None);
        assert_eq!(first.reset_at, Some(expected.timestamp()));
        let mut later = usage("7D 53% · Resets in 11h52m (11/21 13:45)").unwrap();
        later.capture_reset(sample.timestamp()+55, Some(&first));
        assert_eq!(later.reset_at, first.reset_at);
    }

    #[test]
    fn native_routes_and_usage_are_provider_specific() {
        let native = "local_41d07298-f489-4322-bb27-8cd18b9e0bd4";
        assert_eq!(
            route_id(&format!("https://claude.ai/epitaxy/{native}?x=1")),
            Some(native)
        );
        assert!(route_id(&format!("https://claude.ai/chat/{native}")).is_none());
        assert_eq!(usage("5h 21% · Resets in 2h4m").unwrap().remaining, 21);
        assert!(usage("5h 101% · Resets in 2h4m").is_none());
        assert!(usage("5h 70% · Resets in 0m (02:39)").is_none());
    }

    #[test]
    fn list_prompt_uses_visible_messages_and_accepts_known_inherited_history() {
        let inherited = br#"{"sessionId":"parent","message":{"role":"user","content":"inherited"}}"#;
        assert!(latest_list_prompt(inherited, "child", None).is_empty());
        assert_eq!(latest_list_prompt(inherited, "child", Some("parent")), "inherited");
        let events = br#"{"sessionId":"parent","message":{"role":"user","content":"inherited"}}
{"sessionId":"child","message":{"role":"user","content":[{"type":"text","text":"current question"}]}}
{"sessionId":"child","message":{"role":"user","content":[{"type":"tool_result","content":"ignored"}]}}
{"sessionId":"child","isMeta":true,"message":{"role":"user","content":"internal reminder"}}
{"sessionId":"another","message":{"role":"user","content":"unrelated"}}"#;
        assert_eq!(latest_list_prompt(events, "child", Some("parent")), "current question");
    }

    #[test]
    #[ignore = "Compares cached properties with an open Claude Code window without switching it"]
    fn cached_desktop_smoke() -> Result<()> {
        desktop_uia(|ui| unsafe {
            let queries = DesktopQueries::new(ui)?;
            for hwnd in windows().into_iter().filter(|&hwnd| crate::host::shown(hwnd)) {
                let root = ui.ElementFromHandle(HWND(hwnd as *mut _))?;
                if let Some((id, label)) = current(ui, &root) {
                    let observed = desktop(ui, Some(&queries), window_snapshot(hwnd, None), None, true);
                    ensure!(observed.conversation.as_deref() == Some(format!("{PREFIX}{id}").as_str())
                        && observed.label == label, "Cached Claude conversation differs from live properties");
                    ensure!(observed.slot.is_some(), "Cached Claude title bar could not be measured");
                    let roots = stores();
                    let records = SessionIndex::default().refresh(&roots, false);
                    ensure!(records.len() == sessions(&roots).len(), "Cached Claude list differs from disk");
                    println!("Verified cached Claude conversation, title bar and {} local records", records.len());
                    return Ok(());
                }
            }
            bail!("No visible Claude Code conversation");
        })
    }

    #[test]
    #[ignore = "Checks the live list projections without emitting any chat content"]
    fn local_list_preview_smoke() -> Result<()> {
        let records = sessions(&stores());
        let mut cache = ListPrompts::default();
        let rows = rows(&records, &transcripts(), &[], &[], &HashMap::new(), 0, &mut cache, true);
        let sample = std::env::var("SESSION_BAR_CLAUDE_SMOKE_ID")?;
        let item = rows.iter().find(|row| id(&row.id) == Some(&sample)).context("Sample session missing")?;
        let (full, _) = read_preview(&sample)?;
        ensure!(!full.is_empty() && item.prompt == crate::replies::prompt_excerpt(&full), "List/hover preview mismatch");
        println!("Claude Desktop list previews: {}/{}", rows.iter().filter(|row| !row.prompt.is_empty()).count(), rows.len());
        Ok(())
    }

    #[test]
    #[ignore = "Opens a specified existing local session in the running Claude Desktop"]
    fn exact_navigation_smoke() -> Result<()> {
        open(&env::var("SESSION_BAR_CLAUDE_SMOKE_ID")?)
    }

    #[test]
    fn session_control_matches_plain_status_and_forked_titles() {
        assert!(session_control_matches("产品定义与接口规格", "产品定义与接口规格"));
        assert!(session_control_matches("👞 lpddr2c控制器资源优化分析 Running", "👞 lpddr2c控制器资源优化分析"));
        assert!(session_control_matches("Antigravity IP 突破口 Waiting for input", "Antigravity IP 突破口"));
        assert!(session_control_matches(
            "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图",
            "🐍 SmartHUB原理图Haiku"
        ));
        assert!(session_control_matches(
            "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图 Running",
            "🐍 SmartHUB原理图Haiku"
        ));
        assert!(session_control_matches("Antigravity IP 突破口 Unread response", "Antigravity IP 突破口"));
        assert!(session_control_matches("Antigravity IP 突破口 Waiting for approval", "Antigravity IP 突破口"));
        assert!(session_control_matches("Job Running", "Job Running"));
        assert!(session_control_matches(
            "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图 Unread response",
            "🐍 SmartHUB原理图Haiku"
        ));
        assert!(session_control_matches(
            "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图 Waiting for input",
            "🐍 SmartHUB原理图Haiku"
        ));
        let long = "现在针对 AirSync 类似的这种邮票孔模块 它是两边邮票孔 记得有的测试板可以通过两边用那种弹簧...";
        assert!(session_control_matches(long, long));
        assert!(!session_control_matches("More options for 产品定义与接口规格", "产品定义与接口规格"));
        assert!(!session_control_matches("产品定义与接口规格, rename session", "产品定义与接口规格"));
        assert!(!session_control_matches("产品定义与接口规格 Extra", "产品定义与接口规格"));
    }

    #[test]
    fn session_status_flags_handles_normal_and_forked_running_or_waiting() {
        assert_eq!(session_status_flags("Antigravity IP 突破口 Running", "Antigravity IP 突破口"), (true, false));
        assert_eq!(session_status_flags("Antigravity IP 突破口 Waiting for input", "Antigravity IP 突破口"), (false, true));
        assert_eq!(session_status_flags("Antigravity IP 突破口 Waiting for approval", "Antigravity IP 突破口"), (false, true));
        assert_eq!(session_status_flags("Antigravity IP 突破口 Running Unread response", "Antigravity IP 突破口"), (true, false));
        assert_eq!(
            session_status_flags(
                "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图 Running",
                "🐍 SmartHUB原理图Haiku"
            ),
            (true, false)
        );
        assert_eq!(
            session_status_flags(
                "🐍 SmartHUB原理图Haiku Forked from 👀 SmartHUB原理图 Waiting for input",
                "🐍 SmartHUB原理图Haiku"
            ),
            (false, true)
        );
        assert_eq!(session_status_flags("Other Running", "Antigravity IP 突破口"), (false, false));
        assert_eq!(session_status_flags(" Running", ""), (false, false));
    }

    #[test]
    fn project_group_match_rank_supports_v18_full_path_and_v19_basename() {
        let target = Path::new(r"D:\project\ongoing\FPGA\IP\pre-research\SR2X_QUAD");
        let v18 = project_group_match_rank(r"SR2X_QUAD · D:\project\ongoing\FPGA\IP\pre-research\SR2X_QUAD", target);
        let v19_deep = project_group_match_rank("SR2X_QUAD", target);
        let v19_parent = project_group_match_rank("pre-research", target);
        let v19_case = project_group_match_rank("sr2x_quad", target);
        assert!(v18.is_some() && v19_deep.is_some() && v19_parent.is_some());
        assert!(v18 > v19_deep);
        assert!(v19_deep > v19_parent);
        assert_eq!(v19_case, v19_deep);
        assert_eq!(project_group_match_rank("workspace", target), None);
        assert_eq!(project_group_match_rank("   ", target), None);
    }

    #[test]
    fn sidebar_rename_menu_and_link_guards_match_expected_controls() {
        assert!(is_rename_menu_item("Rename"));
        assert!(is_rename_menu_item(" Rename "));
        assert!(is_rename_menu_item("重命名"));
        assert!(is_rename_menu_item("重新命名"));
        assert!(is_rename_menu_item("Umbenennen"));
        assert!(is_rename_menu_item("Renommer"));
        assert!(is_rename_menu_item("名前を変更"));
        assert!(!is_rename_menu_item("Archive"));
        assert!(!is_rename_menu_item("Delete"));
        assert!(!is_rename_menu_item("Rename session"));

        assert!(is_nested_sessions_toggle("Show nested sessions SmartHUB"));
        assert!(is_nested_sessions_toggle("Hide nested sessions 👀 SmartHUB原理图"));
        assert!(!is_nested_sessions_toggle("More options for 👀 SmartHUB原理图"));

        assert!(!is_external_hyperlink_value(""));
        assert!(!is_external_hyperlink_value("   "));
        assert!(is_external_hyperlink_value("https://claude.ai/artifact/4APm9cvWnj3t12ArEsdL8i"));
        assert!(is_external_hyperlink_value("https://github.com/armbian/linux-rockchip"));
    }

    #[test]
    fn key_lparam_encodes_scan_code_and_transition_flags() {
        assert_eq!(key_lparam(0x1C, false).0, 0x001C_0001isize);
        assert_eq!(key_lparam(0x1C, true).0, 0xC01C_0001u32 as isize);
        assert_eq!(key_lparam(0x01, false).0, 0x0001_0001isize);
        assert_eq!(key_lparam(0x01, true).0, 0xC001_0001u32 as isize);
    }

    #[test]
    fn message_and_clean_user_text_filter_v19_bloat_and_system_wrappers() {
        let blob_user = serde_json::json!({
            "type": "api-request-blob",
            "message": {"role": "user", "content": "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n</system-reminder>"}
        });
        let blob_asst = serde_json::json!({
            "type": "api-request-blob",
            "message": {"role": "assistant", "content": "internal"}
        });
        let task_note = serde_json::json!({
            "type": "user",
            "origin": {"kind": "task-notification"},
            "message": {"role": "user", "content": "<task-notification>done</task-notification>"}
        });
        let interrupted = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}
        });
        let human_with_reminder = serde_json::json!({
            "type": "user",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>\nforked context\n</system-reminder>"},
                {"type": "text", "text": "做整机布局"}
            ]}
        });
        let pasted = serde_json::json!({
            "type": "user",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": "\n<pasted_content id=\"1f6e\">\n列出难样本\n</pasted_content id=\"1f6e\">\n"}
        });
        let reply_marker = serde_json::json!({
            "type": "user",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": "<!-- reply 1 -->\n> old\n\n改一下这里"}
        });
        assert_eq!(message(&blob_user), None);
        assert_eq!(message(&blob_asst), None);
        assert_eq!(message(&task_note), None);
        assert_eq!(message(&interrupted), None);
        assert_eq!(message(&human_with_reminder), Some((true, "做整机布局".into())));
        assert_eq!(message(&pasted), Some((true, "列出难样本".into())));
        assert_eq!(message(&reply_marker), Some((true, "> old\n\n改一下这里".into())));
        assert!(is_non_dialogue_prefix(br#"{"type":"data-flow-records","data":[]}"#));
        assert!(is_non_dialogue_prefix(br#"{"type":"api-request-blob","message":{}}"#));
        assert!(!is_non_dialogue_prefix(br#"{"type":"user","message":{}}"#));
        assert!(!is_non_dialogue_prefix(br#"{"type":"assistant","message":{}}"#));
        assert!(!is_non_dialogue_prefix(br#"{"type":"last-prompt","lastPrompt":"hi"}"#));
        assert!(!is_non_dialogue_prefix(br#"{"sessionId":"child"}"#));
    }

    #[test]
    fn reverse_scan_skips_oversized_data_flow_records_and_handles_last_prompt_and_forks() -> Result<()> {
        let dir = env::temp_dir().join(format!("csb-claude-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("sample.jsonl");
        let mut content = Vec::new();
        // Parent turn
        content.extend_from_slice(br#"{"type":"user","sessionId":"parent","origin":{"kind":"human"},"message":{"role":"user","content":"parent question"}}"#);
        content.push(b'\n');
        content.extend_from_slice(br#"{"type":"assistant","sessionId":"parent","message":{"role":"assistant","content":[{"type":"text","text":"parent answer"}]}}"#);
        content.push(b'\n');
        // Child turn
        content.extend_from_slice(br#"{"type":"user","sessionId":"child","origin":{"kind":"human"},"message":{"role":"user","content":"child question"}}"#);
        content.push(b'\n');
        content.extend_from_slice(br#"{"type":"assistant","sessionId":"child","message":{"role":"assistant","content":[{"type":"text","text":"child answer"}]}}"#);
        content.push(b'\n');
        // Noise: api-request-blob + task-notification + >4MB data-flow-records
        content.extend_from_slice(br#"{"type":"api-request-blob","sessionId":"child","message":{"role":"user","content":"<system-reminder>bad</system-reminder>"}}"#);
        content.push(b'\n');
        content.extend_from_slice(br#"{"type":"user","sessionId":"child","origin":{"kind":"task-notification"},"message":{"role":"user","content":"<task-notification>ignored</task-notification>"}}"#);
        content.push(b'\n');
        content.extend_from_slice(br#"{"type":"data-flow-records","blob":""#);
        content.resize(content.len() + MAX_LINE_BYTES + 256 * 1024, b'x');
        content.extend_from_slice(br#""}"#);
        content.push(b'\n');
        content.extend_from_slice(br#"{"type":"custom-title","customTitle":"t"}"#);
        content.push(b'\n');
        fs::write(&path, &content)?;

        assert_eq!(scan_latest_list_prompt(&path, "child", Some("parent"))?, "child question");
        assert_eq!(
            preview(&path, "child", Some("parent"), false)?,
            ("child question".into(), Preview::Text("child answer".into()))
        );
        // Forked child with no child turns inherits parent prompt & answer
        assert_eq!(
            preview(&path, "other-child", Some("parent"), false)?,
            ("parent question".into(), Preview::Text("parent answer".into()))
        );
        // Append a pending child user message and verify Preview::Previous
        let mut pending = content.clone();
        pending.extend_from_slice(br#"{"type":"user","sessionId":"child","origin":{"kind":"human"},"message":{"role":"user","content":"follow up"}}"#);
        pending.push(b'\n');
        pending.extend_from_slice(br#"{"type":"last-prompt","sessionId":"child","lastPrompt":"follow up"}"#);
        pending.push(b'\n');
        fs::write(&path, &pending)?;
        assert_eq!(scan_latest_list_prompt(&path, "child", Some("parent"))?, "follow up");
        assert_eq!(
            preview(&path, "child", Some("parent"), false)?,
            ("follow up".into(), Preview::Previous("child answer".into()))
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn rows_hide_btw_side_chats_and_apply_unique_background_sidebar_status() {
        let records = HashMap::from([
            ("local_btw".into(), Session {
                session_id: "local_btw".into(),
                title: "Side chat".into(),
                spawned_from: Some(SpawnedFrom { btw: true, side_session: true }),
                completed_turns: Some(1),
                ..Default::default()
            }),
            ("local_fork".into(), Session {
                session_id: "local_fork".into(),
                title: "Promoted fork".into(),
                spawned_from: Some(SpawnedFrom { btw: false, side_session: true }),
                completed_turns: Some(2),
                ..Default::default()
            }),
            ("local_wait".into(), Session {
                session_id: "local_wait".into(),
                title: "Approval task".into(),
                completed_turns: Some(1),
                ..Default::default()
            }),
        ]);
        let desktop = Desktop {
            sidebar_running: vec!["Promoted fork".into()],
            sidebar_waiting: vec!["Approval task".into()],
            ..Default::default()
        };
        assert_eq!(
            sidebar_session_status("Promoted fork Forked from Parent Running Unread response"),
            Some(("Promoted fork", true, false))
        );
        assert_eq!(
            sidebar_session_status("Approval task Waiting for approval"),
            Some(("Approval task", false, true))
        );
        let mut prompts = ListPrompts::default();
        let list = rows(&records, &HashMap::new(), &[desktop], &[], &HashMap::new(), 0, &mut prompts, false);
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|row| row.id != "claude:local_btw"));
        assert_eq!(list.iter().find(|r| r.id == "claude:local_fork").unwrap().state, "Busy");
        assert_eq!(list.iter().find(|r| r.id == "claude:local_wait").unwrap().state, "Waiting");
    }

    #[test]
    #[ignore = "Verifies the preview without emitting any user chat content"]
    fn preview_smoke() -> Result<()> {
        let (prompt, reply) = read_preview(&env::var("SESSION_BAR_CLAUDE_SMOKE_ID")?)?;
        ensure!(
            !prompt.is_empty() || matches!(reply, Preview::Text(_) | Preview::Previous(_)),
            "The transcript tail did not contain a visible message"
        );
        Ok(())
    }
}
