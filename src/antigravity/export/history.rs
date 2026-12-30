//! Export uses the active trajectory, never the bounded hover/search preview.
use super::{Media, Message};
use crate::antigravity::{
    content::visible_prompt, open_index, proto_bytes, proto_fields, proto_number,
};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Local};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

type History = BTreeMap<u64, Message>;
fn time(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}
fn timestamp(metadata: &[u8]) -> Option<i64> {
    let mut t = proto_bytes(metadata, 1)?;
    (proto_number(&mut t)? == 8).then(|| proto_number(&mut t).map(|v| v as i64))?
}
fn text(data: &[u8], field: u64) -> Result<&str> {
    Ok(std::str::from_utf8(
        proto_bytes(data, field).unwrap_or_default(),
    )?)
}

fn prompt(payload: &[u8]) -> Result<String> {
    let body = text(payload, 2)?;
    if !body.is_empty() {
        return Ok(visible_prompt(body).to_owned());
    }
    // Migrated chats store the input as ordered text parts interspersed
    // with context references. Field 2 inside a part is not user text.
    let mut combined = String::new();
    for part in proto_fields(payload, 3) {
        combined.push_str(text(part, 1)?);
    }
    Ok(visible_prompt(&combined).to_owned())
}

// Step types 14/15 are user input and planner response. Only the display
// fields are eligible. Reasoning, tool arguments and injected context stay out.
fn trajectory(path: &Path, media: &mut Media) -> Result<History> {
    let db = open_index(path)?;
    let mut query = db.prepare(
        "SELECT idx,step_type,step_payload FROM steps WHERE step_type IN(14,15) ORDER BY idx",
    )?;
    let mut rows = query.query([])?;
    let mut result = History::new();
    while let Some(row) = rows.next()? {
        let step: u64 = row.get(0)?;
        let user = row.get::<_, i64>(1)? == 14;
        let data = row.get_ref(2)?.as_blob()?;
        let payload = proto_bytes(data, if user { 19 } else { 20 })
            .context("Unsupported Antigravity step")?;
        let body = if user {
            prompt(payload)?
        } else {
            let body = text(payload, 1)?;
            (if body.is_empty() {
                text(payload, 8)?
            } else {
                body
            })
            .trim()
            .to_owned()
        };
        let mut message = Message {
            user,
            body,
            time: proto_bytes(data, 5)
                .and_then(timestamp)
                .map(time)
                .unwrap_or_default(),
            ..Message::default()
        };
        if user {
            for item in proto_fields(payload, 9) {
                let mime = text(item, 1)?;
                if !mime.starts_with("image/") {
                    continue;
                }
                // Embedded copies can be lower resolution than the uploaded original.
                let image = media
                    .local(text(item, 5)?)
                    .or_else(|| proto_bytes(item, 6).and_then(|bytes| media.add(bytes)));
                message.images.push(media.markup(image, "Image"));
            }
        }
        if !message.body.is_empty() || !message.images.is_empty() {
            result.insert(step, message);
        }
    }
    Ok(result)
}

fn indexed(path: &Path, id: &str) -> Result<History> {
    let db = open_index(path)?;
    let mut q=db.prepare("SELECT CAST(user_step_byte_offsets AS BLOB),CAST(agent_step_byte_offsets AS BLOB),
        CAST(user_body AS BLOB),CAST(agent_body AS BLOB) FROM conversations_fts
        WHERE conversation_id=?1 AND CAST(chunk_index AS INTEGER)>=0 ORDER BY CAST(chunk_index AS INTEGER)")?;
    let mut rows = q.query([id])?;
    let mut messages = History::new();
    while let Some(row) = rows.next()? {
        for column in 0..2 {
            let offsets = row.get_ref(column)?.as_blob_or_null()?.unwrap_or_default();
            let data = row
                .get_ref(column + 2)?
                .as_blob_or_null()?
                .unwrap_or_default();
            if data.is_empty() {
                continue;
            }
            let positions: Vec<(u64, usize)> = serde_json::from_slice(offsets)?;
            ensure!(!positions.is_empty(), "Missing Antigravity message offsets");
            for (i, &(step, start)) in positions.iter().enumerate() {
                let end = positions.get(i + 1).map_or(data.len(), |p| p.1);
                let raw =
                    std::str::from_utf8(data.get(start..end).context("Invalid message offsets")?)?;
                let user = column == 0;
                let body = if user {
                    visible_prompt(raw)
                } else {
                    raw.trim()
                };
                if !body.is_empty() {
                    messages.insert(
                        step,
                        Message {
                            user,
                            body: body.to_owned(),
                            ..Message::default()
                        },
                    );
                }
            }
        }
    }
    Ok(messages)
}

#[derive(Deserialize)]
struct Line {
    step_index: u64,
    r#type: String,
    content: Option<String>,
    model: Option<String>,
    created_at: Option<String>,
}
fn supplement(path: &Path, messages: &mut History, authoritative: bool) -> Result<()> {
    let file = File::open(path)?;
    let mut line = Vec::new();
    let mut reader = BufReader::new(file);
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let Ok(row) = serde_json::from_slice::<Line>(&line) else {
            continue;
        };
        let user = match row.r#type.as_str() {
            "USER_INPUT" => true,
            "PLANNER_RESPONSE" => false,
            _ => continue,
        };
        let raw = row.content.as_deref().unwrap_or_default();
        let body = if user {
            visible_prompt(raw)
        } else {
            raw.trim()
        };
        if body.is_empty() {
            continue;
        }
        // Logs can contain old branches with re-used indices. Never resurrect
        // deleted turns or attach another branch's model to the current answer.
        if authoritative && !messages.contains_key(&row.step_index) {
            continue;
        }
        let msg = messages.entry(row.step_index).or_insert_with(|| Message {
            user,
            body: body.to_owned(),
            ..Message::default()
        });
        if msg.user != user || msg.body != body {
            continue;
        }
        if msg.time.is_empty() {
            msg.time = row
                .created_at
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|d| time(d.timestamp()))
                .unwrap_or_default();
        }
        if !user {
            msg.model = row.model.unwrap_or_default();
        }
    }
    Ok(())
}
pub(super) fn load(root: &Path, id: &str, media: &mut Media) -> Result<(History, bool)> {
    let path = root.join("conversations").join(format!("{id}.db"));
    let transcript = media.brain.join(".system_generated/logs/transcript.jsonl");
    let current = path.is_file();
    let mut history = if current {
        trajectory(&path, media)?
    } else {
        indexed(&root.join("conversation_summaries.db"), id)?
    };
    if transcript.is_file() {
        supplement(&transcript, &mut history, current)?;
    }
    ensure!(
        !history.is_empty(),
        "No readable messages / 无可导出的会话内容"
    );
    Ok((history, !current))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrated_input_preserves_all_text_parts_only() {
        let parts = b"\x1a\x04\x0a\x02hi\x1a\x04\x12\x02xx\x1a\x03\x0a\x01!";
        assert_eq!(prompt(parts).unwrap(), "hi!");
        let mut newer = b"\x12\x02ok".to_vec();
        newer.extend_from_slice(parts);
        assert_eq!(prompt(&newer).unwrap(), "ok");
    }
}
