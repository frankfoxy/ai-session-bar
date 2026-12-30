impl App {
    unsafe fn draw_claude_quota(&self, live: &crate::Shared, x: f32, area: &mut impl FnMut(Hit, D2D_RECT_F)) {
        let p = &self.painter;
        let quota = self.claude_quota(live);
        use crate::antigravity::quota::Window;
        for (index, window) in [Window::FiveHours, Window::Weekly].into_iter().enumerate() {
            let period = window.label();
            let usage = quota.iter().find(|usage| usage.period == period);
            let remaining = usage.map(|usage| f64::from(usage.remaining) / 100.);
            let reset = usage.zip(window.seconds()).and_then(|(usage, seconds)| usage.reset_fraction(seconds));
            p.compact_quota_row(x, index, period, remaining, reset, usage.is_some_and(|usage| usage.stale));
            let detail = usage.map(|usage| {
                if usage.stale {
                    format!("{} · {}", usage.detail, if crate::locale::chinese() {"上次读取"} else {"Last reported"})
                } else { usage.detail.clone() }
            }).unwrap_or_else(|| {
                if crate::locale::chinese() { format!("Claude Desktop 暂未提供 {period} 额度") }
                else { format!("Claude Desktop {period} quota unavailable") }
            });
            let row_height = ag_quota_hover::SUMMARY_ROW_HEIGHT;
            let y = ag_quota_hover::SUMMARY_ROW_TOP + index as f32 * row_height;
            area(Hit::Info(detail), rect(x, y, ag_quota_hover::SUMMARY_WIDTH, row_height));
        }
    }

    unsafe fn draw_narrow_provider_bar(
        &self,
        provider: Provider,
        live: &crate::Shared,
        width: f32,
        area: &mut impl FnMut(Hit, D2D_RECT_F),
    ) {
        let claude = provider == Provider::Claude;
        let p = &self.painter;
        let badge = rect(3., 6., 22., 22.);
        if width < 72. {
            p.source_badge(provider, badge, 14., SourceBadgeStyle::BarIcon);
            area(Hit::Title, rect(0., 0., width, 34.));
            return;
        }

        let (icon, title, _, tok, speed) = self.bar_text(live);
        if icon.is_empty() {
            p.source_badge(provider, badge, 14., SourceBadgeStyle::BarIcon);
        } else {
            p.label(&icon, rect(2., 3., 27., 27.), 17., TEXT, true);
        }
        area(if self.current_icon_target(live).is_some() { Hit::Icon } else { Hit::Title }, badge);
        let gear = width - 25.;
        let start = 30.;
        // Keep Claude's two quota rows visible when the header only has room
        // for the title, quota and settings (e.g. while restoring its window).
        let grip = if claude { width >= start + 24. + ag_quota_hover::SUMMARY_WIDTH + 18. + 25. } else { width >= 94. };
        let content = gear - start - if grip { 18. } else { 0. };
        let title_width = (content - ag_quota_hover::SUMMARY_WIDTH).clamp(24., 38.).min(content);
        let mut spare = content - title_width;
        let mut take = |w| {
            if w > spare { return false; }
            spare -= w;
            true
        };

        let quota = (provider != Provider::Codex || !live.quota.is_empty()) && take(ag_quota_hover::SUMMARY_WIDTH);
        let model = if provider == Provider::Codex {
            self.current(live).map(|chat| (chat.execution.short(), chat.execution.tooltip()))
        } else if claude {
            self.claude_row(live).map(|row| (row.execution.short(), row.execution.tooltip()))
        } else {
            self.ag_bar_model(live).map(|selected| (
                crate::antigravity::short_model_label(selected).into_owned(), self.ag_model_tooltip(live, selected),
            ))
        };
        let model = model.filter(|(label, _)| !label.is_empty()).and_then(|(label, tip)| {
            let w = p.width(&label, 11.) + 8.;
            take(w).then_some((tip, label, w))
        });
        let activity = self.bar_activity(live).filter(|_| take(20.));
        let unread = self.displayed_new_results(live);
        let new_result = unread > 0 && take(13.);
        let chips: Vec<_> = self.bar_providers(live).map(|source| {
            let (count, stale, tip) = self.provider_busy(live, source);
            let label = Self::busy_count_text(count, stale);
            let w = self.busy_chip_width(&label);
            (source, count, label, tip, w)
        }).collect();
        let own = chips.iter().find(|(source, ..)| *source == provider)
            .filter(|(_, _, _, _, w)| take(*w + 3.));
        let has_tokens = if provider == Provider::Codex {
            self.current(live).is_some()
        } else if claude {
            self.claude_desktop(live).is_some_and(|desktop| desktop.totals.is_some())
        } else {
            self.ag_metrics(live).is_some_and(|metrics| metrics.output.is_some())
        };
        let tokens = has_tokens
            .then(|| p.width(&tok, 11.) + 7.).filter(|&w| take(w));
        let notice = self.public_reset_view(live, provider).filter(|_| take(23.));
        let at = now();
        let resets = quota_reset::upcoming(live, provider, self.claude_quota(live), at);
        let reset = resets.first().filter(|_| take(quota_reset::BADGE_WIDTH));
        let speed_width = (!speed.is_empty()).then(|| p.width(&speed, 11.) + 7.).filter(|&w| take(w));
        let all_chips = own.is_some() && take(chips.iter().filter(|(source, ..)| *source != provider)
            .map(|(_, _, _, _, w)| *w + 3.).sum());

        let mut x = start;
        let tw = (title_width + spare).min((p.width(&title, 11.) + 5.).max(title_width));
        area(Hit::Title, rect(x, 2., tw, 30.));
        p.label(&title, rect(x, 2., tw, 30.), 11., TEXT, false);
        x += tw;
        if new_result {
            area(Hit::NewResults(unread), rect(x, 2., 13., 30.));
            p.circle(x + 6.5, 17., 3.3, NEW_RESULT);
            x += 13.;
        }
        for (source, count, label, tip, w) in chips.iter().filter(|(source, ..)| {
            if *source == provider { own.is_some() } else { all_chips }
        }) {
            let r = rect(x, 6., *w, 22.);
            area(Hit::ProviderBusy(*source, tip.clone()), r);
            p.source_badge(*source, r, x + 12., SourceBadgeStyle::BarCount);
            let tone = if count.is_some_and(|n| n > 0) { ORANGE } else { MUTED };
            p.label(label, rect(x + 23., 6., *w - 26., 22.), 11., tone, false);
            x += *w + 3.;
        }
        if grip {
            area(Hit::Grip, rect(x, 2., 18., 30.));
            for dx in [6., 11.] {
                for dy in [12., 17., 22.] { p.circle(x + dx, dy, 1., MUTED); }
            }
            x += 18.;
        }
        if let Some((label, detail)) = activity {
            area(Hit::Info(detail), rect(x, 2., 20., 30.));
            p.activity_icon(&label, x + 9., 17., false);
            x += 20.;
        }
        let zh = crate::locale::chinese();
        let token_tip = if provider == Provider::Codex {
            if zh { "会话 Token 用量" } else { "Session token usage" }
        } else { match (claude, zh) {
            (true, true) => "Claude 会话用量",
            (true, false) => "Claude session usage",
            (false, true) => "最近一次完成的模型调用 · 输出词元",
            (false, false) => "Last completed model call · Output tokens",
        }};
        let speed_tip = match (provider != Provider::Antigravity, zh) {
            (true, true) => "输出词元/秒 · 最近采样速率 / 上一轮完成回合平均",
            (true, false) => "Output tokens/sec · Latest sampled rate / Last completed turn average",
            (false, true) => "实时输出词元/秒",
            (false, false) => "Live output tokens/sec",
        };
        for (w, text, tip) in [
            (tokens, &tok, token_tip),
            (speed_width, &speed, speed_tip),
        ] {
            if let Some(w) = w {
                let r = rect(x, 2., w - 4., 30.);
                area(Hit::Info(tip.into()), r);
                p.label(text, r, 11., MUTED, false);
                x += w;
            }
        }
        if let Some((tip, label, w)) = model {
            let r = rect(x, 2., w - 4., 30.);
            area(Hit::Info(tip), r);
            p.model_label(&label, r, 11.);
            x += w;
        }
        if quota {
            if provider == Provider::Codex {
                for (index, q) in live.quota.iter().take(2).enumerate() {
                    let reset = q.reset.zip(q.minutes).filter(|(_, m)| *m > 0.)
                        .map(|(at, minutes)| ((at - now()) / (minutes * 60.)).clamp(0., 1.));
                    p.compact_quota_row(x, index, &q.label, Some(q.remaining / 100.), reset,
                        !live.quota_error.is_empty() || now() - live.quota_at > 180.);
                    let y = ag_quota_hover::SUMMARY_ROW_TOP + index as f32 * ag_quota_hover::SUMMARY_ROW_HEIGHT;
                    area(Hit::Info(format!("{} · {:.0}% · {}", q.label, q.remaining, crate::telemetry::reset_tooltip(if zh { "额度重置" } else { "Quota reset" }, q.reset, at))),
                        rect(x, y, ag_quota_hover::SUMMARY_WIDTH, ag_quota_hover::SUMMARY_ROW_HEIGHT));
                }
            } else if claude {
                self.draw_claude_quota(live, x, area);
            } else {
                area(Hit::AntigravityQuota, rect(x, 2., ag_quota_hover::SUMMARY_WIDTH, 30.));
                p.ag_quota_summary(&live.antigravity_quota, x);
            }
            x += ag_quota_hover::SUMMARY_WIDTH;
        }
        if let Some(view) = notice {
            let tone = match view.badge(at, zh).0 {
                crate::reset_notice::Bell::Upcoming => ORANGE,
                crate::reset_notice::Bell::Reset => GREEN,
                _ => MUTED,
            };
            area(Hit::ResetNotice(view.tooltip(at, zh)), rect(x, 2., 23., 30.));
            p.notice_bell_scaled(x + 2., 8., tone, 0.8);
            x += 23.;
        }
        if let Some(reset) = reset {
            let r = rect(x, 5., quota_reset::BADGE_WIDTH - 5., 24.);
            area(Hit::Info(quota_reset::tooltip(&resets, at, zh)), r);
            p.fill(r, 0x44321f, 5.);
            p.label(&reset.countdown(at), r, 11., ORANGE, false);
        }
        area(Hit::Preferences, rect(gear, 3., 24., 28.));
        p.settings_gear(gear + 5., 8., 0.8, MUTED);
    }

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

    unsafe fn finish_bar_drag(&mut self, window: HWND, original: [i32; 4], scale: f32) {
        let Some(dock) = self.bar_host(window) else { return };
        let (Some(current), Some(host)) = (host::bounds(window.0 as isize), host::bounds(dock)) else { return };
        let offset = [
            ((current[0] - host[0]) as f32 / scale).round() as i32,
            ((current[1] - host[1]) as f32 / scale).round() as i32,
        ];
        let live = self.snapshot();
        if Self::antigravity_at(&live, dock).is_some() {
            if antigravity_dock_drop(current, original, host, scale) {
                self.satellite_offsets.remove(&dock);
            } else {
                self.satellite_offsets.insert(dock, offset);
            }
            self.place_docked_bar(window, dock, host, &live);
        } else if dock == live.host {
            self.settings.host_offset = Some(offset);
            self.settings();
        } else {
            self.satellite_offsets.insert(dock, offset);
        }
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
        let antigravity = Self::antigravity_at(live, host);
        let host_width = ((bounds[2]-bounds[0]) as f32/dpi).floor() as i32;
        let (mut slot, offset) = if let Some(desktop) = antigravity {
            (desktop.slot.unwrap_or_else(||
                crate::antigravity::navigation::desktop_titlebar_slot(host_width, vec![], None)), offset)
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
        let caption_left = (host_width - 140).max(0);
        slot[0] = slot[0].clamp(0, caption_left);
        slot[2] = slot[2].clamp(0, caption_left);
        let slot_width = slot[2] - slot[0];
        if host_width < 28 {
            if IsWindowVisible(window).as_bool() { let _ = ShowWindow(window, SW_HIDE); }
            return;
        }
        let fits = slot_width >= 28 && slot[3] - slot[1] >= self.height;
        let tracks_header = offset.is_none_or(|[_, y]| y < 44 && y + self.height > 0);
        let width = if fits && (tracks_header || claude) {
            natural_width.min(slot_width)
        } else if claude && !fits {
            natural_width.min(190).min((host_width - 24).max(28))
        } else {
            natural_width.min(host_width)
        };
        let [left, top, right, bottom] = [
            bounds[0] + scaled(slot[0]), bounds[1] + scaled(slot[1]),
            bounds[0] + scaled(slot[2]), bounds[1] + scaled(slot[3]),
        ];
        let mut w = scaled(width);
        let h = scaled(self.height);
        if fits && (tracks_header || claude) {
            w = w.min(right - left);
        }
        let centered = (bounds[0] + bounds[2] - w) / 2;
        let in_slot_x = if antigravity.is_some() {
            centered.clamp(left, (right - w).max(left))
        } else {
            left + (right - left - w) / 2
        };
        let in_slot = (in_slot_x, top + (bottom - top - h) / 2);
        let fallback = if claude && !fits {
            ((bounds[2]-scaled(12)-w).max(bounds[0]), bounds[1]+scaled(48))
        } else if fits && w <= right-left {
            in_slot
        } else {
            (centered, bounds[1]+scaled(64))
        };
        let (mut x, mut y) = if let Some([x, y]) = offset {
            (bounds[0] + scaled(x), bounds[1] + scaled(y))
        } else if fits && right - left >= w {
            in_slot
        } else {
            fallback
        };
        let in_header =
            x < bounds[2] && x + w > bounds[0] && y < bounds[1] + scaled(44) && y + h > bounds[1];
        let safe = x >= left && x + w <= right && y >= top && y + h <= bottom;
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

fn antigravity_dock_drop(bar: [i32; 4], original: [i32; 4], host: [i32; 4], scale: f32) -> bool {
    let click_distance = (3. * scale).ceil() as i32;
    let click = (bar[0] - original[0]).abs() <= click_distance
        && (bar[1] - original[1]).abs() <= click_distance;
    let center_x = bar[0] + (bar[2] - bar[0]) / 2;
    let y = (bar[1] - host[1]) as f32 / scale;
    click || ((host[0]..host[2]).contains(&center_x) && (-18. ..=42.).contains(&y))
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
    let ag_id = "antigravity:7aa8f7cb-f0a7-4264-b470-4a8f822eee68";
    let ag_label = "Antigravity test conversation";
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
        live.antigravity_desktop = crate::antigravity::Desktop {
            hwnd: ag.0 as isize,
            conversation: Some(ag_id.into()),
            label: ag_label.into(),
            selected_model: Some(crate::antigravity::ModelSelection {
                name: "Orchestrator Gemini 4 Neon Extra High".into(), effect_hint: None,
            }),
            ..Default::default()
        };
        live.antigravity = Arc::new(crate::antigravity::View {
            detected: true, available: true,
            rows: vec![Row { id: ag_id.into(), label: ag_label.into(), state: "Busy".into(), ..Default::default() }],
            ..Default::default()
        });
        live.antigravity_metrics = Arc::new(std::collections::HashMap::from([(ag_id.into(),
            crate::antigravity::metrics::Presentation { output: Some(1374), live_rate: Some(30.), ..Default::default() })]));
        use crate::antigravity::quota::{Bucket, Group, View, Window};
        live.antigravity_quota = Arc::new(View {
            groups: vec![Group { name: "Gemini Models".into(), buckets: vec![
                Bucket { label: "5h".into(), window: Window::FiveHours, remaining: Some(0.94), reset: Some(at + 7200.) },
                Bucket { label: "7d".into(), window: Window::Weekly, remaining: Some(0.66), reset: Some(at + 259_200.) },
            ] }],
            ..Default::default()
        });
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
    assert!(compact.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.starts_with("7D 58%"))));
    assert!(compact.iter().all(|area| area.r.right <= 168.));
    let medium = capture(app, None, 414, 34, &paths.runtime.join("rust-claude-dock-414.png"))?;
    assert!(medium.iter().any(|area| matches!(&area.hit, Hit::ProviderBusy(Provider::Claude, _))));
    assert!(medium.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.starts_with("5h 74%"))));
    assert!(medium.iter().all(|area| area.r.left >= 0. && area.r.right <= 414.));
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
    assert!(app.measure_bar() > 427);
    let fitted = capture(app, None, 427, 34, &paths.runtime.join("rust-antigravity-docked-bar-427.png"))?;
    assert!(fitted.iter().any(|area| area.hit == Hit::AntigravityQuota));
    assert!(fitted.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.contains("Orchestrator Gemini 4 Neon"))));
    assert!(fitted.iter().any(|area| matches!(&area.hit, Hit::ProviderBusy(Provider::Antigravity, _))));
    assert!(fitted.iter().any(|area| matches!(&area.hit, Hit::Info(tip) if tip.ends_with("Output tokens") || tip.ends_with("输出词元"))));
    assert!(fitted.iter().all(|area| area.r.left >= 0. && area.r.right <= 427.));
    let narrow = capture(app, None, 180, 34, &paths.runtime.join("rust-antigravity-docked-bar-180.png"))?;
    for hit in [Hit::Title, Hit::Grip, Hit::AntigravityQuota, Hit::Preferences] {
        assert!(narrow.iter().any(|area| area.hit == hit));
    }
    assert!(narrow.iter().all(|area| area.r.left >= 0. && area.r.right <= 180.));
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

    // A minimized owner can come back with a different title-bar slot.
    app.hidden = false;
    let _ = ShowWindow(claude, SW_SHOWMINNOACTIVE);
    app.refresh_docked_bars(&without_slot);
    assert!(!IsWindowVisible(anchor).as_bool());
    let _ = ShowWindow(claude, SW_SHOWNOACTIVATE);
    let scale = GetDpiForWindow(claude).max(96) as f32 / 96.;
    let natural = app.measure_at(claude.0 as isize, &live);
    SetWindowPos(claude, HWND_TOP, 0, 0, ((natural + 240) as f32 * scale).ceil() as i32, 160,
        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER)?;
    let mut restored = live.clone();
    let mut desktops = live.claude.desktops.clone();
    desktops[0].slot = Some([80, 1, natural + 100, 37]);
    restored.claude = Arc::new(crate::claude::View { desktops, ..Default::default() });
    app.refresh_docked_bars(&restored);
    assert!(IsWindowVisible(anchor).as_bool());
    let placed = host::bounds(anchor.0 as isize).unwrap();
    let expected = app.measure_at(claude.0 as isize, &restored);
    assert_eq!(placed[2] - placed[0], (expected as f32 * scale).round() as i32);
    app.hidden = was_hidden;

    let ag_host = ag.0 as isize;
    let ag_window = app.docked_bars[&ag_host].0;
    let _ = ShowWindow(ag, SW_SHOWNOACTIVATE);
    SetWindowPos(ag, HWND_TOP, 0, 0, 1200, 120, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER)?;
    let ag_bounds = host::bounds(ag_host).unwrap();
    let bar_bounds = || host::bounds(ag_window.0 as isize).unwrap();
    app.state.lock().unwrap().antigravity_desktop.slot = Some([100, 1, 1000, 36]);
    let wide = app.snapshot();
    app.place_docked_bar(ag_window, ag_host, ag_bounds, &wide);
    let centered = bar_bounds();
    assert!((centered[0] + centered[2] - ag_bounds[0] - ag_bounds[2]).abs() <= 2,
        "Antigravity should align to the window center when the title bar has room");
    let ag_slot = [220, 2, 400, 42];
    app.state.lock().unwrap().antigravity_desktop.slot = Some(ag_slot);
    let ag_live = app.snapshot();
    let scale = GetDpiForWindow(ag).max(96) as f32 / 96.;
    let scaled = |dip: i32| (dip as f32 * scale).round() as i32;
    let visible_in_slot = |bar: [i32; 4]| {
        bar[0] >= ag_bounds[0] + scaled(ag_slot[0])
            && bar[2] <= ag_bounds[0] + scaled(ag_slot[2])
            && bar[1] >= ag_bounds[1] + scaled(ag_slot[1])
            && bar[3] <= ag_bounds[1] + scaled(ag_slot[3])
    };
    app.place_docked_bar(ag_window, ag_host, ag_bounds, &ag_live);
    let titlebar = bar_bounds();
    assert!(visible_in_slot(titlebar), "Antigravity should compact to fit a narrow slot");
    let position = |x, y| SetWindowPos(ag_window, HWND_TOP, ag_bounds[0] + scaled(x), ag_bounds[1] + scaled(y),
        0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER);
    position(250, 110)?;
    app.finish_bar_drag(ag_window, titlebar, scale);
    let floated = bar_bounds();
    assert_eq!(app.satellite_offsets.get(&ag_host), Some(&[250, 110]));
    assert!(floated[2] - floated[0] > titlebar[2] - titlebar[0]);
    position(100, 20)?;
    app.finish_bar_drag(ag_window, floated, scale);
    assert!(!app.satellite_offsets.contains_key(&ag_host));
    assert!(visible_in_slot(bar_bounds()), "Dropping near the header should snap to the safe slot");
    position(250, 110)?;
    app.finish_bar_drag(ag_window, titlebar, scale);
    app.finish_bar_drag(ag_window, bar_bounds(), scale);
    assert!(visible_in_slot(bar_bounds()), "Clicking the drag grip should restore docking");
    app.state.lock().unwrap().antigravity_desktop.slot = None;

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
