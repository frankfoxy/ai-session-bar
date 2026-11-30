use super::*;
use crate::push::{self, Channel, Event, Status};
use std::time::Duration;

const RESET_LEDGER: &str = "push-quota-reminders.json";
const PUSH_HEIGHT: i32 = 715;
const FIELD_Y: [i32; 7] = [91, 181, 218, 295, 390, 424, 458];
const FIELD_HELP: [&str; 7] = ["SCT…", "https://open.feishu.cn/open-apis/bot/v2/hook/…", "",
    "https://antigravity.google.com/r/…", "cli_…", "", "ou_…"];

pub(super) struct Form {
    config: push::Settings,
    fields: [HWND; 7],
    note: String,
    error: bool,
}

impl Form {
    unsafe fn input(&self, index: usize) -> String {
        let mut text = [0u16; 512];
        let len = GetWindowTextW(self.fields[index], &mut text).max(0) as usize;
        String::from_utf16_lossy(&text[..len]).trim().to_owned()
    }

    unsafe fn credentials(&self) -> push::Credentials {
        push::Credentials {
            send_key: self.input(0), webhook: self.input(1), signing_secret: self.input(2),
            app: push::feishu_reply::Credentials {
                app_id: self.input(4), secret: self.input(5), recipient: self.input(6),
            },
        }
    }
}

fn field_error(error: &str, zh: bool) -> &'static str {
    match (error, zh) {
        ("send_key", true) => "请输入以 SCT 开头的 Server酱 Turbo SendKey。",
        ("send_key", false) => "Enter a ServerChan Turbo SendKey beginning with SCT.",
        ("webhook", true) => "请输入飞书群自定义机器人的 HTTPS Webhook。",
        ("webhook", false) => "Enter the HTTPS webhook URL of a Feishu custom group bot.",
        (_, true) => "请检查飞书签名密钥。",
        (_, false) => "Check the Feishu signing secret.",
    }
}

fn status_text(status: Status, zh: bool) -> (String, u32) {
    let text = match (status, zh) {
        (Status::Idle, _) => return (String::new(), MUTED),
        (Status::Sending, true) => return ("正在发送测试…".into(), MUTED),
        (Status::Sending, false) => return ("Sending test…".into(), MUTED),
        (Status::Accepted, true) => return ("服务已接收 · 请查看手机".into(), GREEN),
        (Status::Accepted, false) => return ("Accepted by service · check your phone".into(), GREEN),
        (Status::Rejected(19021), true) => "签名校验失败，请检查密钥和系统时间。".into(),
        (Status::Rejected(19021), false) => "Signature rejected. Check the secret and system clock.".into(),
        (Status::Rejected(19022), true) => "飞书拒绝当前网络的 IP 地址。".into(),
        (Status::Rejected(19022), false) => "Feishu rejected the sender IP address.".into(),
        (Status::Rejected(19024), true) => "请检查机器人的关键词设置，例如 Session Bar。".into(),
        (Status::Rejected(19024), false) => "Check the bot's required keyword, for example Session Bar.".into(),
        (Status::Rejected(code), true) => format!("服务拒绝发送（代码 {code}）"),
        (Status::Rejected(code), false) => format!("Service rejected the message (code {code})"),
        (Status::Http(code), true) => format!("请求失败（HTTP {code}）"),
        (Status::Http(code), false) => format!("Request failed (HTTP {code})"),
        (Status::InvalidResponse, true) => "服务响应格式无法识别。".into(),
        (Status::InvalidResponse, false) => "Unrecognized push response.".into(),
        (Status::Connection, true) => "发送失败，请检查网络和渠道配置。".into(),
        (Status::Connection, false) => "Send failed. Check the connection and channel settings.".into(),
        (Status::QueueFull, true) => "发送队列已满，请稍后重试。".into(),
        (Status::QueueFull, false) => "Send queue full. Try again shortly.".into(),
    };
    (text, ORANGE)
}

impl App {
    pub(super) unsafe fn open_push_settings(&mut self) -> Result<()> {
        if self.push_form.is_some() { return Ok(()); }
        let zh = crate::locale::chinese();
        let config = self.settings.push.clone();
        let stored = config.credentials();
        let instance = config.antigravity_instance.as_deref().map(push::antigravity_instance_url).unwrap_or_default();
        let mut form = Form {
            config,
            fields: [HWND::default(); 7],
            note: if stored.is_err() {
                if zh { "当前 Windows 用户无法读取凭证，请重新填写。" }
                else { "This Windows user cannot read the saved credentials. Enter them again." }.into()
            } else { String::new() },
            error: stored.is_err(),
        };
        let values = stored.unwrap_or_default();
        let module = GetModuleHandleW(None)?;
        for (index, value) in [values.send_key, values.webhook, values.signing_secret, instance,
            values.app.app_id, values.app.secret, values.app.recipient].iter().enumerate() {
            let text = wide(value);
            let style = ES_AUTOHSCROLL | if index < 3 || index == 5 { ES_PASSWORD } else { 0 };
            let field = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style as u32),
                0, 0, 1, 1, self.popup, HMENU((114 + index) as isize as *mut _), module, None);
            let field = match field {
                Ok(field) => field,
                Err(error) => {
                    for field in form.fields.into_iter().filter(|field| !field.is_invalid()) { let _ = DestroyWindow(field); }
                    return Err(error.into());
                }
            };
            form.fields[index] = field;
            let _ = SetWindowTheme(field, w!("DarkMode_CFD"), PCWSTR::null());
            let _ = SendMessageW(field, WM_SETFONT, WPARAM(self.edit_font.0 as usize), LPARAM(1));
            let _ = SendMessageW(field, EM_SETLIMITTEXT, WPARAM(511), LPARAM(0));
            let hint = wide(FIELD_HELP[index]);
            let _ = SendMessageW(field, EM_SETCUEBANNER, WPARAM(0), LPARAM(hint.as_ptr() as isize));
        }
        let _ = ShowWindow(self.edit, SW_HIDE);
        let _ = ShowWindow(self.combo, SW_HIDE);
        self.push_form = Some(form);
        self.popup_size = [560, PUSH_HEIGHT];
        self.popup_layout = None;
        self.place_popup();
        let _ = SetFocus(self.popup);
        Ok(())
    }

    pub(super) unsafe fn close_push_form(&mut self) {
        if let Some(form) = self.push_form.take() {
            for field in form.fields { let _ = DestroyWindow(field); }
        }
    }

    pub(super) unsafe fn back_from_push(&mut self) {
        self.close_push_form();
        self.popup_size = [560, PREFERENCES_HEIGHT];
        self.popup_layout = None;
        self.place_popup();
        let _ = ShowWindow(self.edit, SW_SHOW);
        let _ = ShowWindow(self.combo, SW_SHOW);
        let _ = SetFocus(self.popup);
    }

    pub(super) unsafe fn place_push_fields(&self) {
        if let Some(form) = &self.push_form {
            let px = |value: i32| (value as f32 * self.dpi).round() as i32;
            for (field, y) in form.fields.into_iter().zip(FIELD_Y) {
                let _ = MoveWindow(field, px(187), px(y+4), px(245), px(23), true);
            }
        }
    }

    pub(super) unsafe fn draw_push_settings(&self, width: f32) -> Vec<Area> {
        let form = self.push_form.as_ref().unwrap();
        let p = &self.painter;
        let zh = crate::locale::chinese();
        let mut hits = Vec::new();
        let mut button = |hit: Hit, bounds: D2D_RECT_F, label: &str, tone: u32| {
            p.fill(bounds, tone, 6.);
            if self.hover.as_ref() == Some(&hit) { p.border(bounds, 0x627c83, 6.); }
            p.label(label, rect(bounds.left+10., bounds.top, bounds.right-bounds.left-17., bounds.bottom-bounds.top), 11., TEXT, false);
            hits.push(Area { hit, r: bounds });
        };
        button(Hit::PushBack, rect(16., 10., 61., 28.), if zh {"‹ 返回"} else {"‹ Back"}, 0x303c43);
        p.label(if zh {"消息提醒"} else {"Message notifications"}, rect(91., 10., 300., 28.), 14., TEXT, false);
        let feishu_label = match (form.config.feishu_reply, zh) {
            (true, true) => "应用机器人优先",
            (true, false) => "Application bot takes priority",
            (false, true) => "群机器人",
            (false, false) => "Group bot",
        };
        for (channel, top, subtitle) in [(Channel::Wechat, 49., "Server酱 Turbo"), (Channel::Feishu, 140., feishu_label)] {
            let index = channel.index();
            p.fill(rect(16., top, width-32., if channel == Channel::Wechat {87.} else {127.}), 0x29343a, 7.);
            p.label(channel.name(zh), rect(28., top+5., 70., 30.), 13., TEXT, false);
            p.label(subtitle, rect(100., top+5., 240., 30.), 11., MUTED, false);
            p.toggle(width-63., top+12., form.config.enabled[index]);
            let test = match (channel == Channel::Feishu && form.config.feishu_reply, zh) {
                (true, true) => "测试私聊",
                (true, false) => "Test DM",
                (false, true) => "发送测试",
                (false, false) => "Send test",
            };
            button(Hit::PushTest(channel), rect(width-114., top+44., 84., 29.), test, 0x364951);
            let (text, color) = status_text(self.push_service.as_ref().map_or(Status::Idle, |service| service.status(channel)), zh);
            p.label(&text, rect(28., if channel == Channel::Wechat {119.} else {244.}, 400., 18.), 10., color, false);
        }
        button(Hit::PushSave, rect(width-111., 669., 93., 31.), if zh {"保存"} else {"Save"}, 0x325347);
        drop(button);
        for (channel, top) in [(Channel::Wechat, 49.), (Channel::Feishu, 140.)] {
            hits.push(Area { hit: Hit::PushToggle(channel), r: rect(width-75., top+4., 49., 32.) });
        }
        for (index, label) in ["SendKey", "Webhook", if zh {"签名密钥（可选）"} else {"Signing secret (optional)"},
            if zh {"Antigravity 远程实例"} else {"Antigravity remote instance"},
            "App ID", "App Secret", "Open ID"].into_iter().enumerate() {
            let y = FIELD_Y[index] as f32;
            p.label(label, rect(28., y, 148., 29.), 11., MUTED, false);
            p.border(rect(181., y, 257., 29.), 0x4a6169, 5.);
        }
        p.line(20., 279., width-20., 279., 0x3f535b, 1.);
        p.label(if zh {"可选 · 粘贴官方远程网页上这台电脑的链接"} else {"Optional · Paste this computer's link from Antigravity Remote Control"},
            rect(28., 329., width-56., 18.), 10., MUTED, false);
        p.line(20., 349., width-20., 349., 0x3f535b, 1.);
        p.label(if zh {"飞书私聊通知与会话回复"} else {"Feishu DM notifications and session replies"},
            rect(24., 355., 350., 31.), 12., TEXT, false);
        p.toggle(width-63., 362., form.config.feishu_reply);
        hits.push(Area { hit: Hit::PushReplyToggle, r: rect(width-75., 355., 49., 32.) });
        use push::feishu_reply::Listening;
        let state = self.push_service.as_ref().map_or(Listening::Disabled, |service| service.reply_status());
        let (text, color) = match (state, zh) {
            (Listening::Disabled, true) => ("应用机器人 · 保存后连接", MUTED),
            (Listening::Disabled, false) => ("Application bot · Save to connect", MUTED),
            (Listening::MissingSdk, true) => ("飞书 SDK 未安装 · 请见 README", ORANGE),
            (Listening::MissingSdk, false) => ("Feishu SDK missing · See README", ORANGE),
            (Listening::Starting, true) => ("正在启动接收服务…", MUTED),
            (Listening::Starting, false) => ("Starting the listener…", MUTED),
            (Listening::Pairing, true) => ("在机器人私聊里发 /whoami，复制 Open ID 到这里", MUTED),
            (Listening::Pairing, false) => ("Send /whoami to the bot in a DM, then paste the Open ID here", MUTED),
            (Listening::Configured, true) => ("私聊通知已启用 · 直接回复最近通知，或引用指定通知", GREEN),
            (Listening::Configured, false) => ("DM is on · Reply to the latest notice or quote a specific one", GREEN),
            (Listening::Interrupted, true) => ("接收服务未就绪 · 请检查 Node.js 和应用配置", ORANGE),
            (Listening::Interrupted, false) => ("Listener unavailable · Check Node.js and app configuration", ORANGE),
        };
        p.label(text, rect(28., 488., width-48., 28.), 10., color, false);
        p.line(20., 525., width-20., 525., 0x3f535b, 1.);
        p.label(if zh {"提醒事件"} else {"Events"}, rect(24., 532., 260., 29.), 12., TEXT, false);
        for event in Event::ALL {
            let index = event.index();
            let x = if index % 2 == 0 { 24. } else { 287. };
            let y = 559. + (index/2) as f32*31.;
            p.toggle(x, y+7., form.config.events[index]);
            p.label(event.name(zh), rect(x+46., y, 206., 30.), 11., TEXT, false);
            hits.push(Area { hit: Hit::PushEvent(event), r: rect(x, y, 239., 30.) });
        }
        p.toggle(24., 629., form.config.include_title);
        p.label(if zh {"推送中包含会话名称"} else {"Include the chat title"}, rect(70., 621., 380., 30.), 11., TEXT, false);
        hits.push(Area { hit: Hit::PushTitle, r: rect(24., 621., 425., 30.) });
        if !form.note.is_empty() {
            p.label(&form.note, rect(20., 662., width-147., 41.), 10., if form.error { ORANGE } else { GREEN }, false);
        }
        hits
    }

    pub(super) unsafe fn apply_push_settings(&mut self) {
        let Some(form) = &mut self.push_form else { return; };
        let zh = crate::locale::chinese();
        let mut config = form.config.clone();
        let credentials = form.credentials();
        if (config.feishu_reply || !credentials.app.empty()) && !credentials.app.valid() {
            form.note = if zh {"检查 App ID、App Secret 和 Open ID。"}
                else {"Check the App ID, App Secret and Open ID."}.into();
            form.error = true;
            return;
        }
        let remote = form.input(3);
        config.antigravity_instance = if remote.is_empty() {
            None
        } else if let Some(instance) = push::parse_antigravity_instance(&remote) {
            Some(instance.to_owned())
        } else {
            form.note = if zh {"请粘贴 Antigravity 官方远程实例链接。"}
                else {"Paste an official Antigravity Remote Control instance URL."}.into();
            form.error = true;
            return;
        };
        for (channel, filled) in [
            (Channel::Wechat, !credentials.send_key.is_empty()),
            (Channel::Feishu, !credentials.webhook.is_empty() || !credentials.signing_secret.is_empty()),
        ] {
            if config.enabled[channel.index()] || filled {
                if let Err(error) = credentials.validate(channel) {
                    form.note = field_error(error, zh).into(); form.error = true; return;
                }
            }
        }
        let mut next = self.settings.clone();
        let result = config.set_credentials(&credentials).and_then(|_| {
            next.push = config.clone();
            self.write_settings(&next)
        });
        let form = self.push_form.as_mut().unwrap();
        form.error = result.is_err();
        if result.is_err() {
            form.note = if zh {"保存失败，请检查 Windows 凭证存储和设置文件。"} else {"Save failed. Check Windows credential storage and settings."}.into();
            return;
        }
        self.settings = next;
        if let Some(draft) = &mut self.preferences_draft { draft.push = config.clone(); }
        if !self.testing {
            if let Some(service) = &self.push_service { service.configure(&config, credentials); }
        }
        self.push_watch = push::Watch::default();
        form.note = if zh {"已保存"} else {"Saved"}.into();
    }

    pub(super) unsafe fn test_push(&mut self, channel: Channel) {
        let Some(form) = &mut self.push_form else { return; };
        let credentials = form.credentials();
        let zh = crate::locale::chinese();
        let app_bot = channel == Channel::Feishu && form.config.feishu_reply;
        if app_bot && !credentials.app.ready() {
            form.error = true;
            form.note = if zh {"请填好 App ID、App Secret 和 Open ID。"}
                else {"Enter the App ID, App Secret, and Open ID."}.into();
            return;
        }
        if let Err(error) = if app_bot { Ok(()) } else { credentials.validate(channel) } {
            form.error = true; form.note = field_error(error, zh).into(); return;
        }
        form.error = false;
        form.note.clear();
        if let Some(service) = &self.push_service {
            service.test(channel, credentials, app_bot, zh);
        } else if !self.testing {
            form.error = true;
            form.note = if zh {"消息提醒服务不可用。"} else {"The message notification service is unavailable."}.into();
        }
    }

    pub(super) fn toggle_push_channel(&mut self, channel: Channel) {
        if let Some(form) = &mut self.push_form { form.config.enabled[channel.index()] ^= true; }
    }

    pub(super) fn toggle_push_event(&mut self, event: Event) {
        if let Some(form) = &mut self.push_form { form.config.events[event.index()] ^= true; }
    }

    pub(super) fn toggle_push_title(&mut self) {
        if let Some(form) = &mut self.push_form { form.config.include_title ^= true; }
    }

    pub(super) fn toggle_push_reply(&mut self) {
        if let Some(form) = &mut self.push_form { form.config.feishu_reply ^= true; }
    }

    pub(super) fn tick_push(&mut self, live: &crate::Shared) {
        let Some(service) = &self.push_service else { return; };
        let config = &self.settings.push;
        if (!config.feishu_reply && !config.enabled.iter().any(|&enabled| enabled)) || Instant::now() < self.push_due { return; }
        self.push_due = Instant::now() + Duration::from_secs(1);
        let at = now();
        let zh = crate::locale::chinese();
        let feeds = [
            (Provider::Codex, live.recent.loaded_at > 0. && !live.recent.stale, live.recent.rows.as_slice()),
            (Provider::Antigravity, live.antigravity_enabled && live.antigravity.available, live.antigravity.rows.as_slice()),
            (Provider::Claude, live.claude_enabled && live.claude.available, live.claude.rows.as_slice()),
        ];
        for (provider, _, rows) in feeds.into_iter().filter(|(_, available, _)| *available) {
            for (event, message) in self.push_watch.observe(provider, rows, at, config, &self.custom_tags, zh) {
                service.submit(event, message);
            }
        }
        if !config.events[Event::Quota.index()] { return; }
        let claude = live.claude.desktops.iter().find_map(|desktop|
            (!desktop.usage.is_empty()).then_some(desktop.usage.as_slice())).unwrap_or_default();
        for provider in Provider::ALL {
            for reset in quota_reset::upcoming(live, provider, claude, at) {
                if !self.push_reset_tracker.due(&reset) { continue; }
                let message = push::Message::quota(provider, &reset.countdown(at), reset.detail(at), zh);
                if service.submit(Event::Quota, message) {
                    self.push_reset_tracker.mark_delivered(&reset, at);
                    self.push_reset_tracker.save_to(&self.paths, RESET_LEDGER);
                }
            }
        }
    }

    pub(super) fn start_push(&mut self, actions: std::sync::mpsc::Sender<Action>) {
        self.push_service = push::Service::start(&self.settings.push, self.stop.clone(), self.paths.clone(), actions);
        self.push_reset_tracker = quota_reset::Tracker::load_from(&self.paths, RESET_LEDGER);
    }
}

pub(super) unsafe fn verify_push_panel(app: &mut App, paths: &Paths) -> Result<()> {
    app.close_popup();
    let initial = app.settings.push.clone();
    app.popup(Popup::Preferences)?;
    let entries = capture(app, Some(Popup::Preferences), 560, PREFERENCES_HEIGHT as u32,
        &paths.runtime.join("rust-push-extension.png"))?;
    assert!(entries.iter().any(|area| area.hit == Hit::PushSettings));
    app.hit(Hit::PushSettings);
    let form = app.push_form.as_ref().unwrap();
    for field in &form.fields[..3] {
        assert_ne!(SendMessageW(*field, EM_GETPASSWORDCHAR, WPARAM(0), LPARAM(0)).0, 0);
    }
    assert_ne!(SendMessageW(form.fields[5], EM_GETPASSWORDCHAR, WPARAM(0), LPARAM(0)).0, 0);
    let fields = form.fields;
    let entries = capture(app, Some(Popup::Preferences), 560, PUSH_HEIGHT as u32,
        &paths.runtime.join("rust-message-notifications.png"))?;
    for channel in Channel::ALL {
        assert!(entries.iter().any(|area| area.hit == Hit::PushTest(channel)));
    }
    assert!(entries.iter().any(|area| area.hit == Hit::PushReplyToggle));
    app.hit(Hit::PushToggle(Channel::Wechat));
    app.hit(Hit::PushSave);
    assert!(!app.settings.push.enabled[Channel::Wechat.index()]);
    SetWindowTextW(fields[0], w!("SCT_fixture123"))?;
    SetWindowTextW(fields[1], w!("https://open.feishu.cn/open-apis/bot/v2/hook/fake-fixture"))?;
    SetWindowTextW(fields[3], w!("https://antigravity.google.com/r/fixture-host?p=c%2Fignore"))?;
    SetWindowTextW(fields[4], w!("cli_0123456789abcdef"))?;
    SetWindowTextW(fields[5], w!("fixture_app_secret"))?;
    SetWindowTextW(fields[6], w!("ou_fixture_owner"))?;
    app.hit(Hit::PushReplyToggle);
    app.hit(Hit::PushToggle(Channel::Feishu));
    app.hit(Hit::PushEvent(Event::Quota));
    app.hit(Hit::PushSave);
    assert_eq!(app.settings.push.enabled, [true, true]);
    assert!(app.settings.push.events[Event::Quota.index()]);
    assert_eq!(app.settings.push.credentials()?.send_key, "SCT_fixture123");
    assert!(app.settings.push.feishu_reply);
    assert_eq!(app.settings.push.credentials()?.app.recipient, "ou_fixture_owner");
    assert_eq!(app.settings.push.antigravity_instance.as_deref(), Some("fixture-host"));
    app.hit(Hit::PushBack);
    assert!(fields.into_iter().all(|field| !IsWindow(field).as_bool()));
    assert!(app.push_form.is_none());
    app.settings.push = initial;
    app.close_popup();
    Ok(())
}
