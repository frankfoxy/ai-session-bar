//! Scrollable, non-activating reset announcement card owned by the bar.
use super::*;
use crate::reset_notice::{DynamicEvent, Source};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};
const W: f32 = 560.;
const H: f32 = 470.;
const LIST_TOP: f32 = 155.;
const LIST_H: f32 = 132.;
const ROW: f32 = 32.;
fn scroll_at(current: f32, delta: i16, max: f32) -> f32 {
    (current - delta as f32 / 120. * ROW).clamp(0., max.max(0.))
}
fn list_height(height: f32) -> f32 {
    (height - 338.).clamp(30., LIST_H)
}
fn row_at(x: f32, y: f32, height: f32, scroll: f32, count: usize) -> Option<usize> {
    if !(16. ..W - 16.).contains(&x) || !(LIST_TOP..LIST_TOP + list_height(height)).contains(&y) {
        return None;
    }
    let offset = y - LIST_TOP + scroll;
    let index = (offset / ROW).floor() as usize;
    (index < count && offset % ROW < ROW - 3.).then_some(index)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventKey {
    source: Source,
    antigravity: bool,
    id: String,
    at: u64,
}
impl EventKey {
    fn new(view: &crate::reset_notice::View, event: &DynamicEvent) -> Self {
        Self {
            source: view.source,
            antigravity: view.antigravity_feed,
            id: event.id.clone(),
            at: event.at.to_bits(),
        }
    }
    fn same_event(&self, other: &Self) -> bool {
        self.source == other.source
            && self.antigravity == other.antigravity
            && !self.id.is_empty()
            && self.id == other.id
    }
}

#[derive(Default)]
pub(super) struct ResetHoverLayout {
    pub(super) list_max: f32,
    detail_max: f32,
    detail_top: f32,
    rows: Vec<EventKey>,
    active: Option<usize>,
}
impl ResetHoverLayout {
    fn selected(&self) -> Option<&EventKey> {
        self.active.and_then(|index| self.rows.get(index))
    }
}
fn selected_index(rows: &[EventKey], selected: Option<&EventKey>) -> Option<usize> {
    selected
        .and_then(|key| {
            rows.iter()
                .position(|row| row == key)
                .or_else(|| rows.iter().position(|row| row.same_event(key)))
        })
        .or_else(|| (!rows.is_empty()).then_some(0))
}

fn thumb_height(height: f32, max: f32) -> f32 {
    (height * height / (height + max)).clamp(12., height)
}
unsafe fn draw_scroll_thumb(p: &Painter, top: f32, height: f32, scroll: f32, max: f32) {
    if max <= 0. {
        return;
    }
    let thumb = thumb_height(height, max);
    let y = top + (height - thumb) * scroll / max;
    p.fill(rect(W - 12., top, 3., height), 0x40535a, 2.);
    p.fill(rect(W - 12., y, 3., thumb), 0x8aa5ae, 2.);
}
fn local_date(t: f64) -> String {
    chrono::DateTime::from_timestamp(t as i64, 0)
        .filter(|_| t > 0.)
        .map(|v| {
            v.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}
fn age(t: f64, now: f64, zh: bool) -> String {
    let delta = (now - t).max(0.) as u64;
    if delta < 60 {
        if zh {
            "刚刚".into()
        } else {
            "just now".into()
        }
    } else if delta < 3600 {
        if zh {
            format!("{} 分钟前", delta / 60)
        } else {
            format!("{}m ago", delta / 60)
        }
    } else if delta < 86400 {
        if zh {
            format!("{} 小时前", delta / 3600)
        } else {
            format!("{}h ago", delta / 3600)
        }
    } else if zh {
        format!("{} 天前", delta / 86400)
    } else {
        format!("{}d ago", delta / 86400)
    }
}
fn cut(s: &str, n: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(n).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}
fn event_title(event: &crate::reset_notice::DynamicEvent, zh: bool) -> &'static str {
    match (event.kind.as_str(), event.observed, zh) {
        ("ag_confirmed", _, true) => "公开重置已确认",
        ("ag_confirmed", _, false) => "Public reset confirmed",
        ("ag_expired", _, true) => "预告已过期 · 未确认",
        ("ag_expired", _, false) => "Expired · unconfirmed",
        ("ag_announcement", _, true) => "公开重置公告",
        ("ag_announcement", _, false) => "Public reset announcement",
        ("reset_card", true, true) => "重置卡已发放",
        ("reset_card", true, false) => "Reset card issued",
        ("reset_card", false, true) => "重置卡发放预告",
        ("reset_card", false, false) => "Reset card forecast",
        ("banked", true, true) => "已观测 Banked 重置",
        ("banked", true, false) => "Banked reset observed",
        ("banked", false, true) => "Banked 相关公告",
        ("banked", false, false) => "Banked announcement",
        ("regular", true, true) => "已观测额度重置",
        ("regular", true, false) => "Quota reset observed",
        ("regular", false, true) => "额度相关公告",
        ("regular", false, false) => "Quota announcement",
        (_, _, true) => "其他动态",
        _ => "Other update",
    }
}
fn events(view: &crate::reset_notice::View) -> Cow<'_, [DynamicEvent]> {
    if !view.events.is_empty() {
        return Cow::Borrowed(&view.events);
    }
    Cow::Owned(
        view.current
            .iter()
            .chain(view.history.iter())
            .map(|n| {
                let p = n.posts.first();
                DynamicEvent {
                    id: n.id.clone(),
                    kind: if n.kind == "reset_card" {
                        "reset_card"
                    } else {
                        "regular"
                    }
                    .into(),
                    at: if n.announced_at > 0. {
                        n.announced_at
                    } else {
                        n.at
                    },
                    author: p.map(|p| p.author.clone()).unwrap_or_default(),
                    text: p
                        .map(|p| p.original.clone())
                        .unwrap_or_else(|| n.summary.clone()),
                    translation: p.map(|p| p.translation.clone()).unwrap_or_default(),
                    observed: if n.kind == "reset_card" {
                        n.completed
                    } else {
                        p.is_some_and(|p| p.observed)
                    },
                }
            })
            .collect(),
    )
}
unsafe fn draw_details(
    p: &Painter,
    event: Option<&DynamicEvent>,
    zh: bool,
    top: f32,
    bottom: f32,
    scroll: f32,
) -> f32 {
    p.fill(rect(16., top, W - 32., bottom - top), 0x1c2b30, 5.);
    let empty = if zh {
        "暂无公告内容"
    } else {
        "No announcement text"
    };
    let Some(event) = event else {
        p.label(empty, rect(26., top + 8., W - 52., 22.), 11., MUTED, false);
        return 0.;
    };
    p.label(
        &event.author,
        rect(26., top + 2., W - 170., 22.),
        10.,
        0x9ccce0,
        false,
    );
    p.right_label(
        &local_date(event.at),
        rect(W - 129., top + 2., 103., 22.),
        10.,
        MUTED,
    );

    let body_top = top + 26.;
    let height = bottom - body_top - 5.;
    let original = if event.text.is_empty() && event.translation.is_empty() {
        empty
    } else {
        &event.text
    };
    let mut content_height = 0.;
    let mut layouts = Vec::with_capacity(2);
    for (text, color) in [(original, TEXT), (event.translation.as_str(), MUTED)] {
        if text.is_empty() {
            continue;
        }
        if let Ok(layout) = p.layout(text, 11., false, W - 52., 4096., true, 0) {
            let _ = layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
            let mut metrics = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut metrics).is_ok() {
                if !layouts.is_empty() {
                    content_height += 6.;
                }
                layouts.push((layout, color, content_height));
                content_height += metrics.height;
            }
        }
    }
    let max = (content_height - height).max(0.);
    let scroll = scroll.clamp(0., max);
    p.target.PushAxisAlignedClip(
        &rect(24., body_top, W - 48., height),
        D2D1_ANTIALIAS_MODE_ALIASED,
    );
    for (layout, color, offset) in layouts {
        if let Ok(brush) = p.brush(color) {
            p.target.DrawTextLayout(
                D2D_POINT_2F {
                    x: 26.,
                    y: body_top + offset - scroll,
                },
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
    }
    p.target.PopAxisAlignedClip();
    draw_scroll_thumb(p, body_top, height, scroll, max);
    max
}
pub(super) struct ResetHover {
    pub window: HWND,
    visible: bool,
    since: Instant,
    candidate: HWND,
    anchor: HWND,
    last_inside: Instant,
    scroll: f32,
    height: f32,
    drag: Option<f32>,
    signature: String,
    layout: ResetHoverLayout,
    selected: Option<EventKey>,
    hovered: Option<usize>,
    pressed: Option<EventKey>,
    detail_scroll: f32,
}
impl ResetHover {
    pub unsafe fn new(owner: HWND) -> Result<Self> {
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("Codex Reset Hover"),
            WS_POPUP,
            0,
            0,
            W as i32,
            H as i32,
            owner,
            None,
            GetModuleHandleW(None)?,
            None,
        )?;
        Ok(Self {
            window,
            visible: false,
            since: Instant::now(),
            candidate: HWND::default(),
            anchor: HWND::default(),
            last_inside: Instant::now(),
            scroll: 0.,
            height: H,
            drag: None,
            signature: String::new(),
            layout: ResetHoverLayout::default(),
            selected: None,
            hovered: None,
            pressed: None,
            detail_scroll: 0.,
        })
    }
    pub unsafe fn contains_cursor(&self) -> bool {
        if !self.visible {
            return false;
        }
        let mut p = POINT::default();
        let mut r = RECT::default();
        GetCursorPos(&mut p).is_ok()
            && GetWindowRect(self.window, &mut r).is_ok()
            && p.x >= r.left
            && p.x < r.right
            && p.y >= r.top
            && p.y < r.bottom
    }
    fn row(&self, x: f32, y: f32) -> Option<usize> {
        row_at(x, y, self.height, self.scroll, self.layout.rows.len())
    }
    fn update_layout(&mut self, layout: ResetHoverLayout) {
        if self.layout.selected() != layout.selected() {
            self.detail_scroll = 0.;
        }
        self.scroll = self.scroll.clamp(0., layout.list_max);
        self.detail_scroll = self.detail_scroll.clamp(0., layout.detail_max);
        self.layout = layout;
    }
    unsafe fn hide(&mut self) {
        if self.drag.take().is_some() {
            let _ = ReleaseCapture();
        }
        if self.visible {
            let _ = ShowWindow(self.window, SW_HIDE);
        }
        self.visible = false;
        self.candidate = HWND::default();
        self.anchor = HWND::default();
        self.scroll = 0.;
        self.detail_scroll = 0.;
        self.layout = ResetHoverLayout::default();
        self.selected = None;
        self.hovered = None;
        self.pressed = None;
    }
    unsafe fn show(&mut self, owner: HWND, r: D2D_RECT_F) {
        let scale = GetDpiForWindow(owner).max(96) as f32 / 96.;
        let mut origin = POINT::default();
        if !ClientToScreen(owner, &mut origin).as_bool() {
            return;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(
            MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST),
            &mut info,
        );
        let work = info.rcWork;
        let w = (W * scale) as i32;
        let desired = (H * scale) as i32;
        let below = origin.y + (r.bottom * scale) as i32 + 5;
        let above = origin.y + (r.top * scale) as i32 - 5;
        let available_b = (work.bottom - below).max(0);
        let available_a = (above - work.top).max(0);
        let height = desired.min(available_b.max(available_a));
        if height < (390. * scale) as i32 {
            return;
        }
        let y = if available_b >= height {
            below
        } else {
            above - height
        };
        let x = (origin.x + (r.right * scale) as i32 - w)
            .clamp(work.left, (work.right - w).max(work.left));
        self.height = height as f32 / scale;
        App::round_window(self.window, w, height, (12. * scale) as i32);
        if SetWindowPos(
            self.window,
            HWND_TOP,
            x,
            y,
            w,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
        )
        .is_ok()
        {
            self.visible = true;
            self.anchor = owner;
            self.scroll = 0.;
            self.last_inside = Instant::now();
            let _ = InvalidateRect(self.window, None, false);
        }
    }
}
impl App {
    fn reset_hover_provider(&self, live: &crate::Shared) -> Provider {
        self.bar_host(self.reset_hover.anchor)
            .map_or(Provider::Codex, |host| Self::provider_at(live, host))
    }
    pub(super) unsafe fn update_reset_hover(&mut self) {
        if self.hidden || !self.settings.reset_notice.enabled {
            self.reset_hover.hide();
            return;
        }
        let now = Instant::now();
        if self.reset_hover.visible {
            if IsWindowVisible(self.reset_hover.anchor).as_bool() {
                let live = self.snapshot();
                if let Some(view) = self.public_reset_view(&live, self.reset_hover_provider(&live))
                {
                    let signature = format!(
                        "{:?}|{}|{}|{}|{}|{}|{}",
                        view.source,
                        view.antigravity_feed,
                        view.checked_at,
                        view.attempted_at,
                        view.events.len(),
                        view.history.len(),
                        view.error
                    );
                    if signature != self.reset_hover.signature {
                        self.reset_hover.signature = signature;
                        let _ = InvalidateRect(self.reset_hover.window, None, false);
                    }
                } else {
                    self.reset_hover.hide();
                }
            } else {
                self.reset_hover.hide();
            }
        }
        if self.reset_hover.contains_cursor() {
            self.reset_hover.last_inside = now;
            return;
        }
        let mut pointer = POINT::default();
        let target = GetCursorPos(&mut pointer)
            .ok()
            .and_then(|_| self.bar_area_at(pointer, |hit| matches!(hit, Hit::ResetNotice(_))));
        let hover = &mut self.reset_hover;
        let delay = Duration::from_millis(450);
        if let Some((window, area)) = target {
            if hover.candidate != window {
                hover.hide();
                hover.candidate = window;
                hover.since = now;
            }
            hover.last_inside = now;
            if !hover.visible && now.duration_since(hover.since) >= delay {
                hover.show(window, area);
            }
        } else if !hover.visible || now.duration_since(hover.last_inside) >= delay {
            hover.hide();
        }
    }
    pub(super) unsafe fn draw_reset_hover(&self, scroll: f32) -> ResetHoverLayout {
        let p = &self.painter;
        let zh = crate::locale::chinese();
        let live = self.snapshot();
        let Some(view) = self.public_reset_view(&live, self.reset_hover_provider(&live)) else {
            return ResetHoverLayout::default();
        };
        let now = crate::now();
        let height = self.reset_hover.height;
        let list_h = list_height(height);
        let bottom = LIST_TOP + list_h;
        p.fill(rect(0., 0., W, height), 0x233238, 10.);
        p.border(rect(0.5, 0.5, W - 1., height - 1.), 0x526d75, 10.);
        let heading = match (view.antigravity_feed, zh) {
            (true, true) => "Antigravity 额度重置动态",
            (true, false) => "Antigravity reset announcements",
            (false, true) => "额度重置动态",
            _ => "Reset announcements",
        };
        p.notice_bell(15., 12., 0xc5d3d6);
        p.label(heading, rect(39., 8., 280., 31.), 13., TEXT, false);
        p.fill(rect(W - 165., 11., 149., 25.), 0x2a4350, 12.);
        p.circle(W - 154., 23., 3., NEW_RESULT);
        p.label(
            view.source.short_label(),
            rect(W - 145., 11., 130., 25.),
            10.,
            0x9ccce0,
            false,
        );
        p.line(16., 47., W - 16., 47., 0x40535a, 1.);
        p.fill(rect(16., 58., W - 32., 67.), 0x1d2a30, 6.);
        p.circle(30., 80., 3., MUTED);
        let card = view
            .current
            .as_ref()
            .is_some_and(|n| n.kind == "reset_card");
        p.label(
            if card {
                if zh {
                    "预计重置卡发放"
                } else {
                    "Expected reset card"
                }
            } else if zh {
                "下一次官方重置"
            } else {
                "Next announced reset"
            },
            rect(42., 62., 260., 21.),
            10.,
            MUTED,
            false,
        );
        let value = view
            .active(now)
            .filter(|n| n.at > now)
            .map(|n| n.short(now, zh))
            .unwrap_or_else(|| {
                if view.outdated(now) {
                    if zh {
                        "数据已过期"
                    } else {
                        "Data is outdated"
                    }
                } else if zh {
                    "暂无明确时间"
                } else {
                    "No explicit time"
                }
                .into()
            });
        p.label(&value, rect(42., 82., W - 85., 31.), 14., TEXT, false);
        p.circle(24., 142., 3., GREEN);
        p.label(
            if zh {
                "最近动态"
            } else {
                "Recent activity"
            },
            rect(35., 130., 220., 24.),
            11.,
            TEXT,
            false,
        );
        let items = events(view);
        let max = (items.len() as f32 * ROW - list_h).max(0.);
        let scroll = scroll.clamp(0., max);
        let rows: Vec<_> = items
            .iter()
            .map(|event| EventKey::new(view, event))
            .collect();
        let active = selected_index(&rows, self.reset_hover.selected.as_ref());
        p.target.PushAxisAlignedClip(
            &rect(16., LIST_TOP, W - 32., list_h),
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        if items.is_empty() {
            p.label(
                if zh {
                    "暂无可显示的动态"
                } else {
                    "No recent activity"
                },
                rect(28., LIST_TOP, W - 60., 30.),
                11.,
                MUTED,
                false,
            );
        }
        for (i, e) in items.iter().enumerate() {
            let y = LIST_TOP + i as f32 * ROW - scroll;
            if y + ROW < LIST_TOP || y > bottom {
                continue;
            }
            let selected = active == Some(i);
            let hovered = self.reset_hover.hovered == Some(i);
            let fill = if selected {
                0x2c444e
            } else if hovered {
                0x263b43
            } else {
                0x1c2b30
            };
            p.fill(rect(16., y, W - 32., ROW - 3.), fill, 5.);
            if selected {
                p.fill(rect(16., y + 6., 2., ROW - 15.), NEW_RESULT, 1.);
            }
            let color = if e.observed { GREEN } else { NEW_RESULT };
            p.circle(29., y + 15., 3., color);
            p.label(
                event_title(e, zh),
                rect(40., y, 150., 29.),
                11.,
                color,
                false,
            );
            let summary = if !e.translation.is_empty() {
                &e.translation
            } else {
                &e.text
            };
            p.label(summary, rect(192., y, 153., 29.), 10., TEXT, false);
            let time = format!("{} · {}", age(e.at, now, zh), local_date(e.at));
            p.right_label(&time, rect(W - 210., y, 180., 29.), 10., MUTED);
        }
        p.target.PopAxisAlignedClip();
        draw_scroll_thumb(p, LIST_TOP, list_h, scroll, max);
        let section = bottom + 9.;
        p.circle(24., section + 11., 3., NEW_RESULT);
        p.label(
            if zh {
                "公告详情"
            } else {
                "Announcement details"
            },
            rect(35., section, 300., 22.),
            11.,
            TEXT,
            false,
        );
        let detail_top = section + 26.;
        let event = active.map(|index| &items[index]);
        let detail_scroll =
            if active.and_then(|index| rows.get(index)) == self.reset_hover.layout.selected() {
                self.reset_hover.detail_scroll
            } else {
                0.
            };
        let detail_max = draw_details(p, event, zh, detail_top, height - 45., detail_scroll);
        p.line(16., height - 35., W - 16., height - 35., 0x40535a, 1.);
        let status = view.check_status(zh);
        p.label(
            &cut(&status, 74),
            rect(18., height - 31., W - 120., 26.),
            10.,
            MUTED,
            false,
        );
        p.label(
            if zh {
                "打开来源 ↗"
            } else {
                "Open source ↗"
            },
            rect(W - 100., height - 31., 88., 26.),
            10.,
            NEW_RESULT,
            false,
        );
        ResetHoverLayout {
            list_max: max,
            detail_max,
            detail_top,
            rows,
            active,
        }
    }
    pub(super) unsafe fn reset_hover_message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> Option<LRESULT> {
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
        let mut point = POINT {
            x: l.0 as i16 as i32,
            y: (l.0 >> 16) as i16 as i32,
        };
        if msg == WM_MOUSEWHEEL {
            let _ = ScreenToClient(hwnd, &mut point);
        }
        let (x, y) = (point.x as f32 / scale, point.y as f32 / scale);
        let hover = &mut self.reset_hover;
        let list_h = list_height(hover.height);
        let list_max = hover.layout.list_max;
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                if self.painter.target.BindDC(dc, &r).is_ok() {
                    self.painter.target.SetDpi(96. * scale, 96. * scale);
                    self.painter.target.BeginDraw();
                    let layout = self.draw_reset_hover(self.reset_hover.scroll);
                    self.reset_hover.update_layout(layout);
                    let _ = self.painter.target.EndDraw(None, None);
                }
                let _ = EndPaint(hwnd, &ps);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = (w.0 >> 16) as i16;
                if y >= hover.layout.detail_top && y < hover.height - 45. {
                    hover.detail_scroll =
                        scroll_at(hover.detail_scroll, delta, hover.layout.detail_max);
                } else if (LIST_TOP..LIST_TOP + list_h).contains(&y) {
                    hover.scroll = scroll_at(hover.scroll, delta, list_max);
                    hover.hovered = hover.row(x, y);
                }
                hover.last_inside = Instant::now();
                let _ = InvalidateRect(hwnd, None, false);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                hover.last_inside = Instant::now();
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tracking);
                if let Some(grab) = hover.drag.filter(|_| list_max > 0.) {
                    let thumb = thumb_height(list_h, list_max);
                    hover.scroll =
                        ((y - LIST_TOP - grab) / (list_h - thumb)).clamp(0., 1.) * list_max;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                let row = hover.row(x, y);
                if hover.hovered != row {
                    hover.hovered = row;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                hover.pressed = None;
                if hover.hovered.take().is_some() {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                hover.pressed = hover
                    .row(x, y)
                    .and_then(|index| hover.layout.rows.get(index))
                    .cloned();
                if x >= W - 16. && (LIST_TOP..LIST_TOP + list_h).contains(&y) && list_max > 0. {
                    let thumb = thumb_height(list_h, list_max);
                    let top = LIST_TOP + (list_h - thumb) * hover.scroll / list_max;
                    let grab = if (top..=top + thumb).contains(&y) {
                        y - top
                    } else {
                        thumb / 2.
                    };
                    hover.drag = Some(grab);
                    hover.scroll =
                        ((y - LIST_TOP - grab) / (list_h - thumb)).clamp(0., 1.) * list_max;
                    let _ = SetCapture(hwnd);
                    let _ = InvalidateRect(hwnd, None, false);
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                hover.drag = None;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                if hover.drag.take().is_some() {
                    let _ = ReleaseCapture();
                } else if let Some(pressed) = hover.pressed.take() {
                    if hover
                        .row(x, y)
                        .and_then(|index| hover.layout.rows.get(index))
                        == Some(&pressed)
                    {
                        hover.selected = Some(pressed);
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                } else if x >= W - 110. && y >= hover.height - 35. {
                    let live = self.snapshot();
                    if let Some(view) =
                        self.public_reset_view(&live, self.reset_hover_provider(&live))
                    {
                        let _ = ShellExecuteW(
                            self.bar,
                            w!("open"),
                            PCWSTR(wide(view.source_url()).as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    pub(super) unsafe fn verify_reset_hover_interaction(
        &mut self,
        runtime: &std::path::Path,
    ) -> Result<()> {
        let hwnd = self.reset_hover.window;
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
        let local_point = |x: f32, y: f32| {
            LPARAM(((y * scale).round() as isize) << 16 | (x * scale).round() as isize)
        };
        let render = |app: &mut App, scroll, filename: &str| -> Result<()> {
            let mut layout = ResetHoverLayout::default();
            capture_render(app, W as u32, H as u32, &runtime.join(filename), || {
                layout = app.draw_reset_hover(scroll);
                Vec::new()
            })?;
            assert!(layout.list_max > 0.);
            app.reset_hover.scroll = scroll;
            app.reset_hover.update_layout(layout);
            Ok(())
        };
        render(self, 0., "rust-reset-card-verification.png")?;
        assert_eq!(self.reset_hover.layout.selected().unwrap().id, "0");
        render(self, 108., "rust-reset-card-scrolled-verification.png")?;
        let fourth = local_point(80., LIST_TOP + 4. * ROW - 108. + 15.);
        self.reset_hover_message(hwnd, WM_MOUSEMOVE, WPARAM(0), fourth);
        assert_eq!(self.reset_hover.hovered, Some(4));
        self.reset_hover_message(hwnd, WM_LBUTTONDOWN, WPARAM(0), fourth);
        self.reset_hover_message(hwnd, WM_LBUTTONUP, WPARAM(0), fourth);
        render(self, 108., "rust-reset-card-selected-verification.png")?;
        assert_eq!(self.reset_hover.layout.selected().unwrap().id, "4");
        assert!(self.reset_hover.layout.detail_max > 0.);
        let mut body = POINT {
            x: (80. * scale) as i32,
            y: ((self.reset_hover.layout.detail_top + 40.) * scale) as i32,
        };
        assert!(ClientToScreen(hwnd, &mut body).as_bool());
        let screen = LPARAM(((body.y as u16 as isize) << 16) | body.x as u16 as isize);
        self.reset_hover_message(
            hwnd,
            WM_MOUSEWHEEL,
            WPARAM((-120i16 as u16 as usize) << 16),
            screen,
        );
        assert!(self.reset_hover.detail_scroll > 0.);
        assert_eq!(self.reset_hover.scroll, 108.);
        let third = local_point(80., LIST_TOP + 3. * ROW - 108. + 15.);
        self.reset_hover_message(hwnd, WM_LBUTTONDOWN, WPARAM(0), third);
        self.reset_hover_message(hwnd, WM_LBUTTONUP, WPARAM(0), third);
        render(
            self,
            108.,
            "rust-reset-card-other-selection-verification.png",
        )?;
        // Row 3 is partially clipped at the top. Only the visibly rendered portion is interactive.
        assert_eq!(self.reset_hover.layout.selected().unwrap().id, "3");
        assert_eq!(self.reset_hover.detail_scroll, 0.);
        self.reset_hover.hide();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn list_scroll_and_event_types() {
        assert_eq!(scroll_at(0., -120, 200.), 32.);
        assert_eq!(scroll_at(190., -120, 200.), 200.);
        assert_eq!(scroll_at(10., 120, 200.), 0.);
        let mut e = crate::reset_notice::DynamicEvent {
            kind: "banked".into(),
            ..Default::default()
        };
        assert_eq!(event_title(&e, true), "Banked 相关公告");
        e.observed = true;
        assert_eq!(event_title(&e, true), "已观测 Banked 重置");
    }
    #[test]
    fn divin_activity_includes_current_reset_card() {
        let view = crate::reset_notice::View {
            current: Some(crate::reset_notice::Notice {
                id: "card".into(),
                kind: "reset_card".into(),
                announced_at: 100.,
                ..Default::default()
            }),
            ..Default::default()
        };
        let items = events(&view);
        assert_eq!(items.len(), 1);
        assert_eq!(event_title(&items[0], true), "重置卡发放预告");
    }
}
