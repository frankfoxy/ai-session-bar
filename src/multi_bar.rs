impl App {
    fn antigravity_at(live: &crate::Shared, host: isize) -> Option<&crate::antigravity::Desktop> {
        if host == 0 || !live.antigravity_enabled {
            return None;
        }
        live.antigravity_windows
            .iter()
            .find(|window| window.hwnd == host)
            .or_else(|| {
                (live.antigravity_desktop.hwnd == host).then_some(&live.antigravity_desktop)
            })
    }

    fn provider_at(live: &crate::Shared, host: isize) -> Provider {
        if live.claude_enabled
            && live
                .claude
                .desktops
                .iter()
                .any(|desktop| desktop.hwnd == host)
        {
            Provider::Claude
        } else if Self::antigravity_at(live, host).is_some() {
            Provider::Antigravity
        } else {
            Provider::Codex
        }
    }

    fn bar_host(&self, window: HWND) -> Option<isize> {
        if window == self.bar {
            return Some(self.docked_host);
        }
        self.docked_bars
            .iter()
            .find_map(|(&host, (bar, _))| (*bar == window).then_some(host))
    }

    fn anchor(&self) -> HWND {
        if self.popup_anchor.is_invalid() || !unsafe { IsWindow(self.popup_anchor).as_bool() } {
            self.primary_bar()
        } else {
            self.popup_anchor
        }
    }

    fn primary_bar(&self) -> HWND {
        self.docked_bars.get(&self.docked_host).map(|(window, _)| *window)
            .filter(|window| unsafe { IsWindow(*window).as_bool() })
            .unwrap_or(self.bar)
    }

    fn context_host(&self) -> isize {
        self.bar_context
            .get()
            .or_else(|| self.bar_host(self.anchor()))
            .unwrap_or(self.docked_host)
    }

    fn click_areas(&self, window: HWND) -> &[Area] {
        if window == self.bar {
            return &self.hits;
        }
        self.bar_host(window)
            .and_then(|host| self.docked_bars.get(&host))
            .map_or(&self.popup_hits, |(_, areas)| areas)
    }

    unsafe fn bar_area_at(&self, mut point: POINT, matches: impl Fn(&Hit) -> bool) -> Option<(HWND, D2D_RECT_F)> {
        let window = WindowFromPoint(point);
        self.bar_host(window)?;
        if !ScreenToClient(window, &mut point).as_bool() {
            return None;
        }
        let scale = GetDpiForWindow(window).max(96) as f32 / 96.;
        let area = self.click_areas(window).iter().find(|area| {
            matches(&area.hit) && area.contains(point.x as f32 / scale, point.y as f32 / scale)
        })?;
        Some((window, area.r))
    }

    unsafe fn select_popup_anchor(&mut self, window: HWND) {
        if self.popup_anchor == window {
            return;
        }
        if self.anchor() != window && self.popup_kind.is_some() {
            self.close_popup();
        }
        self.popup_anchor = window;
        self.dpi = GetDpiForWindow(window).max(96) as f32 / 96.;
        // Shared panels stay with the independent controller so closing any
        // external host cannot destroy the panels for all the other hosts.
    }

    unsafe fn anchor_at_foreground(&mut self) {
        let fg = GetAncestor(GetForegroundWindow(), GA_ROOT);
        let host = fg.0 as isize;
        if let Some((window, _)) = self.docked_bars.get(&host) {
            self.select_popup_anchor(*window);
        } else if host == self.docked_host || fg == self.bar || self.popup_kind.is_none() {
            self.select_popup_anchor(self.primary_bar());
        }
    }

    unsafe fn measure_at(&mut self, host: isize, live: &crate::Shared) -> i32 {
        let now = Instant::now();
        if !self.testing {
            if let Some(&(_, width)) = self.bar_widths.get(&host).filter(|(until, _)| now < *until) {
                return width;
            }
        }
        let previous = self.bar_context.replace(Some(host));
        let width = self.measure_bar_with(live);
        self.bar_context.set(previous);
        self.bar_widths.insert(host, (now + std::time::Duration::from_millis(400), width));
        width
    }

    unsafe fn place_docked_bar(
        &mut self,
        window: HWND,
        host: isize,
        bounds: [i32; 4],
        live: &crate::Shared,
    ) {
        let hwnd = HWND(host as *mut _);
        let dpi = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
        let natural_width = self.measure_at(host, live);
        let scaled = |v: i32| (v as f32 * dpi).round() as i32;
        let offset = self.satellite_offsets.get(&host).copied();
        let (slot, offset) = if let Some(desktop) = Self::antigravity_at(live, host) {
            (
                desktop.slot.unwrap_or([0; 4]),
                offset.or_else(|| {
                    (live.antigravity_desktop.hwnd == host)
                        .then_some(self.ag_host_offset)
                        .flatten()
                }),
            )
        } else if host == live.host {
            (
                live.slot.filter(|_| live.slot_host == host)
                    .or_else(|| live.codex_windows.iter().find(|desktop| desktop.hwnd == host)
                        .and_then(|desktop| desktop.slot))
                    .unwrap_or_else(|| host::titlebar_slot(((bounds[2] - bounds[0]) as f32 / dpi) as i32, &[])),
                self.settings.host_offset,
            )
        } else if let Some(desktop) = live
            .claude
            .desktops
            .iter()
            .find(|desktop| desktop.hwnd == host)
        {
            (desktop.slot.unwrap_or([0; 4]), offset)
        } else if let Some(desktop) = live
            .codex_windows
            .iter()
            .find(|desktop| desktop.hwnd == host)
        {
            (desktop.slot.unwrap_or([0; 4]), offset)
        } else {
            (
                host::titlebar_slot(((bounds[2] - bounds[0]) as f32 / dpi) as i32, &[]),
                offset,
            )
        };
        let claude = Self::provider_at(live, host) == Provider::Claude;
        let host_width = ((bounds[2]-bounds[0]) as f32/dpi).floor() as i32;
        let slot_width = (slot[2]-slot[0]).min(host_width);
        if claude && host_width < 28 {
            if IsWindowVisible(window).as_bool() { let _ = ShowWindow(window, SW_HIDE); }
            return;
        }
        let below_header = claude && slot_width < 28;
        let width = if below_header {
            natural_width.min(190).min((host_width - 24).max(28))
        } else if claude {
            natural_width.min(slot_width)
        } else {
            natural_width
        };
        let (w,h) = (scaled(width), scaled(self.height));
        let in_slot = (bounds[0] + scaled(slot[0]+slot[2])/2-w/2,
            bounds[1] + scaled(slot[1]+slot[3])/2-h/2);
        let fallback = if below_header {
            ((bounds[2]-scaled(12)-w).max(bounds[0]), bounds[1]+scaled(48))
        } else if claude {
            in_slot
        } else {
            ((bounds[0]+bounds[2]-w)/2,bounds[1]+scaled(64))
        };
        let (mut x, mut y) = if let Some([x, y]) = offset {
            (bounds[0] + scaled(x), bounds[1] + scaled(y))
        } else if scaled(slot[2] - slot[0]) >= w {
            in_slot
        } else {
            fallback
        };
        let in_header =
            x < bounds[2] && x + w > bounds[0] && y < bounds[1] + scaled(44) && y + h > bounds[1];
        let safe = x >= bounds[0] + scaled(slot[0])
            && x + w <= bounds[0] + scaled(slot[2])
            && y >= bounds[1] + scaled(slot[1])
            && y + h <= bounds[1] + scaled(slot[3]);
        if (in_header || claude) && !safe {
            (x, y) = fallback;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            x = x.clamp(
                info.rcWork.left,
                (info.rcWork.right - w).max(info.rcWork.left),
            );
            y = y.clamp(
                info.rcWork.top,
                (info.rcWork.bottom - h).max(info.rcWork.top),
            );
        }
        if !self.drag.is_some_and(|(dragging, _, _)| dragging == window) {
            let before = host::bounds(window.0 as isize);
            if before != Some([x, y, x + w, y + h]) {
                let _ = SetWindowPos(window, HWND_TOP, x, y, w, h,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER);
                if before.is_none_or(|r| (r[2]-r[0], r[3]-r[1]) != (w,h)) {
                    Self::round_window(window, w, h, scaled(14));
                }
            }
        }
        if !IsWindowVisible(window).as_bool() {
            place_above_host(window, hwnd);
            let _ = SetWindowPos(window, HWND_TOP, 0, 0, 0, 0, SWP_SHOWWINDOW
                | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER);
        }
    }

    unsafe fn refresh_docked_bars(&mut self, live: &crate::Shared) {
        let mut hosts: Vec<_> = live
            .codex_windows
            .iter()
            .map(|desktop| desktop.hwnd)
            .collect();
        hosts.push(live.host);
        if live.antigravity_enabled {
            hosts.push(live.antigravity_desktop.hwnd);
            hosts.extend(live.antigravity_windows.iter().map(|desktop| desktop.hwnd));
        }
        if live.claude_enabled {
            hosts.extend(live.claude.desktops.iter().map(|desktop| desktop.hwnd));
        }
        hosts.retain(|&host| host::bounds(host).is_some());
        hosts.sort_unstable();
        hosts.dedup();
        self.bar_widths.retain(|host, _| *host == 0 || hosts.contains(host));
        let obsolete: Vec<_> = self
            .docked_bars
            .iter()
            .filter_map(|(&host, (window, _))| {
                (!hosts.contains(&host) || !IsWindow(*window).as_bool()).then_some(host)
            })
            .collect();
        for host in obsolete {
            if let Some((window, _)) = self.docked_bars.remove(&host) {
                if self.popup_anchor == window {
                    if self.popup_kind.is_some() { self.close_popup(); }
                    self.popup_anchor = HWND::default();
                }
                self.ag_quota_hover.detach(window);
                self.tips.retain(|tip| tip.owner != window);
                let _ = DestroyWindow(window);
            }
        }
        self.satellite_offsets
            .retain(|host, _| hosts.contains(host) || self.docked_host == *host);
        for host in hosts {
            let provider = Self::provider_at(live, host);
            let window = match self.docked_bars.get(&host) {
                Some((window, _)) => *window,
                None => {
                    let Ok(module) = GetModuleHandleW(None) else {
                        continue;
                    };
                    let title = wide(&format!("{} Window Session Bar", provider.label()));
                    let Ok(window) = CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        CLASS,
                        PCWSTR(title.as_ptr()),
                        WS_POPUP,
                        0,
                        0,
                        1,
                        1,
                        HWND(host as *mut _),
                        None,
                        module,
                        None,
                    ) else {
                        continue;
                    };
                    self.docked_bars.insert(host, (window, Vec::new()));
                    window
                }
            };
            if self.hidden || !host::shown(host) {
                if IsWindowVisible(window).as_bool() { let _ = ShowWindow(window, SW_HIDE); }
                if self.popup_anchor == window && self.popup_kind.is_some() {
                    self.close_popup();
                }
            } else if let Some(bounds) = host::bounds(host) {
                self.place_docked_bar(window, host, bounds, live);
            }
        }
    }
}

unsafe fn verify_provider_bars(app: &mut App, paths: &Paths) -> Result<()> {
    let module = GetModuleHandleW(None)?;
    let fixture = |title| CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"), title, WS_POPUP, 20, 20, 900, 120,
        None, None, module, None
    );
    let codex = fixture(w!("Codex test host"))?;
    let ag = fixture(w!("Antigravity test host"))?;
    let claude = fixture(w!("Claude test host"))?;
    let id = "claude:local_41d07298-f489-4322-bb27-8cd18b9e0bd4";
    let label = "📌 Claude local fixture";
    let at = now();
    let mut window = crate::claude::Desktop::default();
    window.hwnd = claude.0 as isize;
    window.conversation = Some(id.into());
    window.label = label.into();
    window.speed = Some("12.0/48.5 t/s".into());
    window.totals = Some("2.1M tokens · 8m".into());
    window.usage = vec![
        crate::claude::Usage { period: "5h", remaining: 74, detail: "5h 74% · Resets in 2h".into(), ..Default::default() },
        crate::claude::Usage { period: "7d", remaining: 58, detail: "7D 58% · Resets in 11h30m".into(),
            reset_at: Some((at + 41400.) as i64), ..Default::default() },
    ];
    {
        let mut live = app.state.lock().unwrap();
        live.host = codex.0 as isize;
        live.antigravity_enabled = true;
        live.antigravity_desktop = crate::antigravity::Desktop { hwnd: ag.0 as isize, ..Default::default() };
        live.claude_enabled = true;
        live.claude = Arc::new(crate::claude::View {
            detected: true, available: true, desktops: vec![window],
            rows: vec![Row { id: id.into(), label: label.into(), ..Default::default() }], ..Default::default()
        });
    }
    app.docked_host = codex.0 as isize;
    let live = app.snapshot();
    app.refresh_docked_bars(&live);
    assert_eq!(app.docked_bars.len(), 3);
    for host in [codex, ag, claude] {
        assert_eq!(GetWindow(app.docked_bars[&(host.0 as isize)].0, GW_OWNER).ok(), Some(host));
    }
    let anchor = app.docked_bars[&(claude.0 as isize)].0;
    app.select_popup_anchor(anchor);
    assert_eq!(app.current_icon_target(&live).unwrap().0, id);
    assert_eq!(app.bar_text(&live).4, "12.0/48.5 t/s");
    let badge_preview = paths.runtime.join("rust-claude-bar-verification.png");
    let areas = capture(app, None, app.measure_bar() as u32, 34, &badge_preview)?;
    let title = areas.iter().find(|area| area.hit == Hit::Title).unwrap().r;
    let badge = areas.iter().find(|area| matches!(area.hit, Hit::ProviderBusy(Provider::Claude,_))).unwrap().r;
    let preview = image::open(badge_preview)?.to_rgb8();
    let x = badge.left.ceil() as u32;
    let y = badge.top.ceil() as u32;
    assert_eq!(preview.get_pixel(x + 12, y + 2).0, [0x42, 0x33, 0x2f]);
    assert!((x + 6..x + 19).any(|px| (y + 4..y + 18).any(|py| {
        let [red, green, blue] = preview.get_pixel(px, py).0;
        red >= 0xd8 && (0x75..=0xa5).contains(&green) && (0x50..=0x7c).contains(&blue)
    })));
    let five_hours = areas.iter().find(|area| matches!(&area.hit, Hit::Info(tip) if tip.starts_with("5h 74%"))).unwrap();
    let weekly = areas.iter().find(|area| matches!(&area.hit, Hit::Info(tip) if tip.starts_with("7D 58%"))).unwrap();
    assert!(areas.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.contains("11h30m")
        && tip.starts_with(if crate::locale::chinese() { "自然额度复位" } else { "Scheduled quota reset" }))));
    assert_eq!(five_hours.r.left, weekly.r.left);
    assert_eq!(five_hours.r.right, weekly.r.right);
    assert_eq!(five_hours.r.bottom, weekly.r.top);
    app.docked_bars.get_mut(&(claude.0 as isize)).unwrap().1 = areas;
    assert_eq!(app.copy_target_at_bar(anchor, title.left+3., title.top+3.).as_ref().map(|target|target.0.as_str()), Some(id));
    let compact = capture(app, None, 168, 34, &paths.runtime.join("rust-claude-compact-dock.png"))?;
    assert!(compact.iter().any(|area| area.hit == Hit::Title));
    assert!(compact.iter().all(|area| area.r.right <= 168.));
    let saved_notice = app.snapshot().reset_notice;
    app.state.lock().unwrap().reset_notice = Arc::new(crate::reset_notice::View {
        antigravity: Some(Box::new(crate::reset_notice::View {
            antigravity_feed: true,
            checked_at: now(),
            current: Some(crate::reset_notice::Notice { at: now() + 3600., ..Default::default() }),
            ..Default::default()
        })),
        ..Default::default()
    });
    app.bar_context.set(Some(ag.0 as isize));
    let ag_hits = capture(app, None, app.measure_bar() as u32, 34, &paths.runtime.join("rust-three-source-antigravity-bar.png"))?;
    app.bar_context.set(None);
    app.state.lock().unwrap().reset_notice = saved_notice;
    assert!(ag_hits.iter().any(|area| area.hit == Hit::AntigravityQuota
        && area.r.right-area.r.left == ag_quota_hover::SUMMARY_WIDTH));
    assert!(ag_hits.iter().any(|area| matches!(&area.hit, Hit::ResetNotice(tip) if tip.starts_with("Antigravity"))));
    assert!(!ag_hits.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.starts_with("5h 74%"))));
    app.popup(Popup::Recent)?;
    assert_eq!(app.source_filter, Provider::Claude.filter());
    assert_eq!(app.chat_filters.len(), 1);
    assert_eq!(app.rows[app.chat_filters[0]].id, id);
    app.open_chat_menu(app.recent_left()+60., RECENT_TOP as f32+20.);
    assert_eq!(app.chat_menu.as_ref().unwrap().text(ChatCopyAction::Id).as_deref(), Some(id));
    app.hit(Hit::ChatMenuClose);
    app.close_popup();
    app.hit(Hit::ProviderBusy(Provider::Codex,String::new()));
    assert_eq!(app.source_filter, Provider::Codex.filter());
    app.close_popup();
    let mut without_slot = live.clone();
    let mut claude_without_slot = live.claude.desktops[0].clone();
    claude_without_slot.slot = None;
    without_slot.claude = Arc::new(crate::claude::View {
        desktops: vec![claude_without_slot],
        ..Default::default()
    });
    let _ = ShowWindow(claude, SW_SHOWNOACTIVATE);
    let was_hidden = app.hidden;
    app.hidden = false;
    app.refresh_docked_bars(&without_slot);
    app.hidden = was_hidden;
    assert!(IsWindowVisible(anchor).as_bool());
    let owner_bounds = host::bounds(claude.0 as isize).unwrap();
    let fallback_bounds = host::bounds(anchor.0 as isize).unwrap();
    assert!(fallback_bounds[1] > owner_bounds[1] && fallback_bounds[2] <= owner_bounds[2]);
    let _ = DestroyWindow(claude);
    assert!(!IsWindow(anchor).as_bool());
    app.refresh_docked_bars(&live);
    assert!(IsWindow(app.bar).as_bool() && IsWindow(app.popup).as_bool());
    assert!(IsWindow(app.ag_quota_hover.window).as_bool());
    assert!(!app.docked_bars.contains_key(&(claude.0 as isize)));
    app.select_popup_anchor(app.bar);
    for (_, (window, _)) in app.docked_bars.drain() { let _ = DestroyWindow(window); }
    for window in [ag, codex] { let _ = DestroyWindow(window); }
    Ok(())
}
