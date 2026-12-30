//! Locate the indexed message using Antigravity's own chapter and turn rail.
use super::{navigation, SearchHit};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::VARIANT,
    Win32::{Foundation::HWND, UI::Accessibility::*},
};

#[derive(Debug, PartialEq)]
struct Turn {
    index: usize,
    step: u64,
}

// Keep offset decoding off the search path. The FTS index uses UTF-8 byte
// offsets, while SQLite substr() on TEXT counts characters.
fn locate(db: &Connection, id: &str, query: &str, hit: &SearchHit) -> Result<Turn> {
    ensure!(!query.is_empty() && hit.chunk >= 0, "Missing match");
    let mut stmt = db.prepare(
        "SELECT CAST(user_step_byte_offsets AS BLOB),
         CASE WHEN CAST(chunk_index AS INTEGER)=?2 THEN
            CAST(CASE WHEN ?3 THEN user_body ELSE agent_body END AS BLOB) END,
         CASE WHEN CAST(chunk_index AS INTEGER)=?2 AND NOT ?3 THEN CAST(agent_step_byte_offsets AS BLOB) END
         FROM conversations_fts WHERE conversation_id=?1 AND CAST(chunk_index AS INTEGER) BETWEEN 0 AND ?2"
    )?;
    let mut rows = stmt.query(params![id, hit.chunk, hit.user])?;
    let mut steps = Vec::new();
    let mut matched = None;
    while let Some(row) = rows.next()? {
        let users = row.get_ref(0)?.as_blob_or_null()?.unwrap_or_default();
        let prompts: Vec<(u64, usize)> = if users.is_empty() {
            vec![]
        } else {
            serde_json::from_slice(users)?
        };
        steps.extend(prompts.iter().map(|p| p.0));
        let Some(body) = row.get_ref(1)?.as_blob_or_null()? else {
            continue;
        };
        let text = std::str::from_utf8(body)?;
        let byte = text
            .to_ascii_lowercase()
            .find(&query.to_ascii_lowercase())
            .context("Stale match")?;
        let start = text[..byte]
            .char_indices()
            .rev()
            .nth(47)
            .map_or(0, |(i, _)| i);
        ensure!(
            text[start..].chars().take(240).eq(hit.text.chars()),
            "Preview changed"
        );
        let offsets: Vec<(u64, usize)> = if hit.user {
            prompts
        } else {
            serde_json::from_slice(row.get_ref(2)?.as_blob()?)?
        };
        let i = offsets
            .partition_point(|p| p.1 <= byte)
            .checked_sub(1)
            .context("Missing message")?;
        ensure!(
            offsets
                .get(i + 1)
                .is_none_or(|next| byte + query.len() <= next.1),
            "Match crosses messages"
        );
        matched = Some(offsets[i].0);
    }
    let step = matched.context("No indexed message")?;
    steps.sort_unstable();
    steps.dedup();
    let index = steps
        .partition_point(|s| *s <= step)
        .checked_sub(1)
        .context("Missing prompt")?;
    Ok(Turn {
        index,
        step: steps[index],
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Chapter(u64),
    Turn(usize),
}

fn button(id: &str) -> Option<Button> {
    if let Some((_, step)) = id.rsplit_once(":group-chapter:") {
        return Some(Button::Chapter(step.parse().ok()?));
    }
    Some(Button::Turn(id.rsplit_once(":turn-")?.1.parse().ok()?))
}

unsafe fn rail(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
    turn: &Turn,
) -> Result<Option<(Button, IUIAutomationElement)>> {
    let condition = ui.CreatePropertyCondition(
        UIA_ControlTypePropertyId,
        &VARIANT::from(UIA_ButtonControlTypeId.0),
    )?;
    let cache = ui.CreateCacheRequest()?;
    cache.AddProperty(UIA_AutomationIdPropertyId)?;
    let items = doc.FindAllBuildCache(TreeScope_Descendants, &condition, &cache)?;
    let mut chapter = None;
    for i in 0..items.Length()?.min(4096) {
        let el = items.GetElement(i)?;
        let Some(key) = button(&el.CachedAutomationId()?.to_string()) else {
            continue;
        };
        match key {
            Button::Turn(n) if n == turn.index => return Ok(Some((key, el))),
            // Chapters are ordered by their first step. The expanded chapter
            // disappears from the list and exposes individual turn buttons.
            Button::Chapter(step) if step <= turn.step => chapter = Some((key, el)),
            _ => {}
        }
    }
    Ok(chapter)
}

unsafe fn transcript(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
) -> Result<Option<IUIAutomationElement>> {
    let scroll =
        ui.CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true))?;
    let groups = ui.CreatePropertyCondition(
        UIA_ControlTypePropertyId,
        &VARIANT::from(UIA_GroupControlTypeId.0),
    )?;
    let cache = ui.CreateCacheRequest()?;
    cache.AddProperty(UIA_ClassNamePropertyId)?;
    let items = doc.FindAllBuildCache(
        TreeScope_Descendants,
        &ui.CreateAndCondition(&groups, &scroll)?,
        &cache,
    )?;
    for i in 0..items.Length()?.min(256) {
        let el = items.GetElement(i)?;
        let class = el.CachedClassName()?.to_string();
        if class.contains("overflow-y-auto")
            && (class.contains("md-table-bleed") || class.contains("w-full isolate outline-none"))
        {
            return Ok(Some(el));
        }
    }
    Ok(None)
}

pub(super) unsafe fn show(
    ui: &IUIAutomation,
    hwnd: HWND,
    id: &str,
    query: &str,
    hit: &SearchHit,
    active: impl Fn() -> bool,
) -> Result<bool> {
    let path = super::database_path().context("Missing index")?;
    let turn = locate(&super::open_index(&path)?, id, query, hit)?;
    let root = ui.ElementFromHandle(hwnd)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut expanded = false;
    let mut jumped = false;
    let mut seen = false;
    while Instant::now() < deadline && active() {
        thread::sleep(Duration::from_millis(if jumped { 250 } else { 120 }));
        let Some(doc) = navigation::elements(ui, &root, UIA_DocumentControlTypeId)?.find(|el| {
            navigation::url_matches(el, id) && el.CurrentIsOffscreen().is_ok_and(|v| !v.as_bool())
        }) else {
            if seen {
                break;
            }
            continue;
        };
        seen = true;
        let current = || active() && navigation::url_matches(&doc, id);
        if !jumped {
            if let Some((key, el)) = rail(ui, &doc, &turn)? {
                if !expanded || matches!(key, Button::Turn(_)) {
                    ensure!(current(), "Conversation changed");
                    navigation::invoke(&el)?;
                    #[cfg(test)]
                    eprintln!("Invoked {key:?}");
                    match key {
                        Button::Chapter(_) => expanded = true,
                        Button::Turn(_) => jumped = true,
                    }
                    thread::sleep(Duration::from_millis(if expanded && !jumped {
                        450
                    } else {
                        220
                    }));
                }
                continue;
            }
        }
        if let Some(group) = transcript(ui, &doc)? {
            if crate::reveal::highlight_text(
                ui,
                &doc,
                &group,
                query,
                &hit.text,
                hwnd,
                &[
                    UIA_TextControlTypeId,
                    UIA_HyperlinkControlTypeId,
                    UIA_DataItemControlTypeId,
                    UIA_ButtonControlTypeId,
                ],
                current,
            )
            .unwrap_or(false)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_and_chapters_use_different_numbers() {
        assert_eq!(
            button(":r7vi:group-chapter:39308"),
            Some(Button::Chapter(39308))
        );
        assert_eq!(button(":r7vi:turn-283"), Some(Button::Turn(283)));
        assert_eq!(button("other:turn-3:edit"), None);
    }

    #[test]
    fn matches_are_message_specific_and_use_byte_offsets() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let id = "4bc72595-09df-402a-bf55-38b1bb7e1361";
        db.execute_batch("CREATE TABLE conversations_fts(conversation_id,chunk_index,user_body,agent_body,user_step_byte_offsets,agent_step_byte_offsets);")?;
        let insert = |chunk, u: &str, a: &str, uo: &str, ao: &str| {
            db.execute(
                "INSERT INTO conversations_fts VALUES (?,?,?,?,?,?)",
                params![id, chunk, u, a, uo, ao],
            )
        };
        insert(0i64, "earlier", "结果", "[[0,0]]", "[[2,0]]")?;
        insert(
            1,
            "你好\n测试Query",
            "开头\n结果",
            "[[10,0],[20,7]]",
            "[[11,0],[23,7]]",
        )?;
        insert(2, "", "第三段", "", "[[26,0]]")?;
        for (term, idx, step) in [
            ("query", 2, 20),
            ("你好", 1, 10),
            ("结果", 2, 20),
            ("第三段", 2, 20),
        ] {
            let mut hit = super::super::indexed_matches(&db, term)?
                .remove(&format!("antigravity:{id}"))
                .unwrap();
            assert_eq!(locate(&db, id, term, &hit)?, Turn { index: idx, step });
            hit.text.push('!');
            assert!(locate(&db, id, term, &hit).is_err());
        }
        Ok(())
    }

    #[test]
    fn preview_keeps_latest_chunk_and_utf8_context() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let id = "4bc72595-09df-402a-bf55-38b1bb7e1361";
        db.execute_batch("CREATE TABLE conversations_fts(conversation_id,chunk_index,user_body,agent_body,user_step_byte_offsets,agent_step_byte_offsets);")?;
        for (chunk, step) in [("9", 10), ("10", 30)] {
            db.execute(
                "INSERT INTO conversations_fts VALUES (?,?,?,?,?,?)",
                params![
                    id,
                    chunk,
                    format!("{}{}needle", "中文".repeat(35), step),
                    "",
                    format!("[[{step},0]]"),
                    ""
                ],
            )?;
        }
        let hit = super::super::indexed_matches(&db, "needle")?
            .remove(&format!("antigravity:{id}"))
            .unwrap();
        assert_eq!(hit.chunk, 10);
        assert_eq!(
            locate(&db, id, "needle", &hit)?,
            Turn { index: 1, step: 30 }
        );
        assert!(locate(&db, "other", "needle", &hit).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "Reveals a search hit in the already-open Antigravity chat"]
    fn live_reveal() -> Result<()> {
        use windows::Win32::System::Com::*;
        let id = std::env::var("BAR_TEST_THREAD")?;
        let query = std::env::var("BAR_TEST_QUERY")?;
        let hwnd = HWND(std::env::var("BAR_TEST_HOST")?.parse::<isize>()? as *mut _);
        let db = super::super::open_index(&super::super::database_path().unwrap())?;
        let hit = super::super::indexed_matches(&db, &query)?
            .remove(&format!("antigravity:{id}"))
            .context("No preview")?;
        eprintln!("Target {:?}", locate(&db, &id, &query, &hit)?);
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let ok = show(&ui, hwnd, &id, &query, &hit, || true);
            drop(ui);
            CoUninitialize();
            ensure!(ok?, "Text not confirmed");
        }
        Ok(())
    }
}
