//! Bounded local chat previews for hover and notifications.
use crate::Paths;
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 32_768;
const MAX_LINES: usize = 512;
type UserRevision = (String, String, i64, i64);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Preview {
    Text(String),
    Previous(String),
    Empty,
    Unavailable,
}
impl Preview {
    pub fn text(&self, zh: bool) -> String {
        match self {
            Self::Text(text) => format!("{}\n{text}", if zh { "最新回复" } else { "Latest reply" }),
            Self::Previous(text) => if zh {format!("最新一轮暂无可显示的回复\n\n**上一条可见回复**\n{text}")}
                else {format!("No visible reply in the latest exchange yet\n\n**Previous visible reply**\n{text}")},
            Self::Empty => if zh {
                "最新一轮暂无可显示的回复"
            } else {
                "No visible reply in the latest exchange yet"
            }
            .into(),
            Self::Unavailable => if zh {
                "最新回复暂不可用，稍后重试"
            } else {
                "Latest reply unavailable; retrying shortly"
            }
            .into(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    source: String,
    user: Option<UserRevision>,
    agents: Vec<(String, i64, i64)>,
}
#[derive(Default)]
pub struct Reader {
    cache: VecDeque<(String, Key, Preview)>,
    prompt: String,
    full_reply: bool,
    #[cfg(test)]
    body_reads: usize,
}
fn bound(history: &Connection, id: &str) -> i64 {
    history
        .query_row(
            "SELECT next_rollout_ordinal FROM thread_history_projection_state WHERE thread_id=?",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(i64::MAX)
        .max(0)
}

fn latest_prompt(history: &Connection, source: &str, limit: i64, turn: Option<&str>) -> Result<(Option<UserRevision>, String)> {
    const COLUMNS: &str = "SELECT item_id,turn_id,rollout_ordinal,updated_at_ordinal,
        CASE WHEN length(CAST(item_json AS BLOB))<=4194304 THEN item_json END
        FROM thread_items WHERE thread_id=?1 AND item_type='userMessage' AND rollout_ordinal<?2";
    let mut query = if turn.is_some() {
        history.prepare(&format!("{COLUMNS} AND turn_id=?3 ORDER BY rollout_ordinal DESC LIMIT 16"))?
    } else {
        history.prepare(&format!("{COLUMNS} ORDER BY rollout_ordinal DESC LIMIT 16"))?
    };
    let mut rows = if let Some(turn) = turn {
        query.query(params![source, limit, turn])?
    } else {
        query.query(params![source, limit])?
    };
    while let Some(row) = rows.next()? {
        let json: Option<String> = row.get(4)?;
        let raw = json.as_deref().and_then(crate::body::history_item_text);
        if raw.as_deref().is_some_and(crate::prompts::internal_context) {
            continue;
        }
        let prompt = raw.as_deref().map(crate::prompts::visible_text).unwrap_or_default();
        let key = (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        return Ok((Some(key), excerpt(&prompt)));
    }
    Ok((None, String::new()))
}

fn history_source(state: &Connection, history: &Connection, id: &str) -> Result<String> {
    let path = state.query_row(
        "SELECT rollout_path FROM threads WHERE id=? AND agent_path IS NULL",
        [id], |row| row.get::<_, Option<String>>(0),
    ).optional()?.flatten();
    if let Some(alias) = path.as_deref().and_then(|path| crate::prompts::alias(id, path)) {
        let projected = history.query_row(
            "SELECT next_rollout_ordinal FROM thread_history_projection_state WHERE thread_id=?",
            [&alias], |row| row.get::<_, i64>(0),
        ).optional().ok().flatten().is_some();
        let users = history.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_items WHERE thread_id=? AND item_type='userMessage' LIMIT 1)",
            [&alias], |row| row.get::<_, bool>(0),
        )?;
        if projected || users {
            return Ok(alias);
        }
    }
    Ok(id.to_owned())
}

impl Reader {
    pub fn read(&mut self, state: &Connection, history: &Connection, id: &str) -> Result<Preview> {
        let source = history_source(state, history, id)?;
        let limit = bound(history, &source);
        let (user, prompt) = latest_prompt(history, &source, limit, None)?;
        self.prompt = prompt;
        let mut agents = Vec::new();
        if let Some((_, turn, ordinal, _)) = &user {
            let mut q=history.prepare("SELECT item_id,rollout_ordinal,updated_at_ordinal FROM thread_items WHERE thread_id=? AND turn_id=? AND rollout_ordinal>? AND rollout_ordinal<? AND item_type='agentMessage' ORDER BY rollout_ordinal DESC LIMIT 16")?;
            agents = q
                .query_map(params![source, turn, ordinal, limit], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        let key = Key {
            source: source.clone(),
            user,
            agents,
        };
        if let Some(index) = self
            .cache
            .iter()
            .position(|(visible, cached, _)| visible == id && cached == &key)
        {
            let entry = self.cache.remove(index).unwrap();
            let value = entry.2.clone();
            self.cache.push_front(entry);
            return Ok(value);
        }
        let mut result = Preview::Empty;
        if let Some((_, turn, _, _)) = &key.user {
            let text_limit = if self.full_reply { -1_i64 } else { (LIMIT + 1) as i64 };
            let mut q=history.prepare("SELECT CASE WHEN length(CAST(item_json AS BLOB))<=4194304 AND json_valid(item_json) THEN json_extract(item_json,'$.phase') END,CASE WHEN length(CAST(item_json AS BLOB))<=4194304 AND json_valid(item_json) THEN CASE WHEN json_extract(item_json,'$.type')='agentMessage' AND coalesce(json_extract(item_json,'$.phase'),'')!='analysis' THEN CASE WHEN ?4<0 THEN json_extract(item_json,'$.text') ELSE substr(json_extract(item_json,'$.text'),1,?4) END END END FROM thread_items WHERE thread_id=?1 AND turn_id=?2 AND item_id=?3")?;
            for (item, _, _) in &key.agents {
                #[cfg(test)]
                {
                    self.body_reads += 1;
                }
                let (phase, text) = q.query_row(params![source, turn, item, text_limit], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                })?;
                if phase.as_deref() == Some("analysis") {
                    continue;
                }
                if let Some(text) = text {
                    let text = format_visible_reply(&text, self.full_reply);
                    if text.is_empty() {
                        continue;
                    }
                    if matches!(phase.as_deref(), Some("final" | "final_answer")) {
                        result = Preview::Text(text);
                        break;
                    }
                    if result == Preview::Empty {
                        result = Preview::Text(text);
                    }
                } else if result == Preview::Empty {
                    // Do not substitute an older reply when the newest body is absent.
                    result = Preview::Unavailable;
                    break;
                }
            }
        }
        self.cache.retain(|(visible, _, _)| visible != id);
        self.cache.push_front((id.into(), key, result.clone()));
        self.cache.truncate(8);
        Ok(result)
    }
}

fn after_annotation_marker(line: &str) -> Option<&str> {
    let (index, attributes) = line.strip_prefix(":codex-annotation{index=\"")?.split_once('"')?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if let Some(rest) = attributes.strip_prefix('}') {
        return Some(rest);
    }
    let (id, rest) = attributes.strip_prefix(" id=\"")?.split_once("\"}")?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
        .then_some(rest)
}

fn visible_reply(raw: &str) -> String {
    format_visible_reply(raw, false)
}

fn format_visible_reply(raw: &str, full: bool) -> String {
    let finish = |text: &str| {
        if full { text.trim().to_owned() } else { excerpt(text) }
    };
    if !raw.contains(":codex-annotation{") && !raw.contains("&#") {
        return finish(raw);
    }
    let mut fence = None;
    let mut text = String::new();
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let delimiter = &trimmed[..3];
            if fence == Some(delimiter) && trimmed == delimiter {
                fence = None;
            } else if fence.is_none() {
                fence = Some(delimiter);
            }
            text.push_str(line);
        } else if fence.is_some() {
            text.push_str(line);
        } else {
            let mut prose = line;
            while let Some(rest) = after_annotation_marker(prose.trim_start()) {
                prose = rest.trim_start_matches([' ', '\t']);
            }
            if prose.len() == line.len() || !prose.trim().is_empty() {
                text.push_str(&crate::prompts::decode_editor_spaces(prose));
            }
        }
    }
    finish(&text)
}

pub(crate) fn excerpt(raw: &str) -> String {
    let mut output = String::new();
    let mut lines = 0;
    let mut truncated = false;
    for (index, c) in raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .enumerate()
    {
        if index >= LIMIT || (c == '\n' && lines >= MAX_LINES - 1) {
            truncated = true;
            break;
        }
        if c == '\n' {
            lines += 1;
        }
        output.push(c);
    }
    if truncated {
        output.push('…');
    }
    output
}
pub(crate) fn prompt_excerpt(raw: &str) -> String {
    let mut chars = raw.trim().chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t');
    let mut text: String = chars.by_ref().take(540).collect();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}
fn open(paths: &Paths, name: &str) -> Result<Connection> {
    let db = Connection::open_with_flags(
        paths.home.join(name),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(200))?;
    db.execute_batch("PRAGMA query_only=ON;PRAGMA temp_store=MEMORY;PRAGMA cache_size=-512")?;
    Ok(db)
}
pub fn inspect(paths:&Paths,id:&str)->Result<()> {
    let state=open(paths,"state_5.sqlite")?;let history=open(paths,"thread_history_1.sqlite")?;
    let mut reader=Reader::default();let start=Instant::now();let result=reader.read(&state,&history,id)?;let cold_ms=start.elapsed().as_secs_f64()*1000.;
    let start=Instant::now();let _=reader.read(&state,&history,id)?;let warm_ms=start.elapsed().as_secs_f64()*1000.;
    let source=reader.cache.front().map(|(_,key,_)|key.source.as_str());
    println!("{}",serde_json::json!({"id":id,"history_source":source,"prompt":reader.prompt,"preview":result.text(crate::locale::chinese()),"cold_ms":cold_ms,"warm_ms":warm_ms,"mutations":false}));Ok(())
}
#[derive(Default)]
pub(crate) struct ChatReader {
    codex: Reader,
    databases: Option<(Connection, Connection)>,
}

impl ChatReader {
    pub(crate) fn notifications(full_reply: bool) -> Self {
        Self { codex: Reader { full_reply, ..Reader::default() }, databases: None }
    }

    pub(crate) fn read(&mut self, paths: &Paths, id: &str) -> Result<(String, Preview)> {
        if let Some(conversation) = crate::antigravity::id(id) {
            return if self.codex.full_reply { crate::antigravity::read_full_reply(conversation) }
                else { crate::antigravity::read_preview(conversation) };
        }
        if let Some(conversation) = crate::claude::id(id) {
            return if self.codex.full_reply { crate::claude::read_full_reply(conversation) }
                else { crate::claude::read_preview(conversation) };
        }
        self.open_codex(paths)?;
        let (state, history) = self.databases.as_ref().unwrap();
        let mut reply = self.codex.read(state, history, id)?;
        if reply == Preview::Empty {
            if let Some((_, key, _)) = self.codex.cache.front() {
                if let Some((_, _, ordinal, _)) = &key.user {
                    if let Some(previous) = previous_visible(history, &key.source, *ordinal)? {
                        reply = Preview::Previous(previous);
                    }
                }
            }
        }
        Ok((self.codex.prompt.clone(), reply))
    }

    pub(crate) fn completed_exchange(
        &mut self, paths: &Paths, id: &str, started: Option<f64>, completed: Option<f64>,
    ) -> Result<Option<(String, Preview)>> {
        self.open_codex(paths)?;
        let (state, history) = self.databases.as_ref().unwrap();
        completed_codex_exchange(state, history, id, started, completed, self.codex.full_reply)
    }

    fn open_codex(&mut self, paths: &Paths) -> Result<()> {
        if self.databases.is_none() {
            self.databases = Some((
                open(paths, "state_5.sqlite")?,
                open(paths, "thread_history_1.sqlite")?,
            ));
        }
        Ok(())
    }
}

fn completed_codex_exchange(
    state: &Connection, history: &Connection, id: &str, started: Option<f64>, completed: Option<f64>, full: bool,
) -> Result<Option<(String, Preview)>> {
    if started.is_none() && completed.is_none() {
        return Ok(None);
    }
    let source = history_source(state, history, id)?;
    let turn = history.query_row(
        "SELECT turn_id FROM thread_turns WHERE thread_id=?1 AND status='completed'
         AND (?2 IS NULL OR abs(started_at-?2)<0.001) AND (?3 IS NULL OR abs(completed_at-?3)<0.001)
         ORDER BY rollout_ordinal DESC LIMIT 1",
        params![source, started, completed], |row| row.get::<_, String>(0),
    ).optional()?;
    let Some(turn) = turn else { return Ok(None); };
    let limit = bound(history, &source);
    let max_chars = if full { -1 } else { (LIMIT + 1) as i64 };
    let text = history.query_row(
        "SELECT CASE WHEN ?4<0 THEN json_extract(item_json,'$.text')
                     ELSE substr(json_extract(item_json,'$.text'),1,?4) END
         FROM thread_items WHERE thread_id=?1 AND turn_id=?2 AND rollout_ordinal<?3
         AND item_type='agentMessage' AND CASE WHEN length(CAST(item_json AS BLOB))<=4194304
           AND json_valid(item_json) THEN json_extract(item_json,'$.phase') IN ('final','final_answer')
           AND trim(json_extract(item_json,'$.text'))<>'' ELSE 0 END
         ORDER BY rollout_ordinal DESC LIMIT 1",
        params![source, turn, limit, max_chars], |row| row.get::<_, String>(0),
    ).optional()?;
    let Some(text) = text else { return Ok(None); };
    let reply = format_visible_reply(&text, full);
    if reply.is_empty() {
        return Ok(None);
    }
    let (_, prompt) = latest_prompt(history, &source, limit, Some(&turn))?;
    Ok(Some((prompt, Preview::Text(reply))))
}

pub struct Service {
    tx: Option<mpsc::SyncSender<String>>,
    handle: Option<thread::JoinHandle<()>>,
    values: Arc<Mutex<HashMap<String, Preview>>>,
    revision: Arc<AtomicU64>,
    prompts: Arc<Mutex<HashMap<String,String>>>,
    last: Option<(String, u64, Instant)>,
}
impl Service {
    pub fn new(paths: Paths) -> Self {
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        let values = Arc::new(Mutex::new(HashMap::new()));
        let revision = Arc::new(AtomicU64::new(0));
        let prompts = Arc::new(Mutex::new(HashMap::new()));
        let prompt_output = prompts.clone();
        let (output, changed) = (values.clone(), revision.clone());
        let handle = thread::Builder::new()
            .name("chat-reply-preview".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let mut reader = ChatReader::default();
                loop {
                    let mut id = match rx.recv_timeout(Duration::from_secs(30)) {
                        Ok(id) => id,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            reader.databases = None;
                            continue;
                        }
                        Err(_) => break,
                    };
                    for latest in rx.try_iter() {
                        id = latest;
                    }
                    let result = match reader.read(&paths, &id) {
                        Ok((prompt, result)) => {
                            let mut cache = prompt_output.lock().unwrap();
                            if cache.get(&id) != Some(&prompt) {
                                if cache.len() >= 8 && !cache.contains_key(&id) { cache.clear(); }
                                cache.insert(id.clone(), prompt);
                                changed.fetch_add(1, Ordering::Release);
                            }
                            result
                        }
                        Err(_) => Preview::Unavailable,
                    };
                    let mut published = output.lock().unwrap();
                    if published.get(&id) != Some(&result) {
                        if published.len() >= 8 && !published.contains_key(&id) {
                            published.clear();
                        }
                        published.insert(id, result);
                        changed.fetch_add(1, Ordering::Release);
                    }
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            handle,
            values,
            revision,
            prompts,
            last: None,
        }
    }
    pub fn request(&mut self, id: &str, generation: u64) {
        if self.last.as_ref().is_some_and(|(last, event, at)| {
            last == id
                && (at.elapsed() < Duration::from_secs(1)
                    || (*event == generation && at.elapsed() < Duration::from_secs(5)))
        }) {
            return;
        }
        if self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(id.into()).is_ok())
        {
            self.last = Some((id.into(), generation, Instant::now()));
        }
    }
    pub fn peek(&self, id: &str) -> Option<Preview> {
        if self.handle.is_none() && self.tx.is_some() {
            Some(Preview::Unavailable)
        } else {
            self.values.lock().unwrap().get(id).cloned()
        }
    }
    pub fn prompt(&self,id:&str)->Option<String>{self.prompts.lock().unwrap().get(id).cloned()}
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn inactive(&mut self) {
        self.last = None;
    }
    // Native --self-test uses an in-memory reply without starting a worker.
    pub fn fixture(id: &str, text: &str) -> Self {
        Self {
            tx: None,
            handle: None,
            values: Arc::new(Mutex::new(HashMap::from([(
                id.into(),
                Preview::Text(text.into()),
            )]))),
            revision: Arc::new(AtomicU64::new(1)),
            prompts: Arc::new(Mutex::new(HashMap::new())),
            last: None,
        }
    }
}

fn previous_visible(history:&Connection, source:&str, user_ordinal:i64)->Result<Option<String>> {
    let mut query=history.prepare("SELECT CASE WHEN length(CAST(item_json AS BLOB))<=4194304 AND json_valid(item_json)
        AND coalesce(json_extract(item_json,'$.phase'),'')!='analysis' THEN substr(json_extract(item_json,'$.text'),1,32769) END
        FROM thread_items WHERE thread_id=? AND rollout_ordinal<? AND item_type='agentMessage' ORDER BY rollout_ordinal DESC LIMIT 16")?;
    let mut rows=query.query(params![source,user_ordinal])?;
    while let Some(row)=rows.next()? {
        if let Some(text) = row.get::<_, Option<String>>(0)? {
            let text = visible_reply(&text);
            if !text.is_empty() {
                return Ok(Some(text));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
#[test]
fn previous_visible_reply_respects_latest_prompt_and_excludes_analysis() {
    let history=Connection::open_in_memory().unwrap();
    history.execute_batch("CREATE TABLE thread_items(thread_id,rollout_ordinal,item_type,item_json);
        INSERT INTO thread_items VALUES('chat',1,'agentMessage','{\"phase\":\"commentary\",\"text\":\"visible\"}'),
            ('chat',2,'agentMessage','{\"phase\":\"analysis\",\"text\":\"hidden\"}'),
            ('chat',4,'agentMessage','{\"phase\":\"final_answer\",\"text\":\"new\"}');").unwrap();
    assert_eq!(previous_visible(&history,"chat",3).unwrap().as_deref(),Some("visible"));
}
impl Drop for Service {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ROOT: &str = "11111111-1111-4111-8111-111111111111";
    const ALIAS: &str = "22222222-2222-4222-8222-222222222222";
    fn schema(state: &Connection, history: &Connection) {
        state
            .execute_batch(
                "CREATE TABLE threads(id TEXT,rollout_path TEXT,archived INTEGER,agent_path TEXT);",
            )
            .unwrap();
        state
            .execute("INSERT INTO threads VALUES(?,NULL,0,NULL)", [ROOT])
            .unwrap();
        history.execute_batch("CREATE TABLE thread_items(thread_id TEXT,turn_id TEXT,item_id TEXT,item_type TEXT,rollout_ordinal INTEGER,updated_at_ordinal INTEGER,item_json TEXT,PRIMARY KEY(thread_id,turn_id,item_id));
            CREATE INDEX user_head ON thread_items(thread_id,rollout_ordinal) WHERE item_type='userMessage';
            CREATE INDEX turn_page ON thread_items(thread_id,turn_id,rollout_ordinal);
            CREATE TABLE thread_history_projection_state(thread_id TEXT PRIMARY KEY,next_rollout_ordinal INTEGER);").unwrap();
    }
    fn insert(
        db: &Connection,
        source: &str,
        turn: &str,
        id: &str,
        kind: &str,
        ordinal: i64,
        phase: &str,
        text: &str,
    ) {
        let item = serde_json::json!({"type":kind,"phase":phase,"text":text});
        db.execute(
            "INSERT OR REPLACE INTO thread_items VALUES(?,?,?,?,?,?,?)",
            params![source, turn, id, kind, ordinal, ordinal, item.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn completion_notification_reads_the_exact_final_even_without_a_user_item() {
        let (state, history) = (Connection::open_in_memory().unwrap(), Connection::open_in_memory().unwrap());
        schema(&state, &history);
        history.execute_batch("CREATE TABLE thread_turns(thread_id,turn_id,status,started_at,completed_at,rollout_ordinal);").unwrap();
        history.execute("INSERT INTO thread_turns VALUES (?,'old','completed',10,20,1), (?,'current','completed',21,30,3)", params![ROOT,ROOT]).unwrap();
        insert(&history, ROOT, "old", "final", "agentMessage", 2, "final_answer", "previous answer");
        insert(&history, ROOT, "current", "progress", "agentMessage", 4, "commentary", "work in progress");
        assert_eq!(completed_codex_exchange(&state, &history, ROOT, Some(21.), Some(30.), true).unwrap(), None);
        insert(&history, ROOT, "current", "final", "agentMessage", 5, "final_answer", "current answer");
        assert_eq!(completed_codex_exchange(&state, &history, ROOT, Some(21.), Some(30.), true).unwrap(),
            Some((String::new(), Preview::Text("current answer".into()))));
        assert_eq!(completed_codex_exchange(&state, &history, ROOT, Some(21.), Some(40.), true).unwrap(), None);
    }

    #[test]
    fn codex_hover_extracts_annotation_comments_and_selects_the_finished_reply() {
        let (state, history) = (Connection::open_in_memory().unwrap(), Connection::open_in_memory().unwrap());
        schema(&state, &history);
        let raw = "# Response annotations:\nInternal instructions\n<response-annotations>\n[{\"text\":\"Selected quote\",\"annotation\":\"这个参数&#x20;需要再核对\"}]\n</response-annotations>\n\n## My request:\n";
        let user = |text: &str| serde_json::json!({"type":"userMessage","content":[{"type":"text","text":text}]}).to_string();
        history.execute("INSERT INTO thread_items VALUES(?,'turn','u','userMessage',1,1,?)",
            params![ROOT, user(raw)]).unwrap();
        history.execute("INSERT INTO thread_items VALUES(?,'turn','metadata','userMessage',3,3,?)",
            params![ROOT, user("<environment_context>\ninternal\n</environment_context>")]).unwrap();
        insert(&history, ROOT, "turn", "answer", "agentMessage", 2, "final_answer",
            ":codex-annotation{index=\"1\" id=\"sample\"} 已核对&#x20;该参数。\n:codex-annotation{index=\"2\"}");
        insert(&history, ROOT, "turn", "progress", "agentMessage", 4, "commentary", "后续进度。");
        let mut reader = Reader::default();
        assert_eq!(reader.read(&state, &history, ROOT).unwrap(), Preview::Text("已核对 该参数。".into()));
        assert_eq!(reader.prompt, "这个参数 需要再核对");
        assert_eq!(crate::tags::simplify_prompt(raw), reader.prompt);
    }

    #[test]
    fn codex_preview_preserves_real_request_text_and_literal_code() {
        let wrapped = "# Files mentioned by the user:\nmock.png\n## My request:\n检查这一行&#x20;以及下面一行。\n<image name=\"test\">";
        assert_eq!(crate::prompts::visible_text(wrapped), "检查这一行 以及下面一行。");
        let raw = "正常正文\n## My request:\n请保留 Markdown 标题。";
        assert_eq!(crate::prompts::visible_text(raw), raw);
        let code = "~~~text\n:codex-annotation{index=\"1\"}\n&#x20;\n~~~";
        assert_eq!(visible_reply(code), code);
    }
    #[test]
    fn latest_visible_reply_is_bound_to_latest_user_and_warm_reads_skip_bodies() {
        let (s, h) = (
            Connection::open_in_memory().unwrap(),
            Connection::open_in_memory().unwrap(),
        );
        schema(&s, &h);
        insert(
            &h,
            ROOT,
            "one",
            "u",
            "userMessage",
            1,
            "",
            "Prompt should never be shown",
        );
        insert(
            &h,
            ROOT,
            "one",
            "a",
            "agentMessage",
            2,
            "commentary",
            "Current visible response",
        );
        insert(
            &h,
            ROOT,
            "one",
            "hidden",
            "agentMessage",
            3,
            "analysis",
            "Private reasoning",
        );
        insert(
            &h,
            ROOT,
            "one",
            "tool",
            "commandExecution",
            4,
            "",
            "Tool output",
        );
        let mut reader = Reader::default();
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Text("Current visible response".into())
        );
        let reads = reader.body_reads;
        reader.read(&s, &h, ROOT).unwrap();
        assert_eq!(reader.body_reads, reads);
        h.execute(
            "UPDATE thread_items SET updated_at_ordinal=10,item_json=? WHERE item_id='a'",
            [
                serde_json::json!({"type":"agentMessage","phase":"final","text":"Edited response"})
                    .to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Text("Edited response".into())
        );
        insert(
            &h,
            ROOT,
            "two",
            "new-u",
            "userMessage",
            11,
            "",
            "A newer prompt",
        );
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Empty,
            "Never show the previous turn's answer for a new prompt"
        );
        insert(
            &h,
            ROOT,
            "one",
            "wrong-turn",
            "agentMessage",
            12,
            "final",
            "Late old turn output",
        );
        assert_eq!(reader.read(&s, &h, ROOT).unwrap(), Preview::Empty);
        insert(
            &h,
            ROOT,
            "two",
            "new-a",
            "agentMessage",
            13,
            "final",
            "Latest response",
        );
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Text("Latest response".into())
        );
    }
    #[test]
    fn resumed_sources_and_projection_restarts_do_not_leak_old_replies() {
        let (s, h) = (
            Connection::open_in_memory().unwrap(),
            Connection::open_in_memory().unwrap(),
        );
        schema(&s, &h);
        insert(&h, ROOT, "old", "u", "userMessage", 50, "", "Old prompt");
        insert(
            &h,
            ROOT,
            "old",
            "a",
            "agentMessage",
            51,
            "final",
            "Old answer",
        );
        insert(&h, ALIAS, "new", "u", "userMessage", 1, "", "New prompt");
        insert(
            &h,
            ALIAS,
            "new",
            "a",
            "agentMessage",
            2,
            "final",
            "Resumed answer",
        );
        s.execute(
            "UPDATE threads SET rollout_path=?",
            [format!("rollout-date-{ROOT}_{ALIAS}.jsonl")],
        )
        .unwrap();
        let mut reader = Reader::default();
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Text("Resumed answer".into())
        );
        h.execute(
            "INSERT INTO thread_history_projection_state VALUES(?,0)",
            [ALIAS],
        )
        .unwrap();
        assert_eq!(reader.read(&s, &h, ROOT).unwrap(), Preview::Empty);
        h.execute(
            "UPDATE thread_history_projection_state SET next_rollout_ordinal=2",
            [],
        )
        .unwrap();
        assert_eq!(reader.read(&s, &h, ROOT).unwrap(), Preview::Empty);
        h.execute(
            "UPDATE thread_history_projection_state SET next_rollout_ordinal=3",
            [],
        )
        .unwrap();
        assert_eq!(
            reader.read(&s, &h, ROOT).unwrap(),
            Preview::Text("Resumed answer".into())
        );
    }
    #[test]
    fn long_unicode_and_multiline_replies_are_bounded() {
        let (s, h) = (
            Connection::open_in_memory().unwrap(),
            Connection::open_in_memory().unwrap(),
        );
        schema(&s, &h);
        insert(&h, ROOT, "t", "u", "userMessage", 1, "", "prompt");
        insert(
            &h,
            ROOT,
            "t",
            "a",
            "agentMessage",
            2,
            "final",
            &"最新回复内容".repeat(20000),
        );
        let Preview::Text(text) = Reader::default().read(&s, &h, ROOT).unwrap() else {
            panic!("Missing long reply")
        };
        assert_eq!(text.chars().count(), LIMIT + 1);
        assert!(text.ends_with('…'));
        let mut notifications = ChatReader::notifications(true);
        let reply = notifications.codex.read(&s, &h, ROOT).unwrap();
        assert_eq!(reply, Preview::Text("最新回复内容".repeat(20000)));
        let multiline = excerpt(&"line\n".repeat(100));
        assert_eq!(multiline.lines().count(), 100);
        assert!(excerpt(&"line\n".repeat(MAX_LINES+1)).lines().count() <= MAX_LINES);
        assert!(!excerpt("safe\0content").contains('\0'));
    }
    #[test]
    fn asynchronous_hover_refresh_uses_local_read_only_databases() {
        let root = crate::guard::test_workspace()
            .join("tmp")
            .canonicalize()
            .unwrap();
        let dir = root.join(format!("reply-worker-{}", std::process::id()));
        fs_create(&dir);
        let paths = Paths {
            home: dir.clone(),
            ..Paths::discover().unwrap()
        };
        let s = Connection::open(dir.join("state_5.sqlite")).unwrap();
        let h = Connection::open(dir.join("thread_history_1.sqlite")).unwrap();
        schema(&s, &h);
        insert(&h, ROOT, "t", "u", "userMessage", 1, "", "prompt");
        insert(
            &h,
            ROOT,
            "t",
            "a",
            "agentMessage",
            2,
            "final",
            "Reply from background worker",
        );
        let mut service = Service::new(paths.clone());
        assert_eq!(service.revision(), 0);
        service.request(ROOT, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while service.peek(ROOT).is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            service.peek(ROOT),
            Some(Preview::Text("Reply from background worker".into()))
        );
        assert!(open(&paths, "state_5.sqlite")
            .unwrap()
            .execute("DELETE FROM threads", [])
            .is_err());
        insert(
            &h,
            ROOT,
            "t",
            "a",
            "agentMessage",
            2,
            "final",
            "Fresh reply after change",
        );
        h.execute(
            "UPDATE thread_items SET updated_at_ordinal=3 WHERE item_id='a'",
            [],
        )
        .unwrap();
        service.inactive();
        service.request(ROOT, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        while service.peek(ROOT) != Some(Preview::Text("Fresh reply after change".into()))
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            service.peek(ROOT),
            Some(Preview::Text("Fresh reply after change".into()))
        );
        drop(service);
        drop(s);
        drop(h);
        std::fs::remove_dir_all(dir).unwrap();
    }
    fn fs_create(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
    }
}
