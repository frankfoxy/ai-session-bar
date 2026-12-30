use anyhow::{bail, ensure, Context, Result};
use crate::host::{cached_document_route, focus, CachedElements};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, BSTR, PCWSTR, PWSTR, VARIANT},
    Win32::{
        Foundation::*,
        System::{Com::*, Threading::*},
        UI::{Accessibility::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

fn matching_windows(exe: &Path) -> Vec<HWND> {
    struct Search<'a> {
        exe: &'a Path,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool()
            || GetWindowTextLengthW(hwnd) == 0
            || GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid())
        {
            return true.into();
        }
        let search = &mut *(data.0 as *mut Search<'_>);
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path = [0u16; 1024];
            let mut length = path.len() as u32;
            if QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_FORMAT(0),
                PWSTR(path.as_mut_ptr()),
                &mut length,
            )
            .is_ok()
                && String::from_utf16_lossy(&path[..length as usize])
                    .eq_ignore_ascii_case(&search.exe.to_string_lossy())
            {
                search.found.push(hwnd);
            }
            let _ = CloseHandle(process);
        }
        true.into()
    }
    let mut search = Search {
        exe,
        found: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut search as *mut _ as isize));
        let front = GetForegroundWindow();
        search.found.sort_by_key(|hwnd| *hwnd != front);
    }
    search.found
}

pub(super) fn running(exe: &Path) -> bool {
    !matching_windows(exe).is_empty()
}

pub(super) fn registered_executable() -> Option<PathBuf> {
    let mut output = [0u16; 1024];
    let mut len = output.len() as u32;
    unsafe {
        AssocQueryStringW(
            ASSOCF_IS_PROTOCOL,
            ASSOCSTR_EXECUTABLE,
            w!("antigravity"),
            PCWSTR::null(),
            PWSTR(output.as_mut_ptr()),
            &mut len,
        )
        .ok()
        .ok()?;
    }
    let end = output.iter().position(|&v| v == 0)?;
    let path = PathBuf::from(String::from_utf16(&output[..end]).ok()?);
    (path.is_absolute()
        && path.file_name()?.eq_ignore_ascii_case("Antigravity.exe")
        && path.is_file())
    .then_some(path)
}

pub(crate) unsafe fn elements(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    kind: UIA_CONTROLTYPE_ID,
) -> Result<impl Iterator<Item = IUIAutomationElement>> {
    let condition =
        ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kind.0))?;
    let found = root.FindAll(TreeScope_Descendants, &condition)?;
    Ok((0..found.Length()?.min(2500)).filter_map(move |i| found.GetElement(i).ok()))
}

fn conversation_url(value: &str, id: &str) -> bool {
    conversation_id(value) == Some(id)
}

fn desktop_route(value: &str) -> Option<&str> {
    // Desktop 2.40 uses HTTP on loopback. Older releases use HTTPS.
    let local = value.strip_prefix("https://127.0.0.1:")
        .or_else(|| value.strip_prefix("http://127.0.0.1:"))?;
    let (port, path) = local.split_once('/')?;
    if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().ok()? == 0 {
        return None;
    }
    path.split(['?', '#']).next()
}

fn conversation_id(value: &str) -> Option<&str> {
    desktop_route(value)?.strip_prefix("c/").filter(|id| super::valid_id(id))
}

pub(crate) fn desktop_titlebar_slot(width: i32, mut controls: Vec<[i32; 4]>, caption: Option<[i32; 4]>) -> [i32; 4] {
    if controls.is_empty() {
        // Reserve space for the menus until the accessibility tree is ready.
        controls.push([0, 0, 320.min(width / 3), 36]);
    }
    controls.push(caption.unwrap_or([(width - 140).max(0), 0, width, 30]));
    let [left, _, right, _] = crate::host::titlebar_slot(width, &controls);
    [left, 1, right, 36]
}

unsafe fn desktop_titlebar(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    host: [i32; 4],
    dpi: u32,
) -> Result<Option<[i32; 4]>> {
    let scale = dpi.max(96) as f64 / 96.;
    let relative = |r: RECT| {
        [r.left - host[0], r.top - host[1], r.right - host[0], r.bottom - host[1]]
            .map(|coordinate| (f64::from(coordinate) / scale).round() as i32)
    };
    let shell = elements(ui, root, UIA_DocumentControlTypeId)?.filter_map(|doc| {
        if doc.CurrentIsOffscreen().ok()?.as_bool() { return None; }
        let route = current_route(&doc).ok()?.to_string();
        desktop_route(&route)?;
        let r = doc.CurrentBoundingRectangle().ok()?;
        let coverage = i64::from((r.right - r.left).max(0)) * i64::from((r.bottom - r.top).max(0));
        Some((doc, coverage, conversation_id(&route).is_some()))
    }).max_by_key(|(_, coverage, known_conversation)| (*coverage, *known_conversation));
    let width = relative(RECT { left: host[0], top: host[1], right: host[2], bottom: host[3] })[2];
    let caption_class = VARIANT::from("WinCaptionButtonContainer");
    let caption = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &caption_class)
        .and_then(|condition| root.FindFirst(TreeScope_Descendants, &condition)).ok()
        .and_then(|element| element.CurrentBoundingRectangle().ok()).map(relative)
        .filter(|r| r[0] >= width / 2 && r[0] < r[2] && r[2] <= width && r[3] > 2 && r[1] < 34);
    // The document URL can disappear during navigation. The window still
    // exposes its header, sometimes inside a wrapper document.
    let controls = match &shell {
        Some((doc, _, _)) => crate::host::header_controls(ui, doc, host, scale, [1, 36], 1)?,
        None => crate::host::header_controls(ui, root, host, scale, [1, 36], 2)?,
    };
    Ok(Some(desktop_titlebar_slot(width, controls, caption)))
}

const MODEL_PICKER_PREFIX: &str = "Select model, current:";

fn model_from_picker(name: &str) -> Option<(&str, Option<&str>)> {
    let model = name.strip_prefix(MODEL_PICKER_PREFIX)?.trim();
    // The picker can append a sentence about when the selection takes effect.
    // A dot followed by a space separates the hint without splitting versions
    // such as "4.5".
    let (model, hint) = model.split_once(". ").map_or((model, None), |(selection, hint)| {
        (selection.trim(), Some(hint.trim()))
    });
    let hint = hint.filter(|hint| !hint.is_empty() && hint.len() <= 320 && !hint.chars().any(char::is_control));
    (!model.is_empty() && model.len() <= 120 && !model.chars().any(char::is_control))
        .then_some((model, hint))
}

fn unique_picker_selection(names: impl Iterator<Item = String>) -> Option<super::ModelSelection> {
    let mut selected: Option<super::ModelSelection> = None;
    for name in names {
        let Some((name, hint)) = model_from_picker(&name) else { continue; };
        match &mut selected {
            Some(previous) if previous.name != name => return None,
            Some(previous) if previous.effect_hint.is_none() => previous.effect_hint = hint.map(str::to_owned),
            Some(_) => {}
            None => selected = Some(super::ModelSelection { name: name.into(), effect_hint: hint.map(str::to_owned) }),
        }
    }
    selected
}

unsafe fn model_picker_query(ui: &IUIAutomation) -> Result<(IUIAutomationCondition, IUIAutomationCacheRequest)> {
    let button = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ButtonControlTypeId.0))?;
    let cache = ui.CreateCacheRequest()?;
    cache.AddProperty(UIA_NamePropertyId)?;
    cache.AddProperty(UIA_IsOffscreenPropertyId)?;
    cache.SetAutomationElementMode(AutomationElementMode_None)?;
    Ok((button, cache))
}

unsafe fn selected_model(root: &IUIAutomationElement, picker: &IUIAutomationCondition, cache: &IUIAutomationCacheRequest) -> Result<Option<super::ModelSelection>> {
    // Filter Chromium's accessible names locally. Some versions do not
    // match substring conditions even though they expose the picker name.
    let buttons = root.FindAllBuildCache(TreeScope_Descendants, picker, cache)?;
    Ok(unique_picker_selection((0..buttons.Length()?).filter_map(|index| {
        let button = buttons.GetElement(index).ok()?;
        if button.CachedIsOffscreen().ok()?.as_bool() { return None; }
        Some(button.CachedName().ok()?.to_string())
    })))
}

unsafe fn direct_selected_model(ui: &IUIAutomation, root: &IUIAutomationElement) -> Option<super::ModelSelection> {
    unique_picker_selection(elements(ui, root, UIA_ButtonControlTypeId).ok()?.filter_map(|button| {
        let name = button.CurrentName().ok()?.to_string();
        if !name.starts_with(MODEL_PICKER_PREFIX) || button.CurrentIsOffscreen().ok()?.as_bool() { return None; }
        Some(name)
    }))
}

struct VisibleChat {
    id: String,
    title: String,
    unambiguous: bool,
}

fn visible_chat(mut docs: impl Iterator<Item = (String, String)>) -> Option<VisibleChat> {
    let (id, title) = docs.next()?;
    let title = title.strip_suffix(" - Antigravity").unwrap_or(&title);
    let title = title.rsplit_once(" - ").map_or(title, |(label, _)| label);
    let unambiguous = docs.all(|(other, _)| id == other);
    Some(VisibleChat { id: format!("{}{id}", super::PREFIX), title: title.to_owned(), unambiguous })
}

unsafe fn cached_chat(root: &IUIAutomationElement, documents: &CachedElements) -> Result<Option<VisibleChat>> {
    Ok(visible_chat(documents.find(root)?.filter_map(|doc| {
        if doc.CachedIsOffscreen().ok()?.as_bool() { return None; }
        let route = cached_document_route(&doc)?;
        let id = conversation_id(&route)?.to_owned();
        let name = doc.CachedName().map(|name| name.to_string()).unwrap_or_default();
        Some((id, name))
    })))
}

unsafe fn direct_chat(ui: &IUIAutomation, root: &IUIAutomationElement) -> Result<Option<VisibleChat>> {
    Ok(visible_chat(elements(ui, root, UIA_DocumentControlTypeId)?.filter_map(|doc| {
        if doc.CurrentIsOffscreen().ok()?.as_bool() { return None; }
        let route = current_route(&doc).ok()?.to_string();
        let id = conversation_id(&route)?.to_owned();
        let name = doc.CurrentName().map(|name| name.to_string()).unwrap_or_default();
        Some((id, name))
    })))
}

pub fn start_desktop(state: &crate::State, stop: &crate::Stop) -> Option<thread::JoinHandle<()>> {
    let exe=super::executable()?;
    let state=state.clone();
    let stop=stop.clone();
    thread::Builder::new().name("antigravity-window".into()).spawn(move || unsafe {
        if CoInitializeEx(None,COINIT_MULTITHREADED).is_err() { return; }
        if let Ok(ui)=CoCreateInstance::<_,IUIAutomation>(&CUIAutomation,None,CLSCTX_INPROC_SERVER) {
            let mut last=super::Desktop::default();
            let mut windows_before: Vec<super::Desktop> = Vec::new();
            let mut handles = Vec::new();
            let mut previous_foreground = HWND::default();
            let mut previous_chat: Option<String> = None;
            let mut windows_due = Instant::now();
            let mut foreground_due = Instant::now();
            let mut background_due = Instant::now();
            let mut slots = HashMap::new();
            let mut model_due=Instant::now();
            let picker = model_picker_query(&ui).ok();
            let documents = CachedElements::new(&ui, &[UIA_DocumentControlTypeId],
                &[UIA_IsOffscreenPropertyId, UIA_NamePropertyId, UIA_ValueValuePropertyId]).ok();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let enabled=state.lock().unwrap().antigravity_enabled;
                let mut observed = Vec::new();
                let foreground_window = GetForegroundWindow();
                let mut foreground_chat = None;
                if enabled {
                    let now = Instant::now();
                    let foreground_changed = previous_foreground != foreground_window;
                    if now >= windows_due {
                        handles = matching_windows(&exe);
                        windows_due = now + Duration::from_secs(if handles.is_empty() { 4 } else { 2 });
                    }
                    let refresh_foreground = handles.contains(&foreground_window)
                        && (foreground_changed || now >= foreground_due);
                    if refresh_foreground {
                        foreground_due = now + Duration::from_millis(1400);
                    }
                    let refresh_background = now >= background_due;
                    if refresh_background { background_due = now + Duration::from_secs(20); }
                    slots.retain(|window, _| handles.iter().any(|hwnd| hwnd.0 as isize == *window));
                    let refresh_model = refresh_foreground && now >= model_due;
                    if refresh_model { model_due = now + Duration::from_secs(4); }
                    for &hwnd in &handles {
                        let handle = hwnd.0 as isize;
                        if !IsWindow(hwnd).as_bool() { continue; }
                        let previous = windows_before.iter().find(|entry| entry.hwnd == handle);
                        let mut desktop = super::Desktop { hwnd: handle, slot: previous.and_then(|entry| entry.slot), ..Default::default() };
                        if crate::host::shown(handle) {
                            let foreground = hwnd == foreground_window;
                            let frame = crate::host::bounds(handle);
                            let dpi = GetDpiForWindow(hwnd);
                            let geometry = frame.map(|r| (r[2] - r[0], r[3] - r[1], dpi));
                            let refresh_slot = geometry.is_some_and(|g| slots.get(&handle)
                                .is_none_or(|&(before, until)| before != g || now >= until));
                            if let Some(cached) = previous.filter(|_| !refresh_slot && {
                                if foreground { !refresh_foreground } else { !refresh_background }
                            }) {
                                if foreground {
                                    foreground_chat = previous_chat.clone();
                                }
                                observed.push(cached.clone());
                                continue;
                            }
                            let root = ui.ElementFromHandle(hwnd);
                            let observed_chat = root.as_ref().map_err(|error| anyhow::anyhow!("Window accessibility: {error}"))
                                .and_then(|root| {
                                    if let Some(chat) = documents.as_ref().and_then(|query| cached_chat(root, query).ok().flatten()) {
                                        return Ok(Some((chat, "cached")));
                                    }
                                    direct_chat(&ui, root).map(|chat| chat.map(|chat| (chat, "direct")))
                                });
                            match observed_chat {
                                Ok(Some((chat, source))) => {
                                    if foreground && chat.unambiguous {
                                        foreground_chat = Some(chat.id.clone());
                                    }
                                    desktop.conversation = Some(chat.id);
                                    desktop.label = chat.title;
                                    desktop.route_source = Some(source);
                                }
                                Ok(None) => {}
                                Err(error) => desktop.observer_error = error.to_string(),
                            }
                            let previous_model = previous.filter(|entry| entry.conversation == desktop.conversation);
                            desktop.selected_model = previous_model.and_then(|entry| entry.selected_model.clone());
                            if desktop.conversation.is_some() && (refresh_model || !foreground || foreground_changed || previous_model.is_none()) {
                                if let Ok(root) = root.as_ref() {
                                    let model = picker.as_ref().and_then(|(condition, cache)| selected_model(root, condition, cache).ok().flatten())
                                        .or_else(|| direct_selected_model(&ui, root));
                                    if model.is_some() {
                                        desktop.selected_model = model;
                                    }
                                }
                            }
                            let title_changed = previous.is_none_or(|old| old.conversation != desktop.conversation || old.label != desktop.label);
                            if let Some(geometry) = geometry.filter(|_| refresh_slot || title_changed) {
                                let changed = slots.insert(handle, (geometry, now + Duration::from_secs(15)))
                                    .is_none_or(|(before, _)| before != geometry);
                                let slot = root.as_ref().ok().zip(frame)
                                    .and_then(|(root, frame)| desktop_titlebar(&ui, root, frame, dpi).ok().flatten());
                                if slot.is_some() || changed { desktop.slot = slot; }
                            }
                        }
                        observed.push(desktop);
                    }
                } else {
                    handles.clear();
                    slots.clear();
                    windows_due = Instant::now();
                }
                previous_foreground = foreground_window;
                let active=GetForegroundWindow();
                if active != foreground_window { foreground_chat = None; }
                previous_chat.clone_from(&foreground_chat);
                let active=active.0 as isize;
                let selected=observed.iter().find(|entry| entry.hwnd==active)
                    .or_else(||observed.iter().find(|entry| entry.hwnd==last.hwnd && crate::host::shown(entry.hwnd)))
                    .or_else(||observed.iter().find(|entry|crate::host::shown(entry.hwnd)))
                    .or_else(||observed.first()).cloned().unwrap_or_default();
                observed.sort_by_key(|entry| entry.hwnd);
                {
                    let mut shared=state.lock().unwrap();
                    if shared.antigravity_enabled==enabled {
                        super::observe_foreground_chat(&mut shared, foreground_chat);
                        if selected!=last || observed!=windows_before {
                            shared.antigravity_desktop=selected.clone();
                            shared.antigravity_windows=observed.clone();
                            last=selected;
                            windows_before=observed;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(350));
            }
        }
        CoUninitialize();
    }).ok()
}

unsafe fn current_route(element: &IUIAutomationElement) -> windows::core::Result<BSTR> {
    element
        .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        .and_then(|pattern| pattern.CurrentValue())
}

pub(super) unsafe fn url_matches(element: &IUIAutomationElement, id: &str) -> bool {
    current_route(element)
        .is_ok_and(|url| conversation_url(&url.to_string(), id))
}

unsafe fn current(ui: &IUIAutomation, root: &IUIAutomationElement, id: &str) -> bool {
    elements(ui, root, UIA_DocumentControlTypeId)
        .is_ok_and(|mut documents| documents.any(|doc| {
            doc.CurrentIsOffscreen().is_ok_and(|state| !state.as_bool()) && url_matches(&doc, id)
        }))
}

unsafe fn search_shortcut(hwnd: HWND) -> Result<()> {
    desktop_keys(hwnd, &[VK_CONTROL, VK_K]).context("Could not open Antigravity search")
}

pub(crate) unsafe fn desktop_keys(hwnd: HWND, keys: &[VIRTUAL_KEY]) -> Result<()> {
    ensure!(
        GetForegroundWindow() == hwnd,
        "Antigravity Desktop is not in the foreground"
    );
    ensure!(
        [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .into_iter()
            .all(|key| GetAsyncKeyState(i32::from(key.0)) >= 0),
        "Release the keyboard shortcut modifiers and try again"
    );
    let input: Vec<_> = keys.iter().map(|&key| (key, false))
        .chain(keys.iter().rev().map(|&key| (key, true)))
        .map(|(key, up)| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    }).collect();
    ensure!(
        SendInput(&input, std::mem::size_of::<INPUT>() as i32) == input.len() as u32,
        "Could not send a key to Antigravity Desktop"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchCandidate {
    name: String,
    value: String,
    automation_id: String,
    help_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchPick {
    Exact(usize),
    Pending,
    Ambiguous,
}

fn normalized_words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn search_item_matches_title(item_name: &str, expected_title: &str) -> bool {
    let expected = normalized_words(expected_title);
    let item = normalized_words(item_name);
    if expected.is_empty() || item.is_empty() {
        return false;
    }
    if item == expected {
        return true;
    }
    if let Some(rest) = item.strip_prefix(&expected) {
        if rest.starts_with(' ') {
            return true;
        }
    }
    // Handle ellipsis-truncated titles inside narrow search rows.
    for suffix in ["…", "..."] {
        if let Some((prefix, _)) = item.split_once(suffix) {
            let prefix = prefix.trim_end();
            if prefix.chars().count() >= 4 && expected.starts_with(prefix) {
                return true;
            }
        }
    }
    false
}

fn candidate_mentions_id(candidate: &SearchCandidate, id: &str) -> bool {
    [
        candidate.name.as_str(),
        candidate.value.as_str(),
        candidate.automation_id.as_str(),
        candidate.help_text.as_str(),
    ]
    .into_iter()
    .any(|field| {
        field.split_whitespace().any(|word| word == id)
            || field.contains(id)
    })
}

fn pick_search_result(
    candidates: &[SearchCandidate],
    id: &str,
    expected_title: Option<&str>,
    initial_snapshot: &[String],
    elapsed: Duration,
) -> SearchPick {
    let mut id_matches = candidates
        .iter()
        .enumerate()
        .filter(|(_, item)| candidate_mentions_id(item, id))
        .map(|(index, _)| index);
    if let Some(index) = id_matches.next() {
        return if id_matches.next().is_none() {
            SearchPick::Exact(index)
        } else {
            SearchPick::Ambiguous
        };
    }

    let snapshot_changed = candidates.len() != initial_snapshot.len()
        || candidates
            .iter()
            .zip(initial_snapshot.iter())
            .any(|(item, initial)| item.name != *initial);
    if !snapshot_changed && elapsed < Duration::from_millis(300) {
        return SearchPick::Pending;
    }

    if candidates.len() == 1 {
        if expected_title.is_some_and(|title| search_item_matches_title(&candidates[0].name, title))
        {
            return SearchPick::Exact(0);
        }
        if snapshot_changed || elapsed >= Duration::from_millis(400) {
            return SearchPick::Exact(0);
        }
        return SearchPick::Pending;
    }

    if candidates.len() > 1 {
        if let Some(title) = expected_title {
            let filtered = candidates.len() < initial_snapshot.len()
                || snapshot_changed
                || elapsed >= Duration::from_millis(350);
            if filtered {
                let mut title_matches = candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| search_item_matches_title(&item.name, title))
                    .map(|(index, _)| index);
                if let Some(index) = title_matches.next() {
                    if title_matches.next().is_none() {
                        return SearchPick::Exact(index);
                    }
                }
            }
        }
    }

    SearchPick::Pending
}

unsafe fn search_box(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Option<(IUIAutomationElement, IUIAutomationValuePattern)> {
    let mut candidates = elements(ui, root, UIA_ComboBoxControlTypeId)
        .ok()?
        .filter_map(|element| {
            let name = element.CurrentName().ok()?.to_string();
            if !(name.starts_with("Search for conversations")
                || name.starts_with("搜索会话")
                || name.starts_with("搜尋對話"))
                || element.CurrentIsOffscreen().ok()?.as_bool()
            {
                return None;
            }
            let pattern = element.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
            Some((element, pattern))
        });
    let search = candidates.next()?;
    candidates.next().is_none().then_some(search)
}

unsafe fn search_popup_root(
    ui: &IUIAutomation,
    box_el: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    let walker = ui.RawViewWalker().ok()?;
    let mut current = box_el.clone();
    for _ in 0..5 {
        let parent = walker.GetParentElement(&current).ok()?;
        let kind = parent.CurrentControlType().ok()?;
        if kind == UIA_WindowControlTypeId {
            return Some(parent);
        }
        if kind == UIA_DocumentControlTypeId {
            return None;
        }
        current = parent;
    }
    None
}

unsafe fn search_result_items(
    ui: &IUIAutomation,
    box_el: &IUIAutomationElement,
    root: &IUIAutomationElement,
) -> Result<(Vec<IUIAutomationElement>, Vec<SearchCandidate>)> {
    let scope = search_popup_root(ui, box_el).unwrap_or_else(|| root.clone());
    let mut items = Vec::new();
    let mut candidates = Vec::new();
    for item in elements(ui, &scope, UIA_ListItemControlTypeId)? {
        if item.CurrentIsOffscreen().is_ok_and(|off| off.as_bool()) {
            continue;
        }
        let name = item.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        let value = current_route(&item).map(|s| s.to_string()).unwrap_or_default();
        let automation_id = item
            .CurrentAutomationId()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let help_text = item
            .CurrentHelpText()
            .map(|s| s.to_string())
            .unwrap_or_default();
        items.push(item);
        candidates.push(SearchCandidate {
            name,
            value,
            automation_id,
            help_text,
        });
    }
    Ok((items, candidates))
}

unsafe fn dismiss_search(ui: &IUIAutomation, root: &IUIAutomationElement, hwnd: HWND) {
    if search_box(ui, root).is_some() && GetForegroundWindow() == hwnd {
        let _ = desktop_keys(hwnd, &[VK_ESCAPE]);
        thread::sleep(Duration::from_millis(80));
        if search_box(ui, root).is_some() && GetForegroundWindow() == hwnd {
            let _ = desktop_keys(hwnd, &[VK_ESCAPE]);
        }
    }
}

unsafe fn activate_search_item(item: &IUIAutomationElement, hwnd: HWND) -> Result<()> {
    if let Ok(invoke_pattern) = item.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
        if invoke_pattern.Invoke().is_ok() {
            return Ok(());
        }
    }
    if let Ok(selection) = item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
        if selection.Select().is_ok() {
            return Ok(());
        }
    }
    if item.CurrentHasKeyboardFocus().is_ok_and(|focused| focused.as_bool()) {
        desktop_keys(hwnd, &[VK_RETURN])?;
        return Ok(());
    }
    bail!("Antigravity search result cannot be invoked")
}

unsafe fn invoke_search(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    hwnd: HWND,
    id: &str,
) -> Result<()> {
    let expected_title = super::conversation_title(id);
    if search_box(ui, root).is_none() {
        let opened_via_button = named_element(
            ui,
            root,
            UIA_ButtonControlTypeId,
            &["Search Conversations", "搜索会话", "搜尋對話"],
        )
        .ok()
        .flatten()
        .is_some_and(|button| invoke(&button).is_ok());
        if !opened_via_button {
            search_shortcut(hwnd)?;
        }
    }
    let result = (|| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(2);
        let (box_el, search) = loop {
            if let Some(pair) = search_box(ui, root) {
                break pair;
            }
            if Instant::now() >= until {
                bail!("Antigravity conversation search did not open");
            }
            thread::sleep(Duration::from_millis(60));
        };
        ensure!(
            GetForegroundWindow() == hwnd,
            "Antigravity Desktop lost focus"
        );
        let (_, initial_candidates) = search_result_items(ui, &box_el, root)?;
        let initial_snapshot: Vec<String> = initial_candidates
            .into_iter()
            .map(|candidate| candidate.name)
            .collect();
        search.SetValue(&BSTR::from(id))?;
        let started = Instant::now();
        let until = started + Duration::from_secs(3);
        while Instant::now() < until {
            ensure!(
                GetForegroundWindow() == hwnd,
                "Antigravity Desktop lost focus"
            );
            let current_value = search.CurrentValue().map(|v| v.to_string()).unwrap_or_default();
            if current_value == id {
                let (items, candidates) = search_result_items(ui, &box_el, root)?;
                match pick_search_result(
                    &candidates,
                    id,
                    expected_title.as_deref(),
                    &initial_snapshot,
                    started.elapsed(),
                ) {
                    SearchPick::Exact(index) => {
                        return activate_search_item(&items[index], hwnd);
                    }
                    SearchPick::Ambiguous => {
                        bail!("Antigravity search returned an ambiguous conversation ID");
                    }
                    SearchPick::Pending => {}
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
        bail!("Antigravity Desktop search did not return the exact conversation ID")
    })();
    if result.is_err() {
        dismiss_search(ui, root, hwnd);
    }
    result
}

unsafe fn wait_current(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    id: &str,
    timeout: Duration,
) -> bool {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        if current(ui, root, id) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

unsafe fn navigate(ui: &IUIAutomation, hwnd: HWND, id: &str, use_sidebar: bool) -> Result<()> {
    ensure!(
        focus(hwnd),
        "Could not bring Antigravity Desktop to the foreground"
    );
    let root = ui.ElementFromHandle(hwnd)?;
    if current(ui, &root, id) {
        return Ok(());
    }
    let link = if use_sidebar {
        sidebar_link(ui, &root, id)?
    } else {
        None
    };
    let mut navigated = false;
    if let Some((link, offscreen)) = link {
        if offscreen {
            if let Ok(scroll) = link.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                let _ = scroll.ScrollIntoView();
            }
        }
        if invoke(&link).is_ok() {
            let wait = if offscreen {
                Duration::from_millis(1500)
            } else {
                Duration::from_secs(5)
            };
            if wait_current(ui, &root, id, wait) {
                navigated = true;
            } else if !offscreen {
                dismiss_search(ui, &root, hwnd);
                bail!("Antigravity Desktop did not confirm that it opened the selected conversation");
            }
        } else if !offscreen {
            dismiss_search(ui, &root, hwnd);
            bail!("Could not invoke the selected Antigravity sidebar conversation");
        }
    }
    if !navigated {
        let search_result = invoke_search(ui, &root, hwnd, id);
        if let Err(error) = search_result {
            dismiss_search(ui, &root, hwnd);
            return Err(error);
        }
        if !wait_current(ui, &root, id, Duration::from_secs(5)) {
            dismiss_search(ui, &root, hwnd);
            bail!("Antigravity Desktop did not confirm that it opened the selected conversation");
        }
    }
    dismiss_search(ui, &root, hwnd);
    Ok(())
}

pub fn open(id: &str, target: Option<(String, super::SearchHit)>, opened: impl FnOnce()) -> Result<()> {
    with_desktop(id, |ui, hwnd| unsafe {
        navigate(ui, hwnd, id, true)?;
        opened();
        if let Some((query, hit)) = target {
            // A missing index or a new desktop layout must not fail the chat open.
            let _ = super::reveal::show(ui, hwnd, id, &query, &hit, || GetForegroundWindow() == hwnd);
        }
        Ok(())
    })
}

#[cfg(test)]
fn open_impl(id: &str, use_sidebar: bool) -> Result<()> {
    with_desktop(id, |ui, hwnd| unsafe { navigate(ui, hwnd, id, use_sidebar) })
}

fn with_desktop<T>(
    id: &str,
    action: impl FnOnce(&IUIAutomation, HWND) -> Result<T>,
) -> Result<T> {
    ensure!(super::valid_id(id), "Invalid Antigravity conversation ID");
    let exe = super::executable().context("Antigravity Desktop is not installed")?;
    let initial = matching_windows(&exe);
    if initial.is_empty() {
        Command::new(&exe)
            .spawn()
            .context("Could not start Antigravity Desktop")?;
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = (|| {
            let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let until = Instant::now() + Duration::from_secs(18);
            let hwnd = loop {
                if let Some(&hwnd) = matching_windows(&exe).first() {
                    if ui.ElementFromHandle(hwnd).is_ok_and(|root| {
                        elements(&ui, &root, UIA_DocumentControlTypeId).is_ok_and(|mut docs| {
                            docs.any(|doc| current_route(&doc)
                                .is_ok_and(|url| desktop_route(&url.to_string()).is_some()))
                        })
                    }) {
                        break hwnd;
                    }
                }
                if Instant::now() >= until {
                    bail!("Antigravity Desktop window did not become ready");
                }
                thread::sleep(Duration::from_millis(200));
            };
            action(&ui, hwnd)
        })();
        CoUninitialize();
        result
    }
}

unsafe fn named_element(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    kind: UIA_CONTROLTYPE_ID,
    names: &[&str],
) -> Result<Option<IUIAutomationElement>> {
    let mut matches = elements(ui, root, kind)?.filter(|element| {
        element.CurrentIsOffscreen().is_ok_and(|offscreen| !offscreen.as_bool())
            && element.CurrentName().is_ok_and(|name| names.contains(&name.to_string().as_str()))
    });
    let result = matches.next();
    ensure!(matches.next().is_none(), "Antigravity returned multiple controls for {}", names[0]);
    Ok(result)
}

unsafe fn sidebar_link(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    id: &str,
) -> Result<Option<(IUIAutomationElement, bool)>> {
    let walker = ui.RawViewWalker().ok();
    let mut best: Option<((bool, bool), IUIAutomationElement, bool)> = None;
    for link in elements(ui, root, UIA_HyperlinkControlTypeId)? {
        if !url_matches(&link, id) {
            continue;
        }
        let offscreen = link
            .CurrentIsOffscreen()
            .map(|flag| flag.as_bool())
            .unwrap_or(true);
        let in_sidebar_row = walker
            .as_ref()
            .and_then(|w| w.GetParentElement(&link).ok())
            .and_then(|parent| parent.CurrentClassName().ok())
            .is_some_and(|class| class.to_string().contains("agy-sidebar-row"));
        let rank = (in_sidebar_row, !offscreen);
        if rank == (true, true) {
            return Ok(Some((link, false)));
        }
        if best.as_ref().is_none_or(|(best_rank, _, _)| rank > *best_rank) {
            best = Some((rank, link, offscreen));
        }
    }
    Ok(best.map(|(_, link, offscreen)| (link, offscreen)))
}

pub(crate) fn accessible_title_matches(displayed: &str, title: &str) -> bool {
    displayed.split_whitespace().eq(title.split_whitespace())
}

unsafe fn confirmed_title(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    id: &str,
    expected: &str,
) -> Result<bool> {
    if let Some((link, _)) = sidebar_link(ui, root, id)? {
        return Ok(accessible_title_matches(&link.CurrentName()?.to_string(), expected));
    }
    Ok(elements(ui, root, UIA_DocumentControlTypeId)?.any(|doc| {
        url_matches(&doc, id) && doc.CurrentName().is_ok_and(|name| {
            let name = name.to_string();
            let name = name.strip_suffix(" - Antigravity").unwrap_or(&name);
            accessible_title_matches(name, expected)
                || name.rsplit_once(" - ").is_some_and(|(title, _)| accessible_title_matches(title, expected))
        })
    }))
}

unsafe fn wait_named(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    hwnd: HWND,
    kind: UIA_CONTROLTYPE_ID,
    names: &[&str],
) -> Result<IUIAutomationElement> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        ensure!(GetForegroundWindow() == hwnd, "Antigravity Desktop lost focus");
        if let Some(element) = named_element(ui, root, kind, names)? {
            return Ok(element);
        }
        ensure!(Instant::now() < until, "Antigravity did not show {}", names[0]);
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) unsafe fn invoke(element: &IUIAutomationElement) -> Result<()> {
    element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?.Invoke()?;
    Ok(())
}

pub fn set_title_icon(id: &str, icon: &str, catalog: &crate::data::Catalog) -> Result<()> {
    with_desktop(id, |ui, hwnd| unsafe {
        ensure!(focus(hwnd), "Could not bring Antigravity Desktop to the foreground");
        let root = ui.ElementFromHandle(hwnd)?;
        let link = sidebar_link(ui, &root, id)?;
        let mut inline_target = None;
        if let Some((link, offscreen)) = link {
            if offscreen {
                if let Ok(scroll) = link.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                    let _ = scroll.ScrollIntoView();
                }
                let until = Instant::now() + Duration::from_millis(400);
                while Instant::now() < until {
                    if link.CurrentIsOffscreen().is_ok_and(|flag| !flag.as_bool()) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
            if link.CurrentIsOffscreen().is_ok_and(|flag| !flag.as_bool()) {
                let row = ui.RawViewWalker()?.GetParentElement(&link)?;
                if let Some(more) = named_element(ui, &row, UIA_ButtonControlTypeId, &["More options", "更多选项", "更多選項"])? {
                    inline_target = Some((link, row, more));
                }
            }
        }
        let (edit, inline_title) = if let Some((link, row, more)) = inline_target {
            let title = link.CurrentName()?.to_string();
            if catalog.rename(&title, icon) == title {
                return Ok(());
            }
            ensure!(GetForegroundWindow() == hwnd, "Antigravity Desktop lost focus");
            let menu = more.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )?;
            menu.Expand()?;
            let rename = wait_named(ui, &root, hwnd, UIA_MenuItemControlTypeId, &["Rename", "重命名", "重新命名"]);
            match rename.and_then(|item| invoke(&item)) {
                Ok(()) => {}
                Err(error) => {
                    let _ = menu.Collapse();
                    return Err(error);
                }
            }
            let edit = wait_named(ui, &row, hwnd, UIA_EditControlTypeId, &["Edit title", "编辑标题", "編輯標題"])?;
            (edit, Some(title))
        } else {
            navigate(ui, hwnd, id, false)?;
            ensure!(current(ui, &root, id), "Antigravity did not open the selected conversation");
            desktop_keys(hwnd, &[VK_CONTROL, VK_SHIFT, VK_P])?;
            let command = wait_named(ui, &root, hwnd, UIA_ListItemControlTypeId,
                &["Rename This Conversation", "重命名此会话", "重新命名此對話"])?;
            ensure!(current(ui, &root, id), "Antigravity changed conversations");
            invoke(&command)?;
            let edit = wait_named(ui, &root, hwnd, UIA_EditControlTypeId,
                &["Conversation name", "会话名称", "對話名稱"])?;
            (edit, None)
        };
        ensure!(GetForegroundWindow() == hwnd && edit.CurrentHasKeyboardFocus()?.as_bool(),
            "The Antigravity title editor lost focus");
        let value = edit.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)?;
        let title = value.CurrentValue()?.to_string();
        let matches = match inline_title {
            Some(ref expected) => accessible_title_matches(expected, &title),
            None => confirmed_title(ui, &root, id, &title)?,
        };
        let renamed = catalog.rename(&title, icon);
        if !matches || renamed.is_empty() || renamed == title {
            desktop_keys(hwnd, &[VK_ESCAPE])?;
            ensure!(matches, "Antigravity title editor does not match the selected conversation");
            ensure!(!renamed.is_empty(), "Antigravity requires a conversation title");
            return Ok(());
        }
        value.SetValue(&BSTR::from(renamed.as_str()))?;
        ensure!(edit.CurrentHasKeyboardFocus()?.as_bool(), "The Antigravity title editor lost focus");
        desktop_keys(hwnd, &[VK_RETURN])?;
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if confirmed_title(ui, &root, id, &renamed)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("Antigravity did not confirm the updated title")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titlebar_stays_docked_while_document_is_loading() {
        let [left, top, right, bottom] = desktop_titlebar_slot(1833, vec![], None);
        assert!(left >= 320 && right <= 1833 - 140);
        assert!(left <= 600 && right >= 1233);
        assert!(top >= 0 && bottom <= 36 && bottom - top >= 34);
    }

    #[test]
    fn titlebar_keeps_the_app_menus_and_caption_buttons_outside_the_slot() {
        let menus = vec![[19, 3, 104, 27], [105, 3, 193, 27], [194, 3, 242, 27], [243, 3, 311, 27]];
        let caption = Some([1488, 1, 1625, 30]);
        assert_eq!(desktop_titlebar_slot(1633, menus, caption), [319, 1, 1480, 36]);
        assert_eq!(desktop_route("https://127.0.0.1:9253/?pane=chats"), Some(""));
        assert_eq!(desktop_route("https://jlcpcb.com/pcb-impedance-calculator"), None);
    }

    #[test]
    fn model_is_read_from_the_composer_picker() {
        assert_eq!(model_from_picker("Select model, current: Orchestrator (Neon)"), Some(("Orchestrator (Neon)", None)));
        assert_eq!(model_from_picker("Select model, current: Gemini Flash"), Some(("Gemini Flash", None)));
        assert_eq!(model_from_picker("Select model, current: "), None);
        assert_eq!(model_from_picker("gemini-flash-worker-agy"), None);
        for (model, expected) in [
            ("Orchestrator Gemini 4 Neon High", "G4-Neo H(O)"),
            ("Gemini 4 Neon High", "G4-Neo H"),
            ("Orchestrator Gemini 4 Neon Extra High", "G4-Neo XH(O)"),
            ("Gemini 4 Neon Extra High", "G4-Neo XH"),
            ("Orchestrator (Neon)", "G4-Neo(O)"),
            ("Orchestrator Gemini 4 Argon (Medium)", "G4-Arg M(O)"),
            ("gemini-pro-orchestrator-neon", "G4-Neo(O)"),
            ("gemini-4-neon-high", "G4-Neo H"),
            ("Gemini 4 Hydrogen", "G4-Hyd"),
            ("gemini-4-hydrogen-xhigh", "G4-Hyd XH"),
            ("Gemini 4 Carbon", "G4-Car"),
            ("Gemini Flash", "Gemini Flash"),
            ("Orchestrator Gemini 4 Neon High. Applies to /btw and messages sent after this turn", "G4-Neo H(O)"),
            ("Gemini 4 Neon High. Applies to /btw and messages sent after this turn", "G4-Neo H"),
            ("Claude Sonnet 4.5. Applies to messages sent after this turn", "Claude Sonnet 4.5"),
        ] {
            let picker = format!("Select model, current: {model}");
            let (selected_model, _) = model_from_picker(&picker).unwrap();
            assert_eq!(super::super::short_model_label(selected_model), expected);
        }
        let model = "Select model, current: Gemini 4 Neon High";
        let note = super::super::NEXT_TURN_MODEL_HINT;
        let names = [model.into(), format!("{model}. {note}")];
        assert_eq!(unique_picker_selection(names.into_iter()).unwrap().effect_hint.as_deref(), Some(note));
    }

    #[test]
    #[ignore = "Reads the picker label from an already running Antigravity conversation"]
    fn live_model_picker() -> Result<()> {
        let exe = super::super::executable().context("Antigravity app is unavailable")?;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let result = (|| -> Result<()> {
                let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let (condition, cache) = model_picker_query(&ui)?;
                let docs = CachedElements::new(&ui, &[UIA_DocumentControlTypeId],
                    &[UIA_IsOffscreenPropertyId, UIA_NamePropertyId, UIA_ValueValuePropertyId])?;
                for hwnd in matching_windows(&exe) {
                    if let Ok(root) = ui.ElementFromHandle(hwnd) {
                        if let Some(model) = selected_model(&root, &condition, &cache)? {
                            let visible_route = docs.find(&root)?.filter(|doc| {
                                doc.CachedIsOffscreen().is_ok_and(|flag| !flag.as_bool())
                            }).filter_map(|doc| cached_document_route(&doc))
                                .find(|route| conversation_id(route).is_some())
                                .context("Cached Antigravity conversation route unavailable")?;
                            ensure!(current(&ui, &root, conversation_id(&visible_route).unwrap()),
                                "Cached and live Antigravity routes differ");
                            println!("Verified Antigravity model picker: {} (has effect hint: {})",
                                model.name, model.effect_hint.is_some());
                            return Ok(());
                        }
                    }
                }
                bail!("No visible Antigravity model picker");
            })();
            CoUninitialize();
            result
        }
    }

    #[test]
    #[ignore = "Verifies the actual observer against a visible Antigravity conversation without switching it"]
    fn live_window_observer() -> Result<()> {
        use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
        let exe = super::super::executable().context("Antigravity app is unavailable")?;
        let expected = unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let result = (|| -> Result<_> {
                let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                for hwnd in matching_windows(&exe) {
                    if let Ok(root) = ui.ElementFromHandle(hwnd) {
                        if let Some(chat) = direct_chat(&ui, &root)? {
                            return Ok((hwnd.0 as isize, chat.id));
                        }
                    }
                }
                bail!("No visible Antigravity conversation to verify");
            })();
            CoUninitialize();
            result?
        };
        let state = Arc::new(Mutex::new(crate::Shared { antigravity_enabled: true, ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let observer = start_desktop(&state, &stop).context("Observer could not start")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut observed = None;
        while Instant::now() < deadline {
            observed = state.lock().unwrap().antigravity_windows.iter()
                .find(|window| window.hwnd == expected.0).cloned();
            if observed.as_ref().is_some_and(|window| window.conversation.as_ref() == Some(&expected.1)
                && window.slot.is_some()) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        stop.store(true, Ordering::Relaxed);
        ensure!(observer.join().is_ok(), "Observer thread failed");
        let observed = observed.context("Observer did not publish the Antigravity window")?;
        ensure!(observed.conversation.as_ref() == Some(&expected.1) && !observed.label.is_empty(),
            "Observer did not follow the visible conversation: {}", observed.observer_error);
        let slot = observed.slot.context("Observer did not measure the Antigravity title bar")?;
        println!("Verified live Antigravity tracking via {} with title bar slot {slot:?}",
            observed.route_source.unwrap_or("unknown"));
        Ok(())
    }

    #[test]
    fn requires_exact_desktop_conversation_url() {
        let id = "d4c72595-09df-402a-bf55-38b1bb7e1361";
        assert!(conversation_url(&format!("http://127.0.0.1:7000/c/{id}#chat"), id));
        for invalid in ["127.0.0.1:0", "127.0.0.1:65536", "127.0.0.1:7000@other.example",
                        "127.0.0.1.other.example:7000", "127.0.0.1:+7000", "other.example:7000"] {
            assert!(!conversation_url(&format!("http://{invalid}/c/{id}"), id));
        }
        assert!(conversation_url(
            &format!("https://127.0.0.1:9236/c/{id}?x=1"),
            id
        ));
        assert!(!conversation_url(
            &format!("https://127.0.0.1:9236/c/{id}/other"),
            id
        ));
        assert!(!conversation_url(
            &format!("https://other.example/c/{id}"),
            id
        ));
    }

    #[test]
    #[ignore = "Opens an existing conversation in the running Antigravity desktop"]
    fn open_desktop_smoke() {
        let id = std::env::var("SESSION_BAR_ANTIGRAVITY_SMOKE_ID").unwrap();
        open_impl(
            &id,
            std::env::var_os("SESSION_BAR_ANTIGRAVITY_SMOKE_SEARCH").is_none(),
        )
        .unwrap();
    }

    #[test]
    fn accessible_names_can_collapse_spaces_in_the_editor_title() {
        assert!(accessible_title_matches("LED 状态 开始", "LED  状态 开始"));
        assert!(!accessible_title_matches("LED 状态", "LED 状态 开始"));
    }

    #[test]
    fn search_item_matches_title_with_suffix_and_truncation() {
        assert!(search_item_matches_title(
            "🏋🏼‍♂️ X21 FH8333 ISP IR now",
            "🏋🏼‍♂️ X21 FH8333"
        ));
        assert!(search_item_matches_title(
            "🏋🏼‍♂️ X21  FH8333  ISP IR   2h",
            "🏋🏼‍♂️ X21 FH8333"
        ));
        assert!(search_item_matches_title("PCIE 控制器优化", "PCIE 控制器优化"));
        assert!(search_item_matches_title("PCIE 控制器优化项目… DEG60_SOM 1d", "PCIE 控制器优化项目完整标题"));
        assert!(search_item_matches_title("PCIE 控制器优化项目... 1d", "PCIE 控制器优化项目完整标题"));
        assert!(!search_item_matches_title("X21 FH83330 ISP IR now", "X21 FH8333"));
        assert!(!search_item_matches_title("Other chat now", "🏋🏼‍♂️ X21 FH8333"));
        assert!(!search_item_matches_title("PC…", "PCIE 控制器优化"));
    }

    #[test]
    fn pick_search_result_handles_id_and_v243_title_filtering() {
        let id = "bd93d1d9-73ce-431c-93f8-b04a55cf25f9";
        let item = |name: &str, value: &str, auto_id: &str| SearchCandidate {
            name: name.into(),
            value: value.into(),
            automation_id: auto_id.into(),
            help_text: String::new(),
        };

        // Pass 1: exact UUID match in name, automation_id, or value wins immediately.
        let with_id = vec![
            item("Recent chat", "", ""),
            item(&format!("Target {id}"), "", ""),
        ];
        assert_eq!(
            pick_search_result(&with_id, id, None, &["Recent chat".into()], Duration::from_millis(20)),
            SearchPick::Exact(1)
        );
        let with_auto_id = vec![item("Target now", "", id)];
        assert_eq!(
            pick_search_result(&with_auto_id, id, None, &["Target now".into()], Duration::from_millis(20)),
            SearchPick::Exact(0)
        );
        let with_value = vec![item("Target now", &format!("http://127.0.0.1:3210/c/{id}"), "")];
        assert_eq!(
            pick_search_result(&with_value, id, None, &["Target now".into()], Duration::from_millis(20)),
            SearchPick::Exact(0)
        );

        // Pass 1: ambiguous UUID match fails loudly.
        let dup_id = vec![
            item(&format!("One {id}"), "", ""),
            item(&format!("Two {id}"), "", ""),
        ];
        assert_eq!(
            pick_search_result(&dup_id, id, None, &[], Duration::from_millis(50)),
            SearchPick::Ambiguous
        );

        // Pass 2: unchanged initial list before filter delay must wait (never mis-click #1 recent chat).
        let initial_list = vec![
            item("Recent chat 1 now", "", "base-ui-:r1:-0"),
            item("Recent chat 2 1h", "", "base-ui-:r1:-1"),
        ];
        let initial_names = vec!["Recent chat 1 now".into(), "Recent chat 2 1h".into()];
        assert_eq!(
            pick_search_result(&initial_list, id, Some("🏋🏼‍♂️ X21 FH8333"), &initial_names, Duration::from_millis(80)),
            SearchPick::Pending
        );

        // Pass 2: Antigravity 2.43 single filtered row without UUID matching title.
        let single_v243 = vec![item("🏋🏼‍♂️ X21 FH8333 ISP IR now", "", "base-ui-:r21bc:-0")];
        assert_eq!(
            pick_search_result(&single_v243, id, Some("🏋🏼‍♂️ X21 FH8333"), &initial_names, Duration::from_millis(80)),
            SearchPick::Exact(0)
        );

        // Pass 2: multi-row match disambiguated by expected_title.
        let multi = vec![
            item("Other chat referencing uuid 1h", "", "base-ui-:r2:-0"),
            item("🏋🏼‍♂️ X21 FH8333 ISP IR now", "", "base-ui-:r2:-1"),
        ];
        assert_eq!(
            pick_search_result(&multi, id, Some("🏋🏼‍♂️ X21 FH8333"), &initial_names, Duration::from_millis(120)),
            SearchPick::Exact(1)
        );

        // Pass 2: single filtered row with stale or missing DB title resolves after settle delay.
        let single_stale = vec![item("Renamed X21 ISP IR now", "", "base-ui-:r21bc:-0")];
        assert_eq!(
            pick_search_result(&single_stale, id, Some("Old Title"), &initial_names, Duration::from_millis(150)),
            SearchPick::Exact(0)
        );
        assert_eq!(
            pick_search_result(&single_stale, id, None, &["Renamed X21 ISP IR now".into()], Duration::from_millis(200)),
            SearchPick::Pending
        );
        assert_eq!(
            pick_search_result(&single_stale, id, None, &["Renamed X21 ISP IR now".into()], Duration::from_millis(450)),
            SearchPick::Exact(0)
        );
    }

    #[test]
    #[ignore = "Applies an existing local icon to an explicitly selected native conversation"]
    fn sync_existing_desktop_icon() -> Result<()> {
        let id = std::env::var("SESSION_BAR_ANTIGRAVITY_SMOKE_ID")?;
        let paths = crate::Paths::discover()?;
        let key = format!("{}{id}", super::super::PREFIX);
        let mut tags = crate::tags::Custom::load(&paths);
        let icon = tags.antigravity_icons.get(&key).context("No saved icon for the test conversation")?;
        set_title_icon(&id, icon, &crate::data::Catalog::load(&paths)?)?;
        tags.antigravity_icons.remove(&key);
        tags.save(&paths)?;
        Ok(())
    }
}
