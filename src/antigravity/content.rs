//! Visible messages from the read-only desktop transcript and search index.
use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::replies::{excerpt, Preview};

struct Message { step: u64, user: bool, text: String }

#[derive(PartialEq, Eq)]
struct ListModel {
    step: u64,
    id: String,
}

#[derive(Default)]
struct Transcript {
    messages: Vec<Message>,
    model: Option<ListModel>,
}

fn conversation_model_id(id: &str) -> Option<&str> {
    (id.len() <= 100 && !id.is_empty()
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !id.split('-').any(|part| part == "worker"))
        .then_some(id)
}

pub(super) fn visible_prompt(raw: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    const METADATA: &str = "<ADDITIONAL_METADATA>";
    let raw = raw.trim();
    let Some(request) = raw.strip_prefix(OPEN) else { return raw; };
    if let Some((index, _)) = request.rmatch_indices(CLOSE).find(|(index, _)| {
        request[index + CLOSE.len()..].trim_start().starts_with(METADATA)
    }) {
        return request[..index].trim();
    }
    if let Some((user, tail)) = request.rsplit_once(CLOSE) {
        // A bounded summary can end in the middle of the metadata opener.
        let tail = tail.trim().trim_end_matches(['…', '.']);
        if METADATA.starts_with(tail) { return user.trim(); }
    }
    request.trim()
}

fn transcript(path: &Path, full_reply: bool) -> Result<Transcript> {
    let limit = if full_reply { 4 * 1024 * 1024 } else { 512 * 1024 };
    let mut file=File::open(path)?;
    let start=file.metadata()?.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(start))?;
    let mut tail=Vec::new();
    file.take(limit).read_to_end(&mut tail)?;
    let mut lines=tail.split_inclusive(|&b|b==b'\n');
    if start>0 {lines.next();}
    let mut transcript = Transcript::default();
    for line in lines {
        let Ok(value) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(step) = value["step_index"].as_u64() else { continue };
        let user = match value["type"].as_str() {
            Some("USER_INPUT") => true,
            Some("PLANNER_RESPONSE") => false,
            _ => continue,
        };
        if !user && value["source"].as_str() == Some("MODEL") {
            let id = value["model"].as_str().and_then(conversation_model_id);
            if let Some(id) = id.filter(|_| transcript.model.as_ref().is_none_or(|old| step >= old.step)) {
                transcript.model = Some(ListModel { step, id: id.to_owned() });
            }
        }
        let Some(raw) = value["content"].as_str() else { continue };
        let text=if user{visible_prompt(raw)}else{raw.trim()};
        if !text.is_empty() {
            let text = if full_reply && !user { text.to_owned() } else { excerpt(text) };
            transcript.messages.push(Message { step, user, text });
        }
    }
    Ok(transcript)
}

fn recorded_model(db: &Connection) -> Result<Option<String>> {
    let mut query = db.prepare("SELECT CASE WHEN length(data) <= 65536 THEN data END
        FROM gen_metadata ORDER BY idx DESC LIMIT 24")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let Some(data) = row.get::<_, Option<Vec<u8>>>(0)? else { continue };
        // Generation metadata contains a model descriptor and its canonical ID.
        let model = super::proto_bytes(&data, 1)
            .and_then(|model| super::proto_bytes(model, 19))
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(conversation_model_id);
        if let Some(model) = model { return Ok(Some(model.to_owned())); }
    }
    Ok(None)
}

fn indexed(db:&Connection,id:&str, full_reply: bool)->Result<Vec<Message>> {
    let mut stmt=db.prepare("SELECT CAST(user_step_byte_offsets AS BLOB),CAST(agent_step_byte_offsets AS BLOB),
        substr(CAST(user_body AS BLOB),1,131072),substr(CAST(agent_body AS BLOB),1,?2)
        FROM conversations_fts WHERE conversation_id=?1 AND CAST(chunk_index AS INTEGER)>=0
        ORDER BY CAST(chunk_index AS INTEGER) DESC LIMIT 8")?;
    let limit = if full_reply { 4 * 1024 * 1024 } else { 131072 };
    let mut chunks=stmt.query(rusqlite::params![id, limit])?;
    let mut results=Vec::new();
    while let Some(row)=chunks.next()? {
        for (user,ofs,body) in [(true,0,2),(false,1,3)] {
            let offsets = row.get::<_, Option<Vec<u8>>>(ofs)?.unwrap_or_default();
            let body = row.get::<_, Option<Vec<u8>>>(body)?.unwrap_or_default();
            if let Some(message) = latest_in_chunk(&offsets, &body, user, full_reply) {
                results.push(message);
            }
        }
    }
    Ok(results)
}

fn latest_in_chunk(offsets: &[u8], body: &[u8], user: bool, full_reply: bool) -> Option<Message> {
    let positions: Vec<(u64, usize)> = serde_json::from_slice(offsets).ok()?;
    positions.iter().enumerate().rev().filter_map(|(index, &(step, start))| {
        let end = positions.get(index + 1).map_or(body.len(), |pair| pair.1).min(body.len());
        let raw = String::from_utf8_lossy(body.get(start..end)?);
        let text = if user { visible_prompt(&raw) } else { raw.trim() };
        (!text.is_empty()).then_some((step, raw))
    }).max_by_key(|(step, _)| *step).map(|(step, raw)| Message {
        step,
        user,
        text: if full_reply && !user { raw.trim().to_owned() }
            else { excerpt(if user { visible_prompt(&raw) } else { raw.trim() }) },
    })
}

fn transcript_path(root: &Path, id: &str) -> PathBuf {
    root.join("brain").join(id).join(".system_generated/logs/transcript.jsonl")
}

#[derive(PartialEq, Eq)]
struct ListPrompt {
    step: u64,
    text: String,
}

impl From<Message> for ListPrompt {
    fn from(message: Message) -> Self {
        Self { step: message.step, text: crate::replies::prompt_excerpt(&message.text) }
    }
}

#[derive(Default)]
pub(super) struct ListPrompts {
    indexed: HashMap<String, ListPrompt>,
    transcripts: HashMap<String, TranscriptPrompt>,
    recorded_models: HashMap<String, RecordedModel>,
}

struct TranscriptPrompt {
    stamp: (u64, Option<SystemTime>),
    prompt: Option<ListPrompt>,
    model: Option<ListModel>,
}

fn file_stamp(path: &Path) -> std::io::Result<(u64, Option<SystemTime>)> {
    let m = path.metadata()?;
    Ok((m.len(), m.modified().ok()))
}

struct RecordedModel {
    stamp: [(u64, Option<SystemTime>); 2],
    model: Option<String>,
}

impl ListPrompts {
    pub(super) fn refresh_index(&mut self, db: &Connection, ids: &[&str]) -> Result<bool> {
        // The FTS conversation ID is unindexed. Rank candidates once, and
        // only fetch bounded bodies from recent chunks that contain prompts.
        let mut stmt = db.prepare(
            "WITH candidates AS (
                SELECT rowid, conversation_id, row_number() OVER (
                    PARTITION BY conversation_id ORDER BY CAST(chunk_index AS INTEGER) DESC, rowid DESC
                ) AS rank
                FROM conversations_fts WHERE CAST(chunk_index AS INTEGER)>=0
                    AND length(user_step_byte_offsets)>2
                    AND conversation_id IN (SELECT value FROM json_each(?1))
            )
            SELECT c.conversation_id, substr(CAST(f.user_step_byte_offsets AS BLOB),1,65536),
                substr(CAST(f.user_body AS BLOB),1,131072)
            FROM candidates AS c JOIN conversations_fts AS f ON f.rowid=c.rowid
            WHERE c.rank<=8 ORDER BY c.conversation_id, c.rank DESC",
        )?;
        let mut rows = stmt.query([serde_json::to_string(ids)?])?;
        let mut indexed = HashMap::<String, ListPrompt>::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let offsets: Vec<u8> = row.get(1)?;
            let Some(body): Option<Vec<u8>> = row.get(2)? else { continue };
            if let Some(message) = latest_in_chunk(&offsets, &body, true, false) {
                if indexed.get(&id).is_none_or(|previous| message.step >= previous.step) {
                    indexed.insert(id, message.into());
                }
            }
        }
        let changed = indexed != self.indexed;
        self.indexed = indexed;
        Ok(changed)
    }

    pub(super) fn refresh_transcripts(&mut self, root: &Path, ids: &[&str], force: bool) -> bool {
        let mut changed = false;
        let active: std::collections::HashSet<_> = ids.iter().copied().collect();
        self.transcripts.retain(|id, _| active.contains(id.as_str()));
        for &id in ids {
            let path = transcript_path(root, id);
            let stamp = match file_stamp(&path) {
                Ok(stamp) => stamp,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    changed |= self.transcripts.remove(id)
                        .is_some_and(|old| old.prompt.is_some() || old.model.is_some());
                    continue;
                }
                Err(_) => continue,
            };
            let old = self.transcripts.get_mut(id);
            if !force && old.as_ref().is_some_and(|old| old.stamp == stamp) {
                continue;
            }
            let Ok(transcript) = transcript(&path, false) else { continue };
            let prompt = transcript.messages.into_iter().filter(|message| message.user)
                .max_by_key(|message| message.step).map(ListPrompt::from);
            let model = transcript.model;
            // The bounded tail can move past an earlier user message while
            // the reply grows. Keep that message until a later one is seen.
            if let Some(old) = old {
                if stamp.0 < old.stamp.0
                    || old.prompt.as_ref().is_none_or(|old| prompt.as_ref().is_some_and(|new| new.step >= old.step))
                {
                    changed |= old.prompt != prompt;
                    old.prompt = prompt;
                }
                if stamp.0 < old.stamp.0
                    || old.model.as_ref().is_none_or(|old| model.as_ref().is_some_and(|new| new.step >= old.step))
                {
                    changed |= old.model.as_ref().map(|model| &model.id) != model.as_ref().map(|model| &model.id);
                    old.model = model;
                }
                old.stamp = stamp;
            } else {
                changed |= prompt.is_some() || model.is_some();
                self.transcripts.insert(id.to_owned(), TranscriptPrompt { stamp, prompt, model });
            }
        }
        changed
    }

    pub(super) fn refresh_recorded_models(&mut self, root: &Path, ids: &[&str], force: bool) -> bool {
        let pending: std::collections::HashSet<_> = ids.iter().copied()
            .filter(|id| self.transcripts.get(*id).is_none_or(|entry| entry.model.is_none()))
            .collect();
        self.recorded_models.retain(|id, _| pending.contains(id.as_str()));
        let mut changed = false;
        for id in pending {
            let path = root.join("conversations").join(format!("{id}.db"));
            let Ok(db) = file_stamp(&path) else {
                changed |= self.recorded_models.remove(id).is_some_and(|old| old.model.is_some());
                continue;
            };
            let stamp = [db, file_stamp(&path.with_extension("db-wal")).unwrap_or_default()];
            let old = self.recorded_models.get(id);
            if !force && old.is_some_and(|old| old.stamp == stamp) { continue; }
            let Ok(model) = super::open_index(&path).and_then(|db| recorded_model(&db)) else { continue; };
            changed |= old.and_then(|old| old.model.as_ref()) != model.as_ref();
            self.recorded_models.insert(id.to_owned(), RecordedModel { stamp, model });
        }
        changed
    }

    pub(super) fn model(&self, id: &str) -> Option<&str> {
        self.transcripts.get(id).and_then(|entry| entry.model.as_ref()).map(|model| model.id.as_str())
            .or_else(|| self.recorded_models.get(id)?.model.as_deref())
    }

    pub(super) fn get(&self, id: &str) -> Option<&str> {
        let indexed = self.indexed.get(id);
        self.transcripts.get(id).and_then(|entry| entry.prompt.as_ref())
            .filter(|disk| indexed.is_none_or(|indexed| disk.step >= indexed.step))
            .or(indexed).map(|prompt| prompt.text.as_str())
    }
}

pub fn read(id:&str)->Result<(String,Preview)> {
    read_exchange(id, false)
}

pub(crate) fn read_full_reply(id: &str) -> Result<(String, Preview)> {
    read_exchange(id, true)
}

fn read_exchange(id:&str, full_reply: bool)->Result<(String,Preview)> {
    anyhow::ensure!(super::valid_id(id),"Invalid Antigravity conversation ID");
    let index=super::database_path().ok_or_else(||anyhow::anyhow!("Antigravity storage unavailable"))?;
    let root=index.parent().ok_or_else(||anyhow::anyhow!("Antigravity storage unavailable"))?;
    let path=transcript_path(root,id);
    let disk=transcript(&path, full_reply).map(|transcript| transcript.messages);
    let search=super::open_index(&index).and_then(|db|indexed(&db,id, full_reply));
    let mut messages=match (search,disk) {
        (Ok(mut indexed),Ok(transcript))=>{indexed.extend(transcript);indexed},
        (Ok(messages),Err(_))|(Err(_),Ok(messages))=>messages,
        (Err(error),Err(_))=>return Err(error),
    };
    Ok(latest(&mut messages))
}

fn latest(messages:&mut [Message])->(String,Preview) {
    messages.sort_by_key(|m|m.step);
    let prompt=messages.iter().rfind(|m|m.user);
    let reply=messages.iter().rfind(|m|!m.user);
    let display=match reply {
        Some(reply) if prompt.is_some_and(|prompt|reply.step<=prompt.step)=>Preview::Previous(reply.text.clone()),
        Some(reply)=>Preview::Text(reply.text.clone()),
        None=>Preview::Empty,
    };
    (prompt.map(|m|m.text.clone()).unwrap_or_default(),display)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_model_ignores_worker_models_and_oversized_records() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)")?;
        for (step, model) in [(1, "gemini-4-neon"), (2, "gemini-flash-worker-agy")] {
            let mut data = vec![0x0a, (3 + model.len()) as u8, 0x9a, 0x01, model.len() as u8];
            data.extend_from_slice(model.as_bytes());
            db.execute("INSERT INTO gen_metadata VALUES (?1,?2)", rusqlite::params![step, data])?;
        }
        db.execute("INSERT INTO gen_metadata VALUES (3,zeroblob(65537))", [])?;
        assert_eq!(recorded_model(&db)?.as_deref(), Some("gemini-4-neon"));
        Ok(())
    }
    #[test]
    fn classifies_the_reply_before_or_after_the_latest_prompt() {
        let mut messages=vec![Message{step:9,user:true,text:"latest prompt".into()},Message{step:8,user:false,text:"earlier".into()}];
        assert_eq!(latest(&mut messages),("latest prompt".into(),Preview::Previous("earlier".into())));
        messages.push(Message{step:10,user:false,text:"current".into()});
        assert_eq!(latest(&mut messages),("latest prompt".into(),Preview::Text("current".into())));
    }

    #[test]
    fn preview_only_unwraps_the_antigravity_input_envelope() {
        let request="请保留 <node> 和换行。\n<node>内容</node>";
        let wrapped=format!("<USER_REQUEST>\r\n{request}\r\n</USER_REQUEST>\r\n<ADDITIONAL_METADATA>\nemail, cwd\n</ADDITIONAL_METADATA>");
        assert_eq!(visible_prompt(&wrapped),request);
        assert_eq!(visible_prompt(request),request);
        assert_eq!(visible_prompt("<USER_REQUEST>请检查\n</USER_REQUEST>\n<ADDITIONAL_META…"),"请检查");
        assert_eq!(visible_prompt("<USER_REQUEST>请检查"),"请检查");
        assert_eq!(visible_prompt("请解释 `<USER_REQUEST>` 标签"),"请解释 `<USER_REQUEST>` 标签");
    }

    #[test]
    #[ignore = "Reads a selected local Antigravity conversation without printing its content"]
    fn live_preview_smoke() {
        let id=std::env::var("SESSION_BAR_AG_PREVIEW_ID").unwrap();
        let (prompt,reply)=read(&id).unwrap();
        assert!(!prompt.trim().is_empty());
        assert!(!prompt.contains("<USER_REQUEST>") && !prompt.contains("<ADDITIONAL_METADATA>"));
        assert!(matches!(reply,Preview::Text(text)|Preview::Previous(text) if !text.trim().is_empty()));
    }
}
