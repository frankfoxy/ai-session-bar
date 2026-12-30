use crate::{data::Store, now, Paths, State, Stop};
use anyhow::{Context, Result};
use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{BSTR, PWSTR, VARIANT},
    Win32::{
        Foundation::*,
        System::{Com::*, Threading::*},
        UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
    },
};

// Read the properties of matching UI Automation elements in a single
// provider request instead of making a cross-process call for each property.
pub(crate) struct CachedElements {
    condition: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
}

impl CachedElements {
    pub(crate) unsafe fn new(
        ui: &IUIAutomation,
        kinds: &[UIA_CONTROLTYPE_ID],
        properties: &[UIA_PROPERTY_ID],
    ) -> Result<Self> {
        let mut conditions = kinds.iter().map(|kind| {
            ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kind.0))
        });
        let first = conditions.next().context("No UI Automation control type")??;
        let condition = conditions.try_fold(first, |combined, next| {
            ui.CreateOrCondition(&combined, &next?)
        }).context("Combine UI Automation control types")?;
        let cache = ui.CreateCacheRequest()?;
        cache.SetAutomationElementMode(AutomationElementMode_None)?;
        for &property in properties { cache.AddProperty(property)?; }
        Ok(Self { condition, cache })
    }

    pub(crate) unsafe fn find(
        &self, root: &IUIAutomationElement,
    ) -> Result<impl Iterator<Item = IUIAutomationElement>> {
        let matches = root.FindAllBuildCache(TreeScope_Descendants, &self.condition, &self.cache)?;
        Ok((0..matches.Length()?.min(2500)).filter_map(move |index| matches.GetElement(index).ok()))
    }
}

pub(crate) unsafe fn cached_document_route(element: &IUIAutomationElement) -> Option<String> {
    let value = element.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok()?;
    BSTR::try_from(&value).ok().map(|value| value.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DockedWindow {
    pub hwnd: isize,
    pub conversation: Option<String>,
    pub label: String,
    pub slot: Option<[i32; 4]>,
}

pub unsafe fn visible_windows() -> Vec<isize> {
    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let mut title = [0u16; 256];
        let length = GetWindowTextW(hwnd, &mut title);
        let caption = String::from_utf16_lossy(&title[..length as usize]).to_lowercase();
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|h| !h.is_invalid());
        if !main_window_candidate(
            &caption,
            owned,
            GetWindowLongW(hwnd, GWL_STYLE) as u32,
            GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
        ) {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut name = [0u16; 1024];
            let mut count = name.len() as u32;
            if QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_FORMAT(0),
                PWSTR(name.as_mut_ptr()),
                &mut count,
            )
            .is_ok()
            {
                let exe = String::from_utf16_lossy(&name[..count as usize]).to_lowercase();
                if exe.contains("openai.codex") || exe.contains("openai\\codex") {
                    (*(param.0 as *mut Vec<isize>)).push(hwnd.0 as isize);
                }
            }
            let _ = CloseHandle(process);
        }
        true.into()
    }
    let mut windows = Vec::new();
    let _ = EnumWindows(Some(visit), LPARAM(&mut windows as *mut _ as isize));
    let foreground = GetForegroundWindow().0 as isize;
    windows.sort_by_key(|h| *h != foreground);
    windows
}
fn main_window_candidate(caption: &str, owned: bool, style: u32, extended: u32) -> bool {
    let title = caption.trim();
    !owned
        && style & WS_CHILD.0 == 0
        && extended & WS_EX_TOOLWINDOW.0 == 0
        && (title == "codex"
            || title == "chatgpt"
            || title.ends_with(" - codex")
            || title.ends_with(" - chatgpt"))
}
pub unsafe fn bounds(hwnd: isize) -> Option<[i32; 4]> {
    let h = HWND(hwnd as *mut _);
    if hwnd == 0 || !IsWindow(h).as_bool() {
        return None;
    }
    let mut rect = RECT::default();
    GetWindowRect(h, &mut rect).ok()?;
    Some([rect.left, rect.top, rect.right, rect.bottom])
}
pub unsafe fn shown(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut _);
    hwnd != 0 && IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool()
}

pub unsafe fn request_foreground(hwnd: HWND) {
    if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() { return; }
    if IsIconic(hwnd).as_bool() {
        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
    }
    if GetForegroundWindow() != hwnd {
        let _ = SetForegroundWindow(hwnd);
    }
}

pub unsafe fn focus(hwnd: HWND) -> bool {
    request_foreground(hwnd);
    for _ in 0..12 {
        if GetForegroundWindow() == hwnd && !IsIconic(hwnd).as_bool() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
        if GetForegroundWindow() != hwnd && !IsIconic(hwnd).as_bool() {
            let _ = SetForegroundWindow(hwnd);
        }
    }
    false
}

pub unsafe fn restore_foreground(target: HWND) {
    if target.is_invalid() || !IsWindow(target).as_bool() || !IsWindowVisible(target).as_bool() {
        return;
    }
    let fg = GetForegroundWindow();
    if fg == target {
        return;
    }
    if SetForegroundWindow(target).as_bool() && GetForegroundWindow() == target {
        return;
    }
    let current_tid = GetCurrentThreadId();
    let fg_tid = if !fg.is_invalid() {
        GetWindowThreadProcessId(fg, None)
    } else {
        0
    };
    let target_tid = GetWindowThreadProcessId(target, None);
    let attach_fg = fg_tid != 0 && fg_tid != current_tid;
    let attach_target = target_tid != 0 && target_tid != current_tid && target_tid != fg_tid;
    let attached_fg = attach_fg && AttachThreadInput(current_tid, fg_tid, true).as_bool();
    let attached_target =
        attach_target && AttachThreadInput(current_tid, target_tid, true).as_bool();
    let _ = BringWindowToTop(target);
    let _ = SetForegroundWindow(target);
    if attached_target {
        let _ = AttachThreadInput(current_tid, target_tid, false);
    }
    if attached_fg {
        let _ = AttachThreadInput(current_tid, fg_tid, false);
    }
}

/// Best-effort sidebar expansion before navigating. Never toggle an already
/// expanded project, and never guess if the accessibility tree is ambiguous.
pub fn expand_project(hwnd:isize,name:&str) -> Result<bool> {
    unsafe {
        if !shown(hwnd) || name.trim().is_empty() {return Ok(false);}
        CoInitializeEx(None,COINIT_MULTITHREADED).ok()?;
        let result=(|| -> Result<bool> {
            let ui:IUIAutomation=CoCreateInstance(&CUIAutomation,None,CLSCTX_INPROC_SERVER)?;
            let root=ui.ElementFromHandle(HWND(hwnd as *mut _))?;
            let groups=ui.CreatePropertyCondition(UIA_ControlTypePropertyId,&VARIANT::from(UIA_GroupControlTypeId.0))?;
            let all=root.FindAll(TreeScope_Descendants,&groups)?;
            let buttons=ui.CreatePropertyCondition(UIA_ControlTypePropertyId,&VARIANT::from(UIA_ButtonControlTypeId.0))?;
            let lists=ui.CreatePropertyCondition(UIA_ControlTypePropertyId,&VARIANT::from(UIA_ListControlTypeId.0))?;
            let mut candidates=Vec::new();
            for i in 0..all.Length()?.min(4096) {
                let group=all.GetElement(i)?;
                if group.CurrentName().ok().map(|s|s.to_string()).as_deref()!=Some(name) {continue;}
                let matches=group.FindAll(TreeScope_Descendants,&buttons)?;
                let mut exact=Vec::new();
                for j in 0..matches.Length()?.min(512) {let b=matches.GetElement(j)?;if b.CurrentName().ok().map(|s|s.to_string()).as_deref()==Some(name){exact.push(b);}}
                if exact.len()==1 {candidates.push((group,exact.remove(0)));}
            }
            if candidates.len()!=1 {return Ok(false);}
            let (group,button)=candidates.remove(0);
            // The project's nested chat list only exists while expanded.
            if group.FindFirst(TreeScope_Descendants,&lists).is_ok(){return Ok(true);}
            if let Ok(pattern)=button.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
                if pattern.CurrentExpandCollapseState()? != ExpandCollapseState_Collapsed {return Ok(false);}
                pattern.Expand()?;
            } else {
                // The current Codex version exposes its project header as a
                // plain button. Only invoke after the exact unique project
                // group was found and its chat list is confirmed absent.
                let invoke:IUIAutomationInvokePattern=button.GetCurrentPatternAs(UIA_InvokePatternId)?;
                invoke.Invoke()?;
            }
            for _ in 0..10 {thread::sleep(Duration::from_millis(50));if group.FindFirst(TreeScope_Descendants,&lists).is_ok(){return Ok(true);}}
            Ok(false)
        })();
        CoUninitialize();
        result
    }
}

struct Tracker {
    ui: IUIAutomation,
    document: Option<IUIAutomationElement>,
    hwnd: isize,
    checked: Instant,
    resolved_name: String,
    resolved_id: Option<String>,
    resolved_at: Instant,
}
impl Tracker {
    unsafe fn new() -> Result<Self> {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let ui = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        Ok(Self {
            ui,
            document: None,
            hwnd: 0,
            checked: Instant::now(),
            resolved_name: String::new(),
            resolved_id: None,
            resolved_at: Instant::now(),
        })
    }
    unsafe fn poll(&mut self, store: &Store) -> Result<(isize, Option<String>, String)> {
        if self.document.is_none() || self.checked.elapsed() > Duration::from_secs(1) {
            let windows = visible_windows();
            self.checked = Instant::now();
            if windows.is_empty() {
                self.document = None;
                return Ok((self.hwnd, None, String::new()));
            }
            let fg = GetForegroundWindow().0 as isize;
            let h = if windows.contains(&fg) {
                fg
            } else if windows.contains(&self.hwnd) {
                self.hwnd
            } else {
                windows[0]
            };
            if h != self.hwnd || self.document.is_none() {
                self.resolved_name.clear();
                self.hwnd = h;
                let root = self.ui.ElementFromHandle(HWND(h as *mut _))?;
                let condition = self.ui.CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_DocumentControlTypeId.0),
                )?;
                self.document = root.FindFirst(TreeScope_Descendants, &condition).ok();
            }
        }
        let Some(document) = &self.document else {
            return Ok((self.hwnd, None, String::new()));
        };
        let name = document.CurrentName()?.to_string();
        if name.is_empty() {
            self.document = None;
            return Ok((self.hwnd, None, String::new()));
        }
        let retry = if self.resolved_id.is_some() { Duration::from_secs(5) } else { Duration::from_millis(500) };
        if self.resolved_name != name || self.resolved_at.elapsed() >= retry {
            if let Ok(culture)=document.CurrentCulture(){crate::locale::follow(culture as u16);}
            self.resolved_id = store.resolve(&name)?;
            self.resolved_name = name.clone();
            self.resolved_at = Instant::now();
        }
        let id = self.resolved_id.clone();
        if document.CurrentName()?.to_string() != name {
            return Ok((self.hwnd, None, String::new()));
        }
        Ok((self.hwnd, id, name))
    }
    unsafe fn titlebar(&self, hwnd: isize) -> Result<Option<[i32; 4]>> {
        titlebar(&self.ui, hwnd)
    }
}

pub(crate) unsafe fn titlebar(ui: &IUIAutomation, hwnd: isize) -> Result<Option<[i32; 4]>> {
    if !shown(hwnd) { return Ok(None); }
    let Some(frame) = bounds(hwnd) else { return Ok(None); };
    let scale = GetDpiForWindow(HWND(hwnd as *mut _)).max(96) as f64 / 96.;
    let root = ui.ElementFromHandle(HWND(hwnd as *mut _))?;
    let width = (f64::from(frame[2] - frame[0]) / scale).round() as i32;
    let mut controls = header_controls(ui, &root, frame, scale, [2, 42], 1)?;
    controls.push([width - 140, 0, width, 36]);
    Ok(Some(titlebar_slot(width, &controls)))
}

fn header_item(kind: UIA_CONTROLTYPE_ID, r: [i32; 4], band: [i32; 2]) -> bool {
    // Chromium breadcrumb buttons can extend below the overlay while their text is inside it.
    r[0] < r[2] && r[1] < band[1] && r[3] > band[0] && (1..=64).contains(&(r[3]-r[1]))
        && [UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
            UIA_EditControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
            UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId,
            UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TextControlTypeId].contains(&kind)
}

pub(crate) unsafe fn header_controls(
    ui: &IUIAutomation, root: &IUIAutomationElement, frame: [i32; 4], scale: f64,
    band: [i32; 2], document_limit: u8,
) -> Result<Vec<[i32; 4]>> {
    let condition = ui.CreateTrueCondition()?;
    let cache = ui.CreateCacheRequest()?;
    for property in [UIA_ControlTypePropertyId, UIA_BoundingRectanglePropertyId,
        UIA_IsOffscreenPropertyId, UIA_ClassNamePropertyId] {
        cache.AddProperty(property)?;
    }
    let documents = u8::from(root.CurrentControlType()? == UIA_DocumentControlTypeId);
    let mut stack = vec![(root.clone(), 0, documents)];
    let mut controls = Vec::new();
    let mut visited = 0;
    while let Some((element, depth, documents)) = stack.pop() {
        if depth >= 24 || visited >= 240 { continue; }
        visited += 1;
        let Ok(children) = element.FindAllBuildCache(TreeScope_Children, &condition, &cache) else { continue; };
        for i in (0..children.Length()?.min(200)).rev() {
            let Ok(child) = children.GetElement(i) else { continue; };
            let (Ok(box_), Ok(kind)) = (child.CachedBoundingRectangle(), child.CachedControlType()) else { continue; };
            let r = [box_.left-frame[0], box_.top-frame[1], box_.right-frame[0], box_.bottom-frame[1]]
                .map(|v| (f64::from(v) / scale).round() as i32);
            if r[0] >= r[2] || r[3] <= band[0] || r[1] >= band[1] { continue; }
            let docs = documents + u8::from(kind == UIA_DocumentControlTypeId);
            if docs > document_limit { continue; }
            if kind == UIA_PaneControlTypeId && child.CachedClassName().is_ok_and(|s| s == "CodexSessionBarRust") { continue; }
            if header_item(kind, r, band) && child.CachedIsOffscreen().is_ok_and(|v| !v.as_bool()) {
                controls.push(r);
            }
            if kind != UIA_TextControlTypeId && kind != UIA_ImageControlTypeId {
                stack.push((child, depth+1, docs));
            }
        }
    }
    Ok(controls)
}
impl Drop for Tracker {
    fn drop(&mut self) {
        self.document = None;
        unsafe {
            CoUninitialize();
        }
    }
}

pub fn titlebar_slot(width: i32, controls: &[[i32; 4]]) -> [i32; 4] {
    if controls.is_empty() {
        return [340, 2, 340.max(width - 150), 42];
    }
    let mut intervals: Vec<_> = controls
        .iter()
        .filter(|r| r[2] > r[0] && r[3] > 2 && r[1] < 42)
        .filter(|r| r[2] > 0 && r[0] < width)
        .map(|r| ((r[0] - 8).max(0), (r[2] + 8).min(width)))
        .collect();
    intervals.sort();
    let (mut cursor, mut best) = (8, (0, 0, 0));
    for (left, right) in intervals {
        if left > cursor && left - cursor > best.0 {
            best = (left - cursor, cursor, left);
        }
        cursor = cursor.max(right);
    }
    if width - 8 - cursor > best.0 {
        best = (width - 8 - cursor, cursor, width - 8);
    }
    [best.1, 2, best.2, 42]
}
pub fn start(paths: &Paths, state: &State, stop: &Stop) -> Vec<thread::JoinHandle<()>> {
    let mut handles = Vec::new();
    let (p, s, done) = (paths.clone(), state.clone(), stop.clone());
    handles.push(thread::spawn(move || unsafe {
        let mut tracker = None;
        let store = Store::new(&p);
        while !done.load(Ordering::Relaxed) {
            if tracker.is_none() {
                tracker = Tracker::new().ok();
            }
            if let Some(t) = tracker.as_mut() {
                match t.poll(&store) {
                    Ok((hwnd, id, label)) => {
                        let mut live = s.lock().unwrap();
                        if live.view != id || live.view_label != label {
                            live.refresh_events.notify();
                            live.detected_at = now();
                            if live.auto_thread {
                                live.snapshot = None;
                            }
                        }
                        live.host = hwnd;
                        live.view = id;
                        live.view_label = label;
                        live.view_error.clear();
                    }
                    Err(e) => {
                        t.document = None;
                        let mut live = s.lock().unwrap();
                        live.view = None;
                        live.view_label.clear();
                        if live.auto_thread {
                            live.snapshot = None;
                        }
                        live.view_error = format!("{e:#}");
                    }
                }
            }
            let delay=s.lock().unwrap().refresh_options.host_ms;
            thread::sleep(Duration::from_millis(delay));
        }
    }));
    let (s, done, p) = (state.clone(), stop.clone(), paths.clone());
    handles.push(thread::spawn(move || unsafe {
        let mut tracker = None;
        let mut last_geometry = None;
        let mut layout_checked = Instant::now();
        let mut last_title = String::new();
        let mut secondary_layouts = std::collections::HashMap::new();
        let store = Store::new(&p);
        let mut secondary: Vec<DockedWindow> = Vec::new();
        while !done.load(Ordering::Relaxed) {
            if tracker.is_none() {
                tracker = Tracker::new().ok();
            }
            let (hwnd, title, fallback) = {
                let live = s.lock().unwrap();
                (live.host, live.view_label.clone(), Duration::from_secs(live.refresh_options.fallback_secs.min(15)))
            };
            if hwnd != 0 {
                let geometry = bounds(hwnd).map(|r| (hwnd,r[2]-r[0],GetDpiForWindow(HWND(hwnd as *mut _))));
                if geometry!=last_geometry || title != last_title || layout_checked.elapsed()>=fallback {
                  if let Some(t) = &tracker {
                    if let Ok(Some(slot)) = t.titlebar(hwnd) {
                        let mut live = s.lock().unwrap();
                        live.slot = Some(slot);
                        live.slot_host = hwnd;
                        last_geometry=geometry;
                        last_title=title;
                        layout_checked=Instant::now();
                    }
                  }
                }
            }
            if let Some(t) = &tracker {
                let mut next = Vec::new();
                let condition = t.ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_DocumentControlTypeId.0)).ok();
                if let Some(condition) = condition {
                    for window in visible_windows().into_iter().filter(|&window| window != hwnd) {
                        let label = t.ui.ElementFromHandle(HWND(window as *mut _)).ok()
                            .and_then(|root| root.FindFirst(TreeScope_Descendants, &condition).ok())
                            .and_then(|doc| doc.CurrentName().ok()).map(|name| name.to_string()).unwrap_or_default();
                        let previous = secondary.iter().find(|row| row.hwnd == window);
                        let same = previous.filter(|row| row.label == label);
                        let conversation = match same {
                            Some(row) => row.conversation.clone(),
                            None => store.resolve(&label).ok().flatten(),
                        };
                        let geometry = bounds(window).map(|r| (r[2]-r[0], r[3]-r[1], GetDpiForWindow(HWND(window as *mut _))));
                        let slot = if same.is_some() && secondary_layouts.get(&window).is_some_and(|&(g, until)| g == geometry && Instant::now() < until) {
                            same.and_then(|r| r.slot)
                        } else {
                            secondary_layouts.insert(window, (geometry, Instant::now()+fallback));
                            t.titlebar(window).ok().flatten()
                        };
                        next.push(DockedWindow { hwnd: window, label, conversation, slot });
                    }
                }
                secondary_layouts.retain(|id, _| next.iter().any(|r| r.hwnd == *id));
                if next != secondary { s.lock().unwrap().codex_windows = next.clone(); secondary = next; }
            }
            for _ in 0..10 {
                if done.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }));
    handles
}

pub fn inspect(paths: &Paths) -> Result<()> {
    unsafe {
        let mut tracker = Tracker::new()?;
        let mut store = Store::new(paths);
        let (hwnd, id, label) = tracker.poll(&store)?;
        let snapshot = id.as_deref().and_then(|id| store.read(id).ok());
        let slot = tracker.titlebar(hwnd).ok().flatten();
        paths.write("rust-observe.json",&serde_json::json!({"time":now(),"host_window":hwnd,"identified":id.is_some(),"label":label,"snapshot":snapshot,"slot":slot,"mutations":false}));
        println!(
            "{}",
            serde_json::json!({"host_found":hwnd!=0,"identified":id.is_some(),"tokens_available":snapshot.as_ref().and_then(|s|s.tokens()).is_some(),"slot":slot,"mutations":false})
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_follow_main_window() {
        let main = WS_OVERLAPPEDWINDOW.0;
        assert!(main_window_candidate("codex", false, main, 0));
        assert!(main_window_candidate("chatgpt", false, main, 0));
        assert!(!main_window_candidate("about chatgpt", false, main, 0));
        assert!(!main_window_candidate("codex", true, main, 0));
        assert!(!main_window_candidate(
            "codex",
            false,
            main,
            WS_EX_TOOLWINDOW.0
        ));
        assert!(!main_window_candidate("codex", false, WS_CHILD.0, 0));
    }
    #[test]
    fn breadcrumb_that_extends_past_the_bar_blocks_its_horizontal_span() {
        let band = [1, 36];
        let breadcrumb = [273, 11, 656, 39];
        assert!(header_item(UIA_HyperlinkControlTypeId, breadcrumb, band));
        assert!(header_item(UIA_TextControlTypeId, breadcrumb, band));
        assert!(!header_item(UIA_TextControlTypeId, [270, 45, 656, 63], band));
        assert!(!header_item(UIA_GroupControlTypeId, [0, 0, 1144, 44], band));
        assert_eq!(titlebar_slot(1144, &[[20, 11, 190, 39], breadcrumb, [990, 1, 1144, 39]]), [664, 2, 982, 42]);
    }

    #[test]
    fn blank_slot_avoids_menus() {
        assert_eq!(
            titlebar_slot(
                1482,
                &[[6, 4, 102, 32], [108, 6, 317, 30], [1342, 0, 1482, 36]]
            ),
            [325, 2, 1334, 42]
        );
    }
}
