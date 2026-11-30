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
    let (host, path) = value.strip_prefix("https://127.0.0.1:")?.split_once('/')?;
    host.parse::<u16>().ok()?;
    path.split(['?', '#']).next()
}

fn conversation_id(value: &str) -> Option<&str> {
    desktop_route(value)?.strip_prefix("c/").filter(|id| super::valid_id(id))
}

fn desktop_titlebar_slot(width: i32, mut controls: Vec<[i32; 4]>, caption: Option<[i32; 4]>) -> [i32; 4] {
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
    let Some((shell, _, _)) = shell else { return Ok(None); };
    let width = relative(RECT { left: host[0], top: host[1], right: host[2], bottom: host[3] })[2];
    let caption_class = VARIANT::from("WinCaptionButtonContainer");
    let caption = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &caption_class)
        .and_then(|condition| root.FindFirst(TreeScope_Descendants, &condition)).ok()
        .and_then(|element| element.CurrentBoundingRectangle().ok()).map(relative)
        .filter(|r| r[0] >= width / 2 && r[0] < r[2] && r[2] <= width && r[3] > 2 && r[1] < 34);
    let condition = ui.CreateTrueCondition()?;
    let mut children = vec![(shell, 0)];
    let mut controls = Vec::new();
    let title_roles = [UIA_ButtonControlTypeId, UIA_HyperlinkControlTypeId, UIA_MenuItemControlTypeId,
        UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TextControlTypeId];
    // Embedded sites are separate UIA documents and can report content at y=0.
    for _ in 0..160 {
        let Some((element, depth)) = children.pop() else { break; };
        let (Ok(rect), Ok(kind)) = (element.CurrentBoundingRectangle(), element.CurrentControlType())
            else { continue; };
        let r = relative(rect);
        if r[3] <= 0 || r[1] >= 34 || (depth > 0 && kind == UIA_DocumentControlTypeId) {
            continue;
        }
        if title_roles.contains(&kind)
            && r[2] > r[0] && r[3] <= 34
            && element.CurrentIsOffscreen().is_ok_and(|offscreen| !offscreen.as_bool())
        {
            controls.push(r);
        }
        if depth < 22 {
            if let Ok(items) = element.FindAll(TreeScope_Children, &condition) {
                children.extend((0..items.Length()?.min(160)).rev()
                    .filter_map(|i| items.GetElement(i).ok().map(|item| (item, depth + 1))));
            }
        }
    }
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
                            if refresh_slot {
                                let geometry = geometry.unwrap();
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

unsafe fn url_matches(element: &IUIAutomationElement, id: &str) -> bool {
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

unsafe fn search_box(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Option<IUIAutomationValuePattern> {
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
            element.GetCurrentPatternAs(UIA_ValuePatternId).ok()
        });
    let search = candidates.next()?;
    candidates.next().is_none().then_some(search)
}

unsafe fn invoke_search(
    ui: &IUIAutomation,
    root: &IUIAutomationElement,
    hwnd: HWND,
    id: &str,
) -> Result<()> {
    if search_box(ui, root).is_none() {
        search_shortcut(hwnd)?;
    }
    let until = Instant::now() + Duration::from_secs(2);
    let search = loop {
        if let Some(search) = search_box(ui, root) {
            break search;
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
    search.SetValue(&BSTR::from(id))?;
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        ensure!(
            GetForegroundWindow() == hwnd,
            "Antigravity Desktop lost focus"
        );
        let mut matches = elements(ui, root, UIA_ListItemControlTypeId)?.filter(|item| {
            item.CurrentName()
                .is_ok_and(|name| name.to_string().split_whitespace().any(|word| word == id))
                && item
                    .CurrentClassName()
                    .is_ok_and(|name| name.to_string().contains("data-[highlighted]"))
        });
        if let Some(item) = matches.next() {
            ensure!(
                matches.next().is_none(),
                "Antigravity search returned an ambiguous conversation ID"
            );
            let invoke: IUIAutomationInvokePattern =
                item.GetCurrentPatternAs(UIA_InvokePatternId)?;
            invoke.Invoke()?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("Antigravity Desktop search did not return the exact conversation ID")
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
    if let Some(link) = link {
        let invoke: IUIAutomationInvokePattern = link.GetCurrentPatternAs(UIA_InvokePatternId)?;
        invoke.Invoke()?;
    } else {
        invoke_search(ui, &root, hwnd, id)?;
    }
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if current(ui, &root, id) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(125));
    }
    bail!("Antigravity Desktop did not confirm that it opened the selected conversation")
}

pub fn open(id: &str) -> Result<()> {
    open_impl(id, true)
}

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
                            docs.any(|doc| {
                                doc.GetCurrentPatternAs::<IUIAutomationValuePattern>(
                                    UIA_ValuePatternId,
                                )
                                .and_then(|p| p.CurrentValue())
                                .is_ok_and(|url| url.to_string().starts_with("https://127.0.0.1:"))
                            })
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
) -> Result<Option<IUIAutomationElement>> {
    Ok(elements(ui, root, UIA_HyperlinkControlTypeId)?.find(|link| url_matches(link, id)
        && link.CurrentIsOffscreen().is_ok_and(|offscreen| !offscreen.as_bool())))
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
    if let Some(link) = sidebar_link(ui, root, id)? {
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
        let (edit, inline_title) = if let Some(link) = link {
            let title = link.CurrentName()?.to_string();
            if catalog.rename(&title, icon) == title {
                return Ok(());
            }
            let row = ui.RawViewWalker()?.GetParentElement(&link)?;
            let more = named_element(ui, &row, UIA_ButtonControlTypeId, &["More options", "更多选项", "更多選項"])?
                .context("The selected conversation has no Antigravity menu")?;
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
