use super::*;
use crate::antigravity::quota::{Bucket, View, Window};
use std::time::Duration;

pub(super) const SUMMARY_WIDTH: f32 = 83.;
pub(super) const SUMMARY_ROW_TOP: f32 = 4.;
pub(super) const SUMMARY_ROW_HEIGHT: f32 = 13.;
const CARD_WIDTH: f32 = 438.;
const LIST_TOP: f32 = 45.;
const FOOTER: f32 = 29.;
const ROW: f32 = 21.;
const GROUP_HEAD: f32 = 23.;
const GROUP_GAP: f32 = 5.;

fn available(bucket: Option<&Bucket>) -> Option<f64> {
    bucket.and_then(|value| value.remaining)
}

fn percent(remaining: Option<f64>) -> String {
    remaining
        .map(|v| format!("{:.0}%", v * 100.))
        .unwrap_or_else(|| "—".into())
}

fn tone(remaining: f64) -> u32 {
    if remaining < 0.25 {
        0xf58181
    } else if remaining < 0.5 {
        ORANGE
    } else if remaining < 0.75 {
        0x71aaf0
    } else {
        GREEN
    }
}

fn content_height(view: &View) -> f32 {
    if view.groups.is_empty() {
        return 36.;
    }
    view.groups
        .iter()
        .map(|group| GROUP_HEAD + ROW * group.buckets.len() as f32 + GROUP_GAP)
        .sum()
}

impl Painter {
    unsafe fn small_quota_progress(
        &self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        value: Option<f64>,
    ) {
        self.fill(rect(x, y, width, height), 0x46555f, height / 2.);
        if let Some(value) = value.filter(|value| *value > 0.) {
            let amount = (width * value as f32).max(1.).min(width);
            self.fill(rect(x, y, amount, height), tone(value), amount.min(height) / 2.);
        }
    }

    pub(super) unsafe fn compact_quota_row(
        &self,
        x: f32,
        index: usize,
        period: &str,
        remaining: Option<f64>,
        reset_fraction: Option<f64>,
        stale: bool,
    ) {
        let center = SUMMARY_ROW_TOP + (index as f32 + 0.5) * SUMMARY_ROW_HEIGHT;
        self.label(period, rect(x + 3., center - 6., 15., 12.), 8.5, MUTED, false);
        self.right_label(&percent(remaining), rect(x + 19., center - 6., 23., 12.), 9.,
            if stale { MUTED } else { TEXT });
        self.small_quota_progress(x + 46., center - 3.5, 22., 7., remaining);
        for segment in 0..18 {
            let angle = segment as f32 * std::f32::consts::TAU / 18. - std::f32::consts::FRAC_PI_2;
            self.circle(
                x + 75. + angle.cos() * 3.4, center + angle.sin() * 3.4, 0.72,
                if reset_fraction.is_some_and(|fraction| (segment as f64 / 18.) < fraction) {
                    0x7daaff
                } else {
                    0x52636f
                },
            );
        }
    }

    pub(super) unsafe fn ag_quota_summary(&self, view: &View, x: f32) {
        let at = now();
        for (index, window) in [Window::FiveHours, Window::Weekly].into_iter().enumerate() {
            let bucket = view.gemini(window);
            let share = bucket
                .and_then(|v| v.reset)
                .zip(window.seconds())
                .map(|(reset, seconds)| ((reset - at) / seconds).clamp(0., 1.));
            self.compact_quota_row(x, index, window.label(), available(bucket), share, view.stale);
        }
    }
}

pub(super) struct QuotaHover {
    pub window: HWND,
    candidate: Option<(HWND, Instant)>,
    owner: HWND,
    last_inside: Instant,
    height: f32,
    scroll: f32,
    max_scroll: f32,
    checked_at: Option<f64>,
    stale: bool,
    error: Option<String>,
}
impl QuotaHover {
    pub(super) unsafe fn new(owner: HWND) -> Result<Self> {
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("Antigravity Model Quotas"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner,
            None,
            GetModuleHandleW(None)?,
            None,
        )?;
        Ok(Self {
            window,
            owner: HWND::default(),
            candidate: None,
            last_inside: Instant::now(),
            height: 110.,
            scroll: 0.,
            max_scroll: 0.,
            checked_at: None,
            stale: false,
            error: None,
        })
    }
    unsafe fn hide(&mut self) {
        self.candidate = None;
        if !self.owner.is_invalid() {
            let _ = ShowWindow(self.window, SW_HIDE);
        }
        self.owner = HWND::default();
        self.scroll = 0.;
    }
    pub(super) unsafe fn detach(&mut self, removed: HWND) {
        if self.owner == removed {
            self.hide();
        } else if self.candidate.is_some_and(|(window, _)| window == removed) {
            self.candidate = None;
        }
    }
    unsafe fn show(&mut self, owner: HWND, area: D2D_RECT_F, view: &View) {
        let scale = GetDpiForWindow(owner).max(96) as f32 / 96.;
        let scaled = |v: f32| (v * scale).round() as i32;
        let mut origin = POINT::default();
        if !ClientToScreen(owner, &mut origin).as_bool() {
            return;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(
            MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
        .as_bool()
        {
            return;
        }
        let work = info.rcWork;
        let width = scaled(CARD_WIDTH);
        let above = origin.y + scaled(area.top) - 4;
        let below = origin.y + scaled(area.bottom) + 4;
        let available_below = work.bottom - below;
        let available_above = above - work.top;
        let height = scaled((LIST_TOP + FOOTER + content_height(view)).min(350.))
            .min(available_below.max(available_above));
        if height < scaled(100.) {
            return;
        }
        let x = (origin.x + scaled(area.right) - width)
            .clamp(work.left, (work.right - width).max(work.left));
        let y = if available_below >= height {
            below
        } else {
            above - height
        };
        let owner_changed = self.owner != owner;
        self.height = height as f32 / scale;
        self.max_scroll = (content_height(view) - (self.height - LIST_TOP - FOOTER)).max(0.);
        self.scroll = if owner_changed {
            0.
        } else {
            self.scroll.min(self.max_scroll)
        };
        self.checked_at = view.checked_at;
        self.stale = view.stale;
        self.error = view.error.clone();
        App::round_window(self.window, width, height, scaled(13.));
        if SetWindowPos(
            self.window,
            HWND_TOP,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
        )
        .is_ok()
        {
            self.owner = owner;
            let _ = InvalidateRect(self.window, None, false);
        }
    }
}

impl App {
    pub(super) unsafe fn update_ag_quota_hover(&mut self, view: &View) {
        if self.hidden || !self.settings.antigravity_enabled {
            self.ag_quota_hover.hide();
            return;
        }
        let now = Instant::now();
        let mut pointer = POINT::default();
        if GetCursorPos(&mut pointer).is_err() {
            return;
        }
        let over = WindowFromPoint(pointer);
        let hover = &mut self.ag_quota_hover;
        if !hover.owner.is_invalid()
            && (!IsWindow(hover.owner).as_bool() || !IsWindowVisible(hover.owner).as_bool())
        {
            hover.hide();
        }
        if over == hover.window && !hover.owner.is_invalid() {
            hover.last_inside = now;
            if view.checked_at != hover.checked_at || view.stale != hover.stale || view.error != hover.error {
                hover.checked_at = view.checked_at;
                hover.stale = view.stale;
                hover.error = view.error.clone();
                let _ = InvalidateRect(hover.window, None, false);
            }
            return;
        }
        let target = self.bar_area_at(pointer, |hit| *hit == Hit::AntigravityQuota);
        let hover = &mut self.ag_quota_hover;
        if let Some((over, area)) = target {
            hover.last_inside = now;
            if hover
                .candidate
                .is_none_or(|(candidate, _)| candidate != over)
            {
                hover.candidate = Some((over, now));
            }
            if hover
                .candidate
                .is_some_and(|(_, since)| now.duration_since(since) >= Duration::from_millis(380))
                && (hover.owner != over
                    || hover.checked_at != view.checked_at
                    || hover.stale != view.stale
                    || hover.error != view.error)
            {
                hover.show(over, area, view);
            }
        } else if now.duration_since(hover.last_inside) >= Duration::from_millis(320) {
            hover.hide();
        }
    }

    pub(super) unsafe fn draw_ag_quota_hover(&self, view: &View, height: f32, scroll: f32) {
        let p = &self.painter;
        let zh = crate::locale::chinese();
        p.fill(rect(0., 0., CARD_WIDTH, height), 0x243139, 10.);
        p.border(rect(0.5, 0.5, CARD_WIDTH - 1., height - 1.), 0x526a76, 10.);
        p.source_badge(Provider::Antigravity, rect(14., 10., 24., 24.), 26., SourceBadgeStyle::Standard);
        p.label(
            if zh {
                "Antigravity 模型额度"
            } else {
                "Antigravity model quotas"
            },
            rect(45., 8., 255., 27.),
            13.,
            TEXT,
            false,
        );
        p.right_label(
            if zh { "剩余额度" } else { "Remaining" },
            rect(316., 8., 102., 27.),
            10.,
            MUTED,
        );
        p.line(15., 39., CARD_WIDTH - 15., 39., 0x415560, 1.);
        let list_height = (height - LIST_TOP - FOOTER).max(0.);
        p.target.PushAxisAlignedClip(
            &rect(10., LIST_TOP, CARD_WIDTH - 20., list_height),
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let mut y = LIST_TOP - scroll;
        let at = now();
        if view.groups.is_empty() {
            p.label(
                if zh {
                    "暂未读到额度"
                } else {
                    "Quota information unavailable"
                },
                rect(20., y, CARD_WIDTH - 40., 31.),
                11.,
                MUTED,
                false,
            );
        }
        for group in &view.groups {
            let h = GROUP_HEAD + ROW * group.buckets.len() as f32;
            if y + h >= LIST_TOP && y <= LIST_TOP + list_height {
                p.fill(rect(14., y, CARD_WIDTH - 28., h), 0x1e2b31, 5.);
                p.label(
                    &group.name,
                    rect(23., y, CARD_WIDTH - 46., GROUP_HEAD),
                    11.,
                    TEXT,
                    false,
                );
                for (index, bucket) in group.buckets.iter().enumerate() {
                    let row = y + GROUP_HEAD + index as f32 * ROW;
                    let period = if bucket.window == Window::Other {
                        bucket.label.as_str()
                    } else {
                        bucket.window.label()
                    };
                    p.label(period, rect(23., row, 86., ROW), 10., MUTED, false);
                    p.right_label(
                        &percent(bucket.remaining),
                        rect(112., row, 42., ROW),
                        10.,
                        TEXT,
                    );
                    p.small_quota_progress(166., row + 8., 72., 5., bucket.remaining);
                    let reset = bucket
                        .reset
                        .map(|reset| {
                            if reset <= at {
                                if zh {
                                    "等待刷新".into()
                                } else {
                                    "Waiting for refresh".into()
                                }
                            } else {
                                let local = chrono::DateTime::from_timestamp(reset as i64, 0)
                                    .map(|time| {
                                        time.with_timezone(&chrono::Local)
                                            .format("%m-%d %H:%M")
                                            .to_string()
                                    })
                                    .unwrap_or_default();
                                format!("{} · {}", crate::telemetry::countdown(reset, at), local)
                            }
                        })
                        .unwrap_or_else(|| "—".into());
                    p.right_label(&reset, rect(246., row, 168., ROW), 10., MUTED);
                }
            }
            y += h + GROUP_GAP;
        }
        p.target.PopAxisAlignedClip();
        let max_scroll = (content_height(view) - list_height).max(0.);
        if max_scroll > 0. {
            let track = list_height;
            let thumb = (track * track / (track + max_scroll)).max(18.);
            let y = LIST_TOP + (track - thumb) * scroll / max_scroll;
            p.fill(rect(CARD_WIDTH - 9., y, 3., thumb), 0x728b99, 1.5);
        }
        let format_stamp = |time: chrono::DateTime<chrono::Utc>| {
            let local = time.with_timezone(&chrono::Local);
            if local.date_naive() == chrono::Local::now().date_naive() {
                local.format("%H:%M:%S").to_string()
            } else {
                local.format("%m-%d %H:%M").to_string()
            }
        };
        let footer = if let Some(stamp) = (view.source
            == crate::antigravity::quota::Source::PowertoolsCache
            && view.error.is_none())
        .then(|| {
            view.checked_at
                .and_then(|time| chrono::DateTime::from_timestamp(time as i64, 0))
                .map(format_stamp)
        })
        .flatten()
        {
            if view.stale {
                if zh {
                    format!("Powertools 缓存（旧数据 {stamp}）")
                } else {
                    format!("Powertools cache (stale {stamp})")
                }
            } else if zh {
                format!("Powertools 缓存（更新于 {stamp}）")
            } else {
                format!("Powertools cache (updated {stamp})")
            }
        } else if view.stale {
            if zh {
                "额度更新失败 · 显示上次结果"
            } else {
                "Update failed · Last available quota"
            }
            .into()
        } else if let Some(time) = view
            .checked_at
            .and_then(|time| chrono::DateTime::from_timestamp(time as i64, 0))
        {
            let time = time.with_timezone(&chrono::Local).format("%H:%M:%S");
            if zh {
                format!("{} · 更新于 {time}", view.source.label(zh))
            } else {
                format!("{} · Updated {time}", view.source.label(zh))
            }
        } else if view.requires_bridge_auth() {
            if zh { "需开启 Powertools 额度缓存以显示额度" }
            else { "Enable Powertools quota cache to display quotas" }
            .into()
        } else if view.error.is_some() {
            if zh { "本地额度读取失败" } else { "Local quota read failed" }.into()
        } else {
            if zh {
                "正在等待读取本地 API"
            } else {
                "Waiting for the local API"
            }
            .into()
        };
        p.line(
            15.,
            height - FOOTER + 2.,
            CARD_WIDTH - 15.,
            height - FOOTER + 2.,
            0x415560,
            1.,
        );
        p.label(
            &footer,
            rect(15., height - FOOTER + 3., CARD_WIDTH - 30., FOOTER - 4.),
            10.,
            if view.error.is_some() { ORANGE } else { MUTED },
            false,
        );
    }

    pub(super) unsafe fn ag_quota_hover_message(
        &mut self,
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        _: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEWHEEL => {
                let hover = &mut self.ag_quota_hover;
                hover.scroll = (hover.scroll - ((wparam.0 >> 16) as i16 as f32 / 120.) * ROW * 2.)
                    .clamp(0., hover.max_scroll);
                let _ = InvalidateRect(hwnd, None, false);
                Some(LRESULT(0))
            }
            WM_PAINT => {
                let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut bounds = RECT::default();
                let _ = GetClientRect(hwnd, &mut bounds);
                if self.painter.target.BindDC(dc, &bounds).is_ok() {
                    let view = self.snapshot().antigravity_quota;
                    let hover = &mut self.ag_quota_hover;
                    hover.max_scroll =
                        (content_height(&view) - (hover.height - LIST_TOP - FOOTER)).max(0.);
                    hover.scroll = hover.scroll.min(hover.max_scroll);
                    let (height, scroll) = (hover.height, hover.scroll);
                    self.painter.target.SetDpi(96. * scale, 96. * scale);
                    self.painter.target.BeginDraw();
                    self.draw_ag_quota_hover(&view, height, scroll);
                    let _ = self.painter.target.EndDraw(None, None);
                }
                let _ = EndPaint(hwnd, &paint);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

pub(super) unsafe fn verify_layout(app: &App, paths: &Paths) -> Result<()> {
    use crate::antigravity::quota::Group;
    let bucket = |window, remaining| Bucket {
        window,
        remaining: Some(remaining),
        label: String::new(),
        reset: Some(now() + 3900.),
    };
    let view = View {
        checked_at: Some(now()),
        groups: vec![
            Group {
                name: "Gemini Models".into(),
                buckets: vec![
                    bucket(Window::FiveHours, 0.43),
                    bucket(Window::Weekly, 0.15),
                ],
            },
            Group {
                name: "Claude and GPT models".into(),
                buckets: vec![bucket(Window::FiveHours, 1.), bucket(Window::Weekly, 1.)],
            },
            Group {
                name: "Gemini 4 Argon".into(),
                buckets: vec![bucket(Window::Weekly, 0.55)],
            },
        ],
        stale: false,
        error: None,
        source: crate::antigravity::quota::Source::LocalApi,
    };
    let height = LIST_TOP + FOOTER + content_height(&view);
    assert!(height <= 350.);
    capture_render(
        app,
        SUMMARY_WIDTH as u32,
        34,
        &paths
            .runtime
            .join("rust-antigravity-gemini-quota-summary.png"),
        || {
            app.painter.target.Clear(Some(&color(BG)));
            app.painter.ag_quota_summary(&view, 0.);
            Vec::new()
        },
    )?;
    capture_render(
        app,
        CARD_WIDTH as u32,
        height as u32,
        &paths.runtime.join("rust-antigravity-quota-hover.png"),
        || {
            app.draw_ag_quota_hover(&view, height, 0.);
            Vec::new()
        },
    )?;
    Ok(())
}
