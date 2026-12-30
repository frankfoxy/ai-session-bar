//! Read-only projection of Antigravity Desktop's local conversation index.
pub(crate) mod navigation;
pub(crate) mod metrics;
pub(crate) mod quota;
mod content;
pub(crate) mod export;
mod reveal;
mod feishu;
pub use content::read as read_preview;
pub(crate) use content::read_full_reply;
pub(crate) use feishu::{configured as feishu_sidecar_configured, install as install_feishu_sidecar,
    probe as probe_feishu_sidecar, repair_if_installed as repair_feishu_sidecar,
    submit as submit_feishu_reply};
pub use navigation::{open, set_title_icon};
pub use navigation::start_desktop;

use crate::{
    data::{Activity, Row},
    tags::{Kind, Tag},
    State, Stop,
};
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::{
    borrow::Cow,
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};

const PREFIX: &str = "antigravity:";
const INTERVAL: Duration = Duration::from_secs(2);

pub(crate) const NEXT_TURN_MODEL_HINT: &str = "Applies to /btw and messages sent after this turn";

pub fn id(key: &str) -> Option<&str> {
    key.strip_prefix(PREFIX).filter(|id| valid_id(id))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSelection {
    pub name: String,
    pub effect_hint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Desktop {
    pub hwnd: isize,
    pub conversation: Option<String>,
    pub label: String,
    pub slot: Option<[i32; 4]>,
    pub selected_model: Option<ModelSelection>,
    pub route_source: Option<&'static str>,
    pub observer_error: String,
}

pub fn short_model_label(selected: &str) -> Cow<'_, str> {
    let (model, mode) = match selected.strip_prefix("Orchestrator ")
        .or_else(|| selected.strip_prefix("gemini-pro-orchestrator-"))
    {
        Some(model) => (
            model.strip_prefix('(')
                .and_then(|model| model.strip_suffix(')'))
                .unwrap_or(model),
            "(O)",
        ),
        None => (selected, ""),
    };
    let (name, effort) = [
        ("Extra High", "-xhigh", " XH"),
        ("High", "-high", " H"),
        ("Medium", "-medium", " M"),
        ("Low", "-low", " L"),
    ]
    .into_iter()
    .find_map(|(level, id_suffix, short)| {
        let name = model.strip_suffix(id_suffix)
            .or_else(|| model.strip_suffix(level)?.strip_suffix(' '))
            .or_else(|| model.strip_suffix(')')?.strip_suffix(level)?.strip_suffix(" ("))?;
        Some((name, short))
    })
    .unwrap_or((model, ""));
    let name = match name {
        "Gemini 4 Neon" | "gemini-4-neon" | "Neon" | "neon" => "G4-Neo",
        "Gemini 4 Argon" | "gemini-4-argon" | "Argon" | "argon" => "G4-Arg",
        "Gemini 4 Hydrogen" | "gemini-4-hydrogen" | "Hydrogen" | "hydrogen" => "G4-Hyd",
        "Gemini 4 Carbon" | "gemini-4-carbon" | "Carbon" | "carbon" => "G4-Car",
        "gemini-flash" => "Gemini Flash",
        name => name,
    };
    if effort.is_empty() && mode.is_empty() {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("{name}{effort}{mode}"))
    }
}

pub fn conversation_model<'a>(
    desktop: Option<&'a Desktop>,
    row: Option<&'a Row>,
) -> Option<&'a str> {
    desktop.and_then(|desktop| desktop.selected_model.as_ref().map(|model| model.name.as_str()))
        .or_else(|| row.map(|row| row.execution.model.as_str()).filter(|model| !model.is_empty()))
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Codex,
    Antigravity,
    Claude,
}

impl Filter {
    pub fn includes(self, row: &Row) -> bool {
        match self {
            Self::All => true,
            Self::Codex => crate::provider::Provider::of(&row.id) == crate::provider::Provider::Codex,
            Self::Antigravity => id(&row.id).is_some(),
            Self::Claude => crate::claude::id(&row.id).is_some(),
        }
    }
}

#[derive(Default)]
pub struct View {
    pub detected: bool,
    pub available: bool,
    pub revision: u64,
    pub rows: Vec<Row>,
    pub query: String,
    pub matches: HashMap<String, SearchHit>,
}

impl View {
    pub fn counts(&self) -> (usize, usize, usize) {
        self.rows.iter().filter(|row| row.parent_id.is_none()).fold(
            (0, 0, 0),
            |(busy, waiting, new), row| {
                (
                    busy + usize::from(row.state == "Busy"),
                    waiting + usize::from(row.state == "Waiting"),
                    new + usize::from(row.newly_completed()),
                )
            },
        )
    }
}

fn observe_foreground_chat(shared: &mut crate::Shared, chat: Option<String>) {
    if shared.antigravity_foreground_chat == chat {
        return;
    }
    if let Some(id) = &chat {
        if shared.antigravity.rows.iter().any(|row| row.id == *id && row.newly_completed())
            && !shared.antigravity_opened.contains(id)
        {
            shared.antigravity_opened.push(id.clone());
        }
    }
    shared.antigravity_foreground_chat = chat;
}

pub fn executable() -> Option<PathBuf> {
    [
        env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("Programs")),
        env::var_os("ProgramFiles").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    .filter(|path| path.is_absolute())
    .map(|path| path.join("Antigravity").join("Antigravity.exe"))
    .find(|path| path.is_file())
    .or_else(navigation::registered_executable)
}

fn database_path() -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os("USERPROFILE")?);
    path.is_absolute()
        .then(|| path.join(".gemini/antigravity/conversation_summaries.db"))
}

pub(crate) fn reply_directory(id: &str) -> Option<String> {
    open_index(&database_path()?).ok()?.query_row(
        "SELECT CASE WHEN json_valid(workspace_uris) THEN json_extract(workspace_uris, '$[0]') END
         FROM conversation_summaries WHERE conversation_id=?1", [id], |row| row.get(0),
    ).ok()
}

pub(crate) fn conversation_title(id: &str) -> Option<String> {
    let (title, preview): (String, String) = open_index(&database_path()?).ok()?.query_row(
        "SELECT coalesce(title,''), substr(coalesce(preview,''),1,2500)
         FROM conversation_summaries WHERE conversation_id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).ok()?;
    let summary = content::visible_prompt(&preview);
    let label: String = [title.trim(), summary.lines().next().unwrap_or("").trim()]
        .into_iter()
        .find(|s| !s.is_empty())?
        .chars()
        .take(128)
        .collect();
    (!label.is_empty()).then_some(label)
}

fn open_index(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let has_sidecars = ["db-wal", "db-shm"]
        .iter()
        .all(|extension| path.with_extension(extension).is_file());
    let db = if has_sidecars {
        Connection::open_with_flags(path, flags)?
    } else {
        // An immutable snapshot will never create WAL or shared-memory files.
        let encoded = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Unsupported Antigravity index path"))?;
        let encoded = encoded.strip_prefix(r"\\?\").unwrap_or(encoded);
        let uri = encoded
            .bytes()
            .map(|byte| match byte {
                b'\\' => "/".into(),
                b'/' | b':' | b'-' | b'_' | b'.' => char::from(byte).to_string(),
                byte if byte.is_ascii_alphanumeric() => char::from(byte).to_string(),
                byte => format!("%{byte:02X}"),
            })
            .collect::<String>();
        Connection::open_with_flags(
            format!("file:///{uri}?mode=ro&immutable=1"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )?
    };
    db.busy_timeout(Duration::from_millis(175))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    Ok(db)
}

#[derive(PartialEq)]
struct Record {
    id: String,
    parent: Option<String>,
    title: String,
    preview: String,
    project: String,
    root: String,
    touched: String,
    state: &'static str,
}

fn proto_number(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 { return None; }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 { return Some(value); }
    }
    None
}

fn proto_fields(mut bytes: &[u8], field: u64) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        while !bytes.is_empty() {
            let tag = proto_number(&mut bytes)?;
            let length = match tag & 7 {
                0 => { proto_number(&mut bytes)?; continue; }
                1 => 8,
                2 => usize::try_from(proto_number(&mut bytes)?).ok()?,
                5 => 4,
                _ => return None,
            };
            let (value, rest) = bytes.split_at_checked(length)?;
            bytes = rest;
            if tag & 7 == 2 && tag >> 3 == field { return Some(value); }
        }
        None
    })
}

fn proto_bytes(bytes: &[u8], field: u64) -> Option<&[u8]> {
    proto_fields(bytes, field).next()
}

fn workflow_child(summary: &[u8]) -> bool {
    // Cascade summary → trajectory metadata → execution context → caller tool.
    // The caller name is structured provenance and is separate from the prompt.
    [17, 12, 1, 3, 2].into_iter()
        .try_fold(summary, proto_bytes)
        .is_some_and(|tool| tool == b"run_workflow")
}

fn records(db: &Connection) -> Result<Vec<Record>> {
    let metadata = if db.prepare("SELECT raw_summary FROM conversation_summaries LIMIT 0").is_ok() {
        "CASE WHEN length(raw_summary) <= 65536 THEN raw_summary END"
    } else {
        "NULL"
    };
    let mut query = db.prepare(&format!("SELECT conversation_id, nullif(parent_conversation_id,''),
        coalesce(title,''), substr(coalesce(preview,''),1,2500), coalesce(project_id,''),
        coalesce(CASE WHEN json_valid(workspace_uris) THEN json_extract(workspace_uris,'$[0]') END,''),
        coalesce(last_modified_time,''), coalesce(status,''), coalesce(killed,0), coalesce(not_fully_idle,0),
        {metadata} FROM conversation_summaries ORDER BY last_modified_time DESC LIMIT 4000"))?;
    let items = query.query_map([], |row| {
        if matches!(row.get_ref(10)?, rusqlite::types::ValueRef::Blob(metadata) if workflow_child(metadata)) {
            return Ok(None);
        }
        let status: String = row.get(7)?;
        let killed: bool = row.get(8)?;
        let active: bool = row.get(9)?;
        let state = if killed {
            "Stopped"
        } else {
            match status.as_str() {
                "CASCADE_RUN_STATUS_RUNNING" => "Busy",
                "CASCADE_RUN_STATUS_WAITING_FOR_USER"
                | "CASCADE_RUN_STATUS_WAITING_FOR_USER_INPUT" => "Waiting",
                "CASCADE_RUN_STATUS_ERROR" => "Failed",
                "CASCADE_RUN_STATUS_IDLE" if active => "Busy",
                "CASCADE_RUN_STATUS_IDLE" => "Done",
                _ => "Unknown",
            }
        };
        Ok(Some(Record {
            id: row.get(0)?,
            parent: row.get(1)?,
            title: row.get(2)?,
            preview: row.get(3)?,
            project: row.get(4)?,
            root: row.get(5)?,
            touched: row.get(6)?,
            state,
        }))
    })?;
    let mut rows = Vec::new();
    for record in items {
        if let Some(record) = record?.filter(|record| valid_id(&record.id)) {
            rows.push(record);
        }
    }
    Ok(rows)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    pub text: String,
    chunk: i64,
    user: bool,
}

fn indexed_matches(db: &Connection, query: &str) -> Result<HashMap<String, SearchHit>> {
    if query.trim().is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = db.prepare(
        "WITH hits AS (
        SELECT conversation_id, chunk_index, user_body, agent_body,
        instr(lower(user_body),lower(?1)) AS u, instr(lower(agent_body),lower(?1)) AS a
        FROM conversations_fts)
        SELECT conversation_id, CASE WHEN u>0 THEN substr(user_body,max(u-48,1),240)
        ELSE substr(agent_body,max(a-48,1),240) END, CAST(chunk_index AS INTEGER),
        coalesce(u,0)>0 FROM hits
        WHERE u>0 OR a>0 ORDER BY CAST(chunk_index AS INTEGER) DESC LIMIT 4000",
    )?;
    let rows = stmt.query_map([query], |r| {
        Ok((r.get::<_, String>(0)?, SearchHit {
            text: r.get(1)?, chunk: r.get(2)?, user: r.get(3)?,
        }))
    })?;
    let mut matches = HashMap::new();
    for item in rows {
        let (id, snippet) = item?;
        if valid_id(&id) {
            matches.entry(format!("{PREFIX}{id}")).or_insert(snippet);
        }
    }
    Ok(matches)
}

fn project_label(root: &str) -> String {
    let name = root
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let mut bytes = name.bytes().peekable();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut next = bytes.clone();
            if let Some(value) = next
                .next()
                .and_then(|x| char::from(x).to_digit(16))
                .zip(next.next().and_then(|x| char::from(x).to_digit(16)))
            {
                decoded.push((value.0 * 16 + value.1) as u8);
                bytes = next;
                continue;
            }
        }
        decoded.push(byte);
    }
    String::from_utf8_lossy(&decoded).chars().take(48).collect()
}

fn project_rows(
    records: &[Record],
    prompts: &content::ListPrompts,
    previous: &[Row],
    opened: &[String],
    running: bool,
) -> Vec<Row> {
    let known: HashMap<_, _> = previous.iter().map(|row| (row.id.as_str(), row)).collect();
    let available: std::collections::HashSet<_> =
        records.iter().map(|record| record.id.as_str()).collect();
    records
        .iter()
        .map(|record| {
            let id = format!("{PREFIX}{}", record.id);
            let at = chrono::DateTime::parse_from_rfc3339(&record.touched)
                .ok()
                .map(|time| time.timestamp_millis() as f64 / 1000.)
                .unwrap_or_default();
            let old = known.get(id.as_str()).copied();
            let state = if !running && matches!(record.state, "Busy" | "Waiting") {
                "Unknown"
            } else {
                record.state
            };
            let completed = state == "Done"
                && old.is_some_and(|r| {
                    r.newly_completed()
                        || (matches!(r.state.as_str(), "Busy" | "Waiting") && at >= r.updated_at)
                });
            let summary = content::visible_prompt(&record.preview);
            let label: String = [
                record.title.trim(),
                summary.lines().next().unwrap_or("").trim(),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("Untitled chat")
            .chars()
            .take(128)
            .collect();
            let prompt = prompts.get(&record.id)
                .unwrap_or(if summary == label { "" } else { summary });
            let project = project_label(&record.root);
            let tags = if project.is_empty() {
                Vec::new()
            } else {
                vec![Tag {
                    key: format!(
                        "antigravity-project:{}",
                        if record.project.is_empty() {
                            &record.root
                        } else {
                            &record.project
                        }
                    ),
                    label: project,
                    kind: Kind::Project,
                    ..Tag::default()
                }]
            };
            Row {
                parent_id: record
                    .parent
                    .as_ref()
                    .filter(|parent| *parent != &record.id && available.contains(parent.as_str()))
                    .map(|parent| format!("{PREFIX}{parent}")),
                is_unread: Some(completed && !opened.contains(&id)),
                id,
                label,
                prompt: prompt.to_owned(),
                state: state.into(),
                tags,
                execution: crate::telemetry::Execution {
                    model: prompts.model(&record.id).unwrap_or_default().to_owned(),
                    ..Default::default()
                },
                updated_at: at,
                activity: Activity {
                    last_at: (at > 0.).then_some(at),
                    last_kind: "index_update".into(),
                    ..Activity::default()
                },
                ..Row::default()
            }
        })
        .collect()
}

pub fn start(state: &State, stop: &Stop) -> Option<thread::JoinHandle<()>> {
    let app = executable()?;
    let index = database_path()?;
    let root = index.parent()?.to_owned();
    state.lock().unwrap().antigravity = Arc::new(View {
        detected: true,
        ..View::default()
    });
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new()
        .name("antigravity-index".into())
        .spawn(move || {
            let mut previous = Vec::new();
            let mut prompts = content::ListPrompts::default();
            let mut was_running = false;
            let mut next = Instant::now();
            let mut index_stamp = None;
            let mut last_refresh = 0;
            while !stop.load(Ordering::Relaxed) {
                let (view, enabled, query, mut opened, foreground, refresh) = {
                    let mut shared = state.lock().unwrap();
                    (
                        shared.antigravity.clone(),
                        shared.antigravity_enabled,
                        shared.antigravity_query.clone(),
                        std::mem::take(&mut shared.antigravity_opened),
                        shared.antigravity_foreground_chat.clone(),
                        shared.provider_list_refresh,
                    )
                };
                let due = Instant::now() >= next;
                let forced = last_refresh != refresh;
                last_refresh = refresh;
                let installed = if due || forced { app.is_file() } else { view.detected };
                if enabled
                    && (due || forced || view.query != query || !opened.is_empty())
                    && installed
                    && index.is_file()
                {
                    let running = (due || forced)
                        .then(|| navigation::running(&app))
                        .unwrap_or(was_running);
                    let stamp = [index.clone(), index.with_extension("db-wal")]
                        .map(|p| fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok())));
                    let index_changed = forced || !view.available || index_stamp.as_ref() != Some(&stamp);
                    let mut updated = None;
                    if index_changed || view.query != query {
                        if let Ok(db) = open_index(&index) {
                            if let Ok(latest) = records(&db) {
                                let mut changed = latest != previous;
                                if index_changed || changed {
                                    let ids: Vec<_> = latest.iter().map(|record| record.id.as_str()).collect();
                                    changed |= prompts.refresh_index(&db, &ids).unwrap_or(false);
                                }
                                let matches = indexed_matches(&db, &query).unwrap_or_default();
                                changed |= query != view.query || matches != view.matches;
                                updated = Some((query, matches, changed));
                                previous = latest;
                                index_stamp = Some(stamp);
                            } else {
                                index_stamp = None;
                            }
                        } else {
                            index_stamp = None;
                        }
                    }
                    if view.available || updated.is_some() {
                        let ids: Vec<_> = previous.iter().map(|record| record.id.as_str()).collect();
                        let mut changed = prompts.refresh_transcripts(&root, &ids, forced);
                        changed |= prompts.refresh_recorded_models(&root, &ids, forced);
                        if !view.available || changed || running != was_running || !opened.is_empty()
                            || updated.as_ref().is_some_and(|(_, _, changed)| *changed)
                        {
                            opened.extend(foreground);
                            let rows = project_rows(&previous, &prompts, &view.rows, &opened, running);
                            let (query, matches, _) = updated.unwrap_or_else(|| (view.query.clone(), view.matches.clone(), false));
                            let mut shared = state.lock().unwrap();
                            if shared.antigravity.revision == view.revision && shared.antigravity_enabled {
                                shared.antigravity = Arc::new(View {
                                    detected: true,
                                    available: true,
                                    revision: view.revision + 1,
                                    rows,
                                    query,
                                    matches,
                                });
                            }
                        }
                    }
                    was_running = running;
                } else if due && (view.detected != installed || view.available) {
                    let mut shared = state.lock().unwrap();
                    if shared.antigravity.revision == view.revision
                        && shared.antigravity_enabled == enabled
                    {
                        shared.antigravity = Arc::new(View {
                            detected: installed,
                            revision: view.revision + 1,
                            ..View::default()
                        });
                    }
                    previous.clear();
                    prompts = content::ListPrompts::default();
                    index_stamp = None;
                }
                if due {
                    next = Instant::now() + INTERVAL;
                }
                thread::sleep(Duration::from_millis(180));
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_children_are_filtered_by_call_metadata_not_prompt() {
        let wrap = |tag: &[u8], bytes: &[u8]| {
            let mut field = tag.to_vec();
            field.push(bytes.len() as u8);
            field.extend_from_slice(bytes);
            field
        };
        let caller = wrap(&[0x12], b"run_workflow");
        let context = wrap(&[0x0a], &wrap(&[0x1a], &caller));
        let metadata = wrap(&[0x62], &context);
        assert!(workflow_child(&wrap(&[0x8a, 0x01], &metadata)));
        assert!(!workflow_child(&wrap(&[0x0a], b"run_workflow")));
        assert!(!workflow_child(&[0x8a, 0x01, 0xff]));
    }

    #[test]
    #[ignore = "Verifies a specified workflow child against the live Antigravity index"]
    fn local_workflow_filter_smoke() -> Result<()> {
        let id = std::env::var("SESSION_BAR_AG_WORKFLOW_ID")?;
        let path = database_path().ok_or_else(|| anyhow::anyhow!("Antigravity index unavailable"))?;
        let db = open_index(&path)?;
        let raw: Vec<u8> = db.query_row(
            "SELECT CASE WHEN length(raw_summary)<=65536 THEN raw_summary END FROM conversation_summaries WHERE conversation_id=?",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(workflow_child(&raw), "The sample does not have workflow provenance");
        let rows = records(&db)?;
        anyhow::ensure!(!rows.is_empty() && !rows.iter().any(|row|row.id == id), "Workflow filtering did not produce the expected desktop list");
        println!("Verified exact workflow sample is hidden; {} conversations remain", rows.len());
        Ok(())
    }

    #[test]
    fn index_keeps_sources_distinct_and_only_flags_observed_completion() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE conversation_summaries(conversation_id, parent_conversation_id, title, preview,
                project_id, workspace_uris, last_modified_time, status, killed, not_fully_idle);
            CREATE TABLE conversations_fts(conversation_id, chunk_index, user_body, agent_body);
            INSERT INTO conversation_summaries VALUES ('4bc72595-09df-402a-bf55-38b1bb7e1361',NULL,'','第一行\nSecond',
                'project','[\"file:///C:/work/Some%20Project\"]','2026-03-05 09:20:45.5032853+00:00','CASCADE_RUN_STATUS_RUNNING',0,1);
            INSERT INTO conversations_fts VALUES ('4bc72595-09df-402a-bf55-38b1bb7e1361',0,'Some prompt','Mark 80% as visible');").unwrap();
        let prompts = content::ListPrompts::default();
        let first = project_rows(&records(&db).unwrap(), &prompts, &[], &[], true);
        assert_eq!(first[0].label, "第一行");
        assert_eq!(first[0].tags[0].label, "Some Project");
        assert!(first[0].updated_at > 0.);
        assert_eq!(first[0].state, "Busy");
        let codex = Row {
            id: id(&first[0].id).unwrap().into(),
            ..Row::default()
        };
        assert!(Filter::Codex.includes(&codex) && !Filter::Codex.includes(&first[0]));
        assert!(Filter::Antigravity.includes(&first[0]) && !Filter::Antigravity.includes(&codex));
        assert!(Filter::All.includes(&first[0]) && Filter::All.includes(&codex));
        assert_eq!(
            indexed_matches(&db, "80%").unwrap()[&first[0].id].text,
            "Mark 80% as visible"
        );
        assert!(indexed_matches(&db, "%'").unwrap().is_empty());

        db.execute(
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE',not_fully_idle=0",
            [],
        )
        .unwrap();
        let latest = records(&db).unwrap();
        assert!(!project_rows(&latest, &prompts, &[], &[], true)[0].newly_completed());
        let completed = project_rows(&latest, &prompts, &first, &[], true);
        assert!(completed[0].newly_completed());
        assert!(
            !project_rows(&latest, &prompts, &completed, &[first[0].id.clone()], true)[0].newly_completed()
        );
    }

    #[test]
    fn selecting_a_desktop_chat_clears_only_its_current_unread_result() {
        let records = [
            ("4bc72595-09df-402a-bf55-38b1bb7e1361", "First"),
            ("4bc72595-09df-402a-bf55-38b1bb7e1362", "Second"),
        ].map(|(id, title)| Record {
            id: id.into(), parent: None, title: title.into(), preview: String::new(),
            project: String::new(), root: String::new(), touched: String::new(), state: "Done",
        });
        let prompts = content::ListPrompts::default();
        let ids = records.each_ref().map(|record| format!("{PREFIX}{}", record.id));
        let mut shared = crate::Shared {
            antigravity: Arc::new(View {
                rows: ids.iter().map(|id| Row {
                    id: id.clone(), state: "Done".into(), is_unread: Some(true), ..Default::default()
                }).collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        observe_foreground_chat(&mut shared, Some(ids[0].clone()));
        observe_foreground_chat(&mut shared, Some(ids[0].clone()));
        assert_eq!(shared.antigravity_opened, [ids[0].clone()]);
        observe_foreground_chat(&mut shared, None);
        let opened = std::mem::take(&mut shared.antigravity_opened);
        let mut rows = project_rows(&records, &prompts, &shared.antigravity.rows, &opened, true);
        assert!(!rows[0].newly_completed());
        assert!(rows[1].newly_completed());

        rows[0].state = "Busy".into();
        let next = project_rows(&records, &prompts, &rows, &[], true);
        assert!(next[0].newly_completed());
        assert!(next[1].newly_completed());
        let viewed = project_rows(&records, &prompts, &rows, &ids[..1], true);
        assert!(!viewed[0].newly_completed());
        assert!(viewed[1].newly_completed());
    }

    #[test]
    fn list_uses_the_latest_indexed_prompt_when_summary_only_repeats_the_title() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE VIRTUAL TABLE conversations_fts USING fts5(
                conversation_id UNINDEXED, chunk_index UNINDEXED, user_step_byte_offsets UNINDEXED, user_body);
            INSERT INTO conversations_fts VALUES ('4bc72595-09df-402a-bf55-38b1bb7e1361', 0, '[[3,0],[4,3]]', 'old最新'),
                ('4bc72595-09df-402a-bf55-38b1bb7e1361', 1, '[]', ''),
                ('4bc72595-09df-402a-bf55-38b1bb7e1361', -1, '[[99,0]]', 'ignore sentinel');",
        )?;
        let id = "4bc72595-09df-402a-bf55-38b1bb7e1361";
        let records = [Record {
            id: id.into(), parent: None, title: "Title".into(), preview: "Title".into(),
            project: String::new(), root: String::new(), touched: String::new(), state: "Done",
        }];
        let mut prompts = content::ListPrompts::default();
        assert!(project_rows(&records, &prompts, &[], &[], true)[0].prompt.is_empty());
        assert!(prompts.refresh_index(&db, &[id])?);
        assert_eq!(project_rows(&records, &prompts, &[], &[], true)[0].prompt, "最新");
        db.execute("UPDATE conversations_fts SET user_body='old新提问' WHERE chunk_index=0", [])?;
        assert!(prompts.refresh_index(&db, &[id])?);
        assert_eq!(project_rows(&records, &prompts, &[], &[], true)[0].prompt, "新提问");
        Ok(())
    }

    #[test]
    #[ignore = "Checks the live list projections without emitting any chat content"]
    fn local_list_preview_smoke() -> Result<()> {
        let path = database_path().ok_or_else(|| anyhow::anyhow!("Antigravity index unavailable"))?;
        let db = open_index(&path)?;
        let records = records(&db)?;
        let ids: Vec<_> = records.iter().map(|record| record.id.as_str()).collect();
        let mut prompts = content::ListPrompts::default();
        prompts.refresh_index(&db, &ids)?;
        prompts.refresh_transcripts(path.parent().unwrap(), &ids, true);
        prompts.refresh_recorded_models(path.parent().unwrap(), &ids, true);
        let rows = project_rows(&records, &prompts, &[], &[], true);
        let sample = std::env::var("SESSION_BAR_AG_PREVIEW_ID")?;
        let indexed = rows.iter().find(|row| id(&row.id) == Some(&sample)).unwrap();
        let (full, _) = read_preview(&sample)?;
        assert!(!full.is_empty() && indexed.prompt == crate::replies::prompt_excerpt(&full));
        println!("Antigravity list previews: {}/{}", rows.iter().filter(|row| !row.prompt.is_empty()).count(), rows.len());
        let models = rows.iter().filter(|row| !row.execution.model.is_empty()).count();
        assert!(models > 0, "At least one row must expose a recorded model");
        println!("Antigravity list models: {models}/{}", rows.len());
        Ok(())
    }
}
