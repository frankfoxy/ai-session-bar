//! Reveal an indexed Codex match through the desktop's own transcript controls.
//! No keyboard shortcuts, pointer events, clipboard writes or composer access.
use crate::{body, data::Store, host, Paths};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{BSTR, VARIANT},
    Win32::{
        Foundation::*,
        System::Com::*,
        UI::{Accessibility::*, WindowsAndMessaging::GetForegroundWindow},
    },
};

#[derive(Clone, Debug)]
pub struct Target {
    rowid: i64,
    needle: String,
    excerpt: String,
}

impl Target {
    pub fn new(preview: &body::Preview, query: &str) -> Option<Self> {
        // A multi-word search can span messages. The preview belongs to the
        // first term and may have matched the original Chinese via pinyin.
        let term = query.split_whitespace().next()?;
        let (a, b) = body::preview_ranges(&preview.text, term, false)
            .into_iter()
            .next()?;
        let needle = preview.text.get(a..b)?.to_owned();
        if needle.is_empty() || needle.chars().any(char::is_control) {
            return None;
        }
        Some(Self {
            rowid: preview.rowid,
            needle,
            excerpt: preview.text.trim_matches('…').to_owned(),
        })
    }

    fn position(&self, paths: &Paths, id: &str) -> Result<Option<usize>> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let index = Connection::open_with_flags(paths.runtime.join("body-search.sqlite"), flags)?;
        let history =
            Connection::open_with_flags(paths.home.join("thread_history_1.sqlite"), flags)?;
        self.position_in(&index, &history, id)
    }

    fn position_in(
        &self,
        index: &Connection,
        history: &Connection,
        id: &str,
    ) -> Result<Option<usize>> {
        // Check the chat and snippet as well as the FTS row ID. The index may
        // have been rebuilt between painting the preview and handling a click.
        let record = index
            .query_row(
                "SELECT m.original,h.item FROM messages m JOIN history_items h ON h.chat=m.chat
             AND m.rowid BETWEEN h.first_row AND h.last_row WHERE m.rowid=? AND m.chat=?",
                params![self.rowid, id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((text, item)) = record else {
            return Ok(None);
        };
        if !text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains(&self.excerpt)
        {
            return Ok(None);
        }
        // The rail is numbered from the oldest *loaded* prompt. Count from
        // the end, so loading more older messages cannot shift the target.
        // For an answer, start at its preceding user prompt.
        let after = history
            .query_row(
                "SELECT (SELECT COUNT(*) FROM thread_items u WHERE u.thread_id=i.thread_id
                AND u.item_type='userMessage' AND u.rollout_ordinal>i.rollout_ordinal)
             FROM thread_items i WHERE i.thread_id=? AND i.item_id=?
                AND i.item_type IN ('userMessage','agentMessage')",
                params![id, item],
                |r| r.get::<_, usize>(0),
            )
            .optional()?;
        Ok(after)
    }
}

unsafe fn controls(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    kinds: &[UIA_CONTROLTYPE_ID],
) -> Result<Vec<(String, IUIAutomationElement)>> {
    let mut condition =
        ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kinds[0].0))?;
    for kind in &kinds[1..] {
        let other =
            ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kind.0))?;
        condition = ui.CreateOrCondition(&condition, &other)?;
    }
    let cache = ui.CreateCacheRequest()?;
    cache.AddProperty(UIA_NamePropertyId)?;
    cache.AddProperty(UIA_ClassNamePropertyId)?;
    let items = root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache)?;
    Ok((0..items.Length()?.min(6000))
        .filter_map(|i| {
            let element = items.GetElement(i).ok()?;
            Some((element.CachedName().ok()?.to_string(), element))
        })
        .collect())
}

unsafe fn transcript(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
) -> Result<Option<IUIAutomationElement>> {
    let scroll =
        ui.CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true))?;
    let items = doc.FindAll(TreeScope_Descendants, &scroll)?;
    for i in 0..items.Length()?.min(256) {
        let element = items.GetElement(i)?;
        if element.CurrentClassName().is_ok_and(|name| {
            name.to_string()
                .split_whitespace()
                .any(|s| s == "thread-scroll-container")
        }) {
            return Ok(Some(element));
        }
    }
    Ok(None)
}

unsafe fn rail(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
) -> Result<Vec<IUIAutomationElement>> {
    let mut buttons = Vec::new();
    for (name, element) in controls(ui, doc, &[UIA_ButtonControlTypeId])? {
        if !name.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let class = element.CachedClassName()?.to_string();
        // Constrain invocation to the message rail, never a link or button
        // embedded in message content. The surrounding class is locale-neutral.
        if !class.split_whitespace().any(|s| s == "h-2.5") {
            continue;
        }
        let walker = ui.RawViewWalker()?;
        let mut parent = walker.GetParentElement(&element)?;
        // Longer threads wrap all or part of the rail in a scrolling group.
        if !parent
            .CurrentClassName()?
            .to_string()
            .contains("peer-active/transcript")
        {
            parent = walker.GetParentElement(&parent)?;
        }
        if !parent
            .CurrentClassName()?
            .to_string()
            .contains("peer-active/transcript")
        {
            continue;
        }
        let prefix = name.trim_end_matches(|c: char| c.is_ascii_digit());
        for (label, button) in controls(ui, &parent, &[UIA_ButtonControlTypeId])? {
            let index = label
                .strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok());
            if index == Some(buttons.len() + 1) {
                buttons.push(button);
            }
        }
        break;
    }
    Ok(buttons)
}

unsafe fn highlight(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
    transcript: &IUIAutomationElement,
    target: &Target,
    hwnd: HWND,
    title: &str,
) -> Result<bool> {
    highlight_text(
        ui,
        doc,
        transcript,
        &target.needle,
        &target.excerpt,
        hwnd,
        &[UIA_TextControlTypeId, UIA_HyperlinkControlTypeId],
        || {
            doc.CurrentName()
                .is_ok_and(|name| name.to_string() == title)
        },
    )
}

pub(crate) unsafe fn highlight_text(
    ui: &IUIAutomation,
    doc: &IUIAutomationElement,
    transcript: &IUIAutomationElement,
    query: &str,
    excerpt: &str,
    hwnd: HWND,
    kinds: &[UIA_CONTROLTYPE_ID],
    current: impl Fn() -> bool,
) -> Result<bool> {
    let frame = transcript.CurrentBoundingRectangle()?;
    let mut matches = Vec::new();
    let needle = query.to_lowercase();
    for (name, element) in controls(ui, transcript, kinds)? {
        if !name.to_lowercase().contains(&needle) {
            continue;
        }
        let bounds = element.CurrentBoundingRectangle()?;
        if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
            continue;
        }
        let context = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let exact = excerpt.contains(&context) || context.contains(excerpt);
        matches.push((!exact, (bounds.top - frame.top).abs(), element, bounds));
    }
    let Some((_, _, element, bounds)) = matches.into_iter().min_by_key(|m| (m.0, m.1)) else {
        return Ok(false);
    };
    ensure!(current(), "Conversation changed");
    if let Ok(text) = doc.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
        if let Ok(hit) = text
            .RangeFromChild(&element)
            .and_then(|r| r.FindText(&BSTR::from(query), false, true))
        {
            // Chromium sometimes returns an offset into an adjacent node.
            if hit.GetText(1024)?.to_string().to_lowercase() == needle {
                if bounds.top < frame.top + 8 || bounds.bottom > frame.bottom - 60 {
                    hit.ScrollIntoView(true)?;
                }
                if GetForegroundWindow() == hwnd {
                    let _ = hit.Select();
                }
                return Ok(true);
            }
        }
    }
    if bounds.top < frame.top || bounds.bottom > frame.bottom - 60 {
        element
            .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)?
            .ScrollIntoView()?;
    }
    Ok(true)
}

pub fn show(
    paths: &Paths,
    host: isize,
    id: &str,
    target: &Target,
    cancelled: impl Fn() -> bool,
) -> bool {
    let store = Store::new(paths);
    let Ok(title) = store.label(id) else {
        return false;
    };
    if store.resolve(&title).ok().flatten().as_deref() != Some(id) {
        return false;
    }
    let after = target.position(paths, id).ok().flatten();
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return false;
        }
        let result = (|| -> Result<bool> {
            let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let hwnd = HWND(host as *mut _);
            let root = ui.ElementFromHandle(hwnd)?;
            let doc_type = ui.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_DocumentControlTypeId.0),
            )?;
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = false;
            let mut jumped = None;
            while Instant::now() < deadline && !cancelled() && host::shown(host) {
                thread::sleep(Duration::from_millis(110));
                let Ok(doc) = root.FindFirst(TreeScope_Descendants, &doc_type) else {
                    continue;
                };
                if doc.CurrentName()?.to_string() != title {
                    if seen {
                        return Ok(false);
                    }
                    continue;
                }
                seen = true;
                let Some(trans) = transcript(&ui, &doc)? else {
                    continue;
                };
                if let Some(after) = after {
                    if jumped.is_none() {
                        let buttons = rail(&ui, &doc)?;
                        if buttons.is_empty() {
                            if highlight(&ui, &doc, &trans, target, hwnd, &title).unwrap_or(false) {
                                return Ok(true);
                            }
                            continue;
                        }
                        let index = buttons.len().saturating_sub(after + 1);
                        #[cfg(test)]
                        eprintln!("Jumping to prompt {} of {}", index + 1, buttons.len());
                        ensure!(
                            doc.CurrentName()?.to_string() == title && !cancelled(),
                            "Conversation changed"
                        );
                        let invoke = buttons[index]
                            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(
                                UIA_InvokePatternId,
                            )?;
                        invoke.Invoke()?;
                        jumped = Some((buttons.len(), Instant::now()));
                        continue;
                    }
                    if jumped.is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(230)) {
                        continue;
                    }
                }
                if highlight(&ui, &doc, &trans, target, hwnd, &title).unwrap_or(false) {
                    return Ok(true);
                }
                if let Some((count, at)) = jumped {
                    if at.elapsed() >= Duration::from_millis(550) && rail(&ui, &doc)?.len() > count
                    {
                        jumped = None;
                    }
                }
            }
            Ok(false)
        })();
        CoUninitialize();
        result.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uses_first_preview_term_and_keeps_original_chinese() {
        let p = body::Preview {
            text: "…视觉差异明显。".into(),
            rowid: 42,
        };
        assert_eq!(Target::new(&p, "chayi usb").unwrap().needle, "差异");
        assert!(Target::new(&p, "").is_none());
    }
    #[test]
    fn position_tracks_the_indexed_occurrence_and_its_parent_prompt() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE messages(chat,original);
          CREATE TABLE history_items(chat,item,first_row,last_row);
          CREATE TABLE thread_items(thread_id,item_id,item_type,rollout_ordinal);
          INSERT INTO messages VALUES('a','old same'),('a','new same'),('a','answer here');
          INSERT INTO history_items VALUES('a','first',1,1),('a','second',2,2),('a','reply',3,3);
          INSERT INTO thread_items VALUES('a','first','userMessage',1),('a','second','userMessage',3),
           ('a','reply','agentMessage',4),('b','other','userMessage',5),('a','last','userMessage',6);")?;
        let target = |id, text: &str| {
            Target::new(
                &body::Preview {
                    text: text.into(),
                    rowid: id,
                },
                text,
            )
            .unwrap()
        };
        assert_eq!(target(1, "old same").position_in(&db, &db, "a")?, Some(2));
        assert_eq!(target(2, "new same").position_in(&db, &db, "a")?, Some(1));
        assert_eq!(
            target(3, "answer here").position_in(&db, &db, "a")?,
            Some(1)
        );
        assert_eq!(target(1, "new same").position_in(&db, &db, "a")?, None);
        assert_eq!(target(1, "old same").position_in(&db, &db, "b")?, None);
        Ok(())
    }
    #[test]
    #[ignore = "Reveals a chosen indexed result in an already open Codex thread"]
    fn live_search_jump() -> Result<()> {
        let paths = Paths::discover()?;
        let id = std::env::var("BAR_TEST_THREAD")?;
        let query = std::env::var("BAR_TEST_QUERY")?;
        let host = std::env::var("BAR_TEST_HOST")?.parse()?;
        let index = Connection::open_with_flags(
            paths.runtime.join("body-search.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let preview=index.query_row("SELECT original,rowid FROM messages WHERE chat=? AND instr(body,?)>0 ORDER BY rowid DESC LIMIT 1",
            params![id,query.to_lowercase()],|r|Ok(body::Preview{text:body::preview(&r.get::<_,String>(0)?,&query),rowid:r.get(1)?}))?;
        let target = Target::new(&preview, &query).unwrap();
        let later = target.position(&paths, &id)?.expect("Missing indexed item");
        println!("Later prompts: {later}");
        assert!(show(&paths, host, &id, &target, || false));
        Ok(())
    }
}
