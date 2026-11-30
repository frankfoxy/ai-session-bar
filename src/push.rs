//! Opt-in notifications through ServerChan and Feishu, with Codex replies in Feishu DMs.
mod http;
mod feishu_icons;
mod feishu_images;
mod feishu_markdown;
pub(crate) mod feishu_reply;

use crate::{data::Row, provider::Provider, replies::{ChatReader, Preview}, Paths, Stop};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use windows::{core::{w, PWSTR}, Win32::{Foundation::{LocalFree, HLOCAL}, Security::Cryptography::*}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel { Wechat, Feishu }

impl Channel {
    pub const ALL: [Self; 2] = [Self::Wechat, Self::Feishu];
    pub fn index(self) -> usize { self as usize }
    pub fn name(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::Wechat, true) => "微信", (Self::Wechat, false) => "WeChat",
            (Self::Feishu, true) => "飞书", (Self::Feishu, false) => "Feishu",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event { Waiting, Failed, Completed, Quota }

impl Event {
    pub const ALL: [Self; 4] = [Self::Waiting, Self::Failed, Self::Completed, Self::Quota];
    pub fn index(self) -> usize { self as usize }
    pub fn name(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::Waiting, true) => "需要你输入", (Self::Waiting, false) => "Needs your input",
            (Self::Failed, true) => "任务失败", (Self::Failed, false) => "Task failed",
            (Self::Completed, true) => "任务完成", (Self::Completed, false) => "Task completed",
            (Self::Quota, true) => "周额度即将复位", (Self::Quota, false) => "Weekly quota reset approaching",
        }
    }

    fn preview_label(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::Waiting, true) => "待输入", (Self::Waiting, false) => "Input needed",
            (Self::Failed, true) => "失败", (Self::Failed, false) => "Failed",
            (Self::Completed, true) => "完成", (Self::Completed, false) => "Done",
            (Self::Quota, true) => "周额度复位", (Self::Quota, false) => "Weekly reset",
        }
    }
}

fn preview_header(provider: Provider, event: Event, zh: bool) -> String {
    let source = match provider {
        Provider::Antigravity => "AG",
        _ => provider.label(),
    };
    format!("{source} {}", event.preview_label(zh))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: [bool; 2],
    pub events: [bool; 4],
    pub include_title: bool,
    pub feishu_reply: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_instance: Option<String>,
    protected: Vec<u8>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: [false; 2], events: [true, true, false, false], include_title: false,
            antigravity_instance: None, feishu_reply: false, protected: Vec::new() }
    }
}

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Credentials {
    pub send_key: String,
    pub webhook: String,
    pub signing_secret: String,
    pub app: feishu_reply::Credentials,
}

const FEISHU_WEBHOOK: &str = "https://open.feishu.cn/open-apis/bot/v2/hook/";
const AG_WEB: &str = "https://antigravity.google.com/";

pub fn antigravity_instance_url(id: &str) -> String {
    format!("{AG_WEB}r/{id}")
}

fn valid_instance(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn parse_antigravity_instance(url: &str) -> Option<&str> {
    let path = url.trim().strip_prefix(AG_WEB)?;
    // Google puts the selected browser account in the URL. The browser on
    // another device can assign a different index to the same account.
    let path = if let Some(scoped) = path.strip_prefix("u/") {
        let (account_index, rest) = scoped.split_once('/')?;
        if account_index.is_empty() || !account_index.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        rest
    } else {
        path
    };
    let path = path.strip_prefix("r/")?
        .split(['?', '#']).next()?.trim_end_matches('/');
    valid_instance(path).then_some(path)
}

impl Credentials {
    pub fn validate(&self, channel: Channel) -> std::result::Result<(), &'static str> {
        fn token(value: &str) -> bool {
            !value.is_empty() && value.len() <= 200
                && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        }
        match channel {
            Channel::Wechat => {
                if !self.send_key.strip_prefix("SCT").is_some_and(token) { return Err("send_key"); }
            }
            Channel::Feishu => {
                if !self.webhook.strip_prefix(FEISHU_WEBHOOK).is_some_and(token) { return Err("webhook"); }
                if self.signing_secret.len() > 256 || self.signing_secret.chars().any(char::is_control) {
                    return Err("signature");
                }
            }
        }
        Ok(())
    }
}

impl Settings {
    pub fn uses_feishu_app(&self, credentials: &Credentials) -> bool {
        self.feishu_reply && credentials.app.ready()
    }

    fn enabled_channel(&self, channel: Channel, credentials: &Credentials) -> bool {
        self.enabled[channel.index()]
            && (channel != Channel::Feishu || !self.uses_feishu_app(credentials))
            && credentials.validate(channel).is_ok()
    }

    pub fn credentials(&self) -> Result<Credentials> {
        if self.protected.is_empty() { return Ok(Credentials::default()); }
        ensure!(self.protected.len() <= 4096, "Invalid credential storage");
        let mut decoded = crypt(&self.protected, false)?;
        let result = serde_json::from_slice(&decoded).context("Cannot read push credentials");
        decoded.fill(0);
        result
    }
    pub fn set_credentials(&mut self, value: &Credentials) -> Result<()> {
        if value.send_key.is_empty() && value.webhook.is_empty() && value.signing_secret.is_empty() && value.app.empty() {
            self.protected.clear();
        } else {
            let mut payload = serde_json::to_vec(value)?;
            let result = crypt(&payload, true);
            payload.fill(0);
            self.protected = result?;
        }
        Ok(())
    }
}

fn crypt(input: &[u8], protect: bool) -> Result<Vec<u8>> {
    unsafe {
        let source = CRYPT_INTEGER_BLOB { cbData: input.len().try_into()?, pbData: input.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB::default();
        if protect {
            CryptProtectData(&source, w!("Codex Session Bar push"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        } else {
            CryptUnprotectData(&source, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        }
        let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = buffer.to_vec();
        if !protect { buffer.fill(0); }
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        Ok(result)
    }
}

fn feishu_sign(at: i64, secret: &str) -> Result<String> {
    let full = format!("{at}\n{secret}");
    let mut key = [0u8; 64];
    if full.len() <= key.len() {
        key[..full.len()].copy_from_slice(full.as_bytes());
    } else {
        key[..32].copy_from_slice(&Sha256::digest(full.as_bytes()));
    }
    let mut outer = Sha256::new();
    outer.update(key.map(|byte| byte ^ 0x5c));
    outer.update(Sha256::digest(key.map(|byte| byte ^ 0x36)));
    let digest = outer.finalize();
    unsafe {
        let flags = CRYPT_STRING(CRYPT_STRING_BASE64.0 | CRYPT_STRING_NOCRLF);
        let mut size = 0;
        CryptBinaryToStringW(&digest, flags, PWSTR::null(), &mut size).ok()?;
        let mut chars = vec![0u16; size as usize];
        CryptBinaryToStringW(&digest, flags, PWSTR(chars.as_mut_ptr()), &mut size).ok()?;
        Ok(String::from_utf16_lossy(&chars[..size as usize]).trim_end_matches('\0').to_owned())
    }
}

pub struct Message {
    title: String,
    detail: String,
    feishu_preview: Option<FeishuChat>,
    feishu_sections: Vec<Value>,
    feishu_answer: Option<(&'static str, String)>,
    feishu_link: Option<MobileLink>,
    chat: Option<ChatContext>,
    codex_completion: Option<(Option<f64>, Option<f64>)>,
    claude_completion: Option<(u64, f64)>,
}

struct FeishuChat {
    title: String,
    provider: Provider,
    status: &'static str,
    event: Event,
    zh: bool,
    machine: Option<String>,
    tags: Vec<crate::tags::Tag>,
}

#[derive(Clone, Copy, Default)]
struct FeishuCardOptions<'a> {
    icon: Option<&'a str>,
    reply: bool,
}

impl FeishuChat {
    fn color(&self) -> &'static str {
        match self.provider {
            Provider::Codex => "blue",
            Provider::Antigravity => "purple",
            Provider::Claude => "orange",
        }
    }

    fn labels(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.provider.label())
            .chain(self.machine.as_deref())
            .chain(self.tags.iter().map(|tag| tag.label.as_str()))
    }

    fn plain_header(&self) -> String {
        let labels = self.labels().collect::<Vec<_>>().join(" · ");
        format!("{}\n{labels}\n{}", self.title, self.status)
    }

    fn title_row(&self, icon: &str) -> Value {
        let text = json!({"tag":"div","text":{
            "tag":"plain_text","content":self.title,"text_size":"heading-2"
        }});
        let image = json!({"tag":"markdown","content":"\u{00a0}","text_size":"heading-2",
            "icon":{"tag":"custom_icon","img_key":icon}});
        let mut row = feishu_columns(vec![feishu_column(text, "weighted", "center"),
            feishu_column(image, "auto", "center")]);
        row["background_style"] = json!(format!("{}-100", self.color()));
        row
    }

    fn metadata(&self) -> Value {
        use crate::tags::Kind;
        let machine = self.machine.as_deref().into_iter().map(|name| feishu_chip(name, "neutral"));
        let tags = self.tags.iter().map(|tag| feishu_chip(&tag.label, match tag.kind {
            Kind::Project => "blue",
            Kind::Group => "purple",
            Kind::Custom => ["green", "orange", "red", "turquoise", "lime", "neutral"][tag.color % 6],
        }));
        let tags = machine.chain(tags).collect::<Vec<_>>().join(" ");
        let (label, color) = match self.event {
            Event::Completed => (if self.zh { "已完成" } else { "Done" }, "green"),
            Event::Waiting => (self.status, "orange"),
            Event::Failed => (self.status, "red"),
            Event::Quota => (self.status, "blue"),
        };
        let status = json!({"tag":"markdown","content":feishu_chip(&format!("● {label}"), color),"text_align":"right"});
        let mut columns = vec![feishu_column(
            json!({"tag":"markdown","content":if tags.is_empty() { "\u{00a0}" } else { &tags }}),
            "weighted", "top",
        )];
        columns.push(feishu_column(status, "auto", "top"));
        feishu_columns(columns)
    }
}

fn feishu_chip(text: &str, color: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<text_tag color='{color}'>{text}</text_tag>")
}

fn feishu_column(element: Value, width: &str, align: &str) -> Value {
    json!({"tag":"column","width":width,"weight":1,"vertical_align":align,"elements":[element]})
}

fn feishu_columns(columns: Vec<Value>) -> Value {
    json!({"tag":"column_set","flex_mode":"none","horizontal_spacing":"8px","columns":columns})
}

struct ChatContext {
    id: String,
    title: String,
    fallback_prompt: String,
    zh: bool,
}

struct MobileLink {
    label: &'static str,
    url: String,
}

impl ChatContext {
    fn mobile_link(&self, ag_instance: Option<&str>, claude_id: impl FnOnce(&str) -> Option<String>) -> Option<MobileLink> {
        let (direct, fallback, labels) = if let Some(id) = crate::antigravity::id(&self.id) {
            let direct = ag_instance.filter(|instance| valid_instance(instance))
                .map(|instance| format!("{}?p=c%2F{id}", antigravity_instance_url(instance)));
            (direct, AG_WEB, if self.zh { ["打开 Antigravity 会话", "打开 Antigravity 远程列表"] }
                else { ["Open Antigravity chat", "Open Antigravity remote list"] })
        } else if let Some(id) = crate::claude::id(&self.id) {
            (claude_id(id).map(|id| format!("https://claude.ai/code/{id}")), "https://claude.ai/code/sessions",
                if self.zh { ["在 Claude 打开会话", "打开 Claude 会话列表"] }
                else { ["Open chat in Claude", "Open Claude session list"] })
        } else {
            return None;
        };
        Some(match direct {
            Some(url) => MobileLink { label: labels[0], url },
            None => MobileLink { label: labels[1], url: fallback.into() },
        })
    }
}

const PROMPT_LIMIT: usize = 420;
const ANSWER_LIMIT: usize = 220;
const FEISHU_BODY_LIMIT: usize = 20_000;

impl Message {
    fn chat(provider: Provider, event: Event, chat_title: Option<&str>, zh: bool) -> Self {
        let chat_title = chat_title.map(|title| {
            title.split_whitespace().flat_map(|part| {
                part.chars().filter(|c| !c.is_control()).chain(std::iter::once(' '))
            }).map(|c| match c { '<' => '＜', '>' => '＞', c => c }).take(256).collect::<String>()
        });
        let chat_title = chat_title.as_deref().map(str::trim).filter(|title| !title.is_empty());
        let mut message = Self::plain(preview_header(provider, event, zh), String::new());
        if let Some(chat_title) = chat_title {
            message.title.push_str(" · ");
            message.title.extend(chat_title.chars().take(80));
        }
        let title = chat_title.unwrap_or(if zh { "会话通知" } else { "Session notification" });
        message.feishu_preview = Some(FeishuChat {
            title: title.into(), provider, status: event.preview_label(zh), event, zh, machine: None, tags: Vec::new(),
        });
        message
    }

    pub fn quota(provider: Provider, countdown: &str, detail: String, zh: bool) -> Self {
        Self::plain(format!("{} · {countdown}", preview_header(provider, Event::Quota, zh)), detail)
    }

    fn plain(title: String, detail: String) -> Self {
        Self { title, detail, feishu_preview: None, feishu_sections: Vec::new(), feishu_answer: None,
            feishu_link: None, chat: None, codex_completion: None, claude_completion: None }
    }

    fn add_exchange(&mut self, feishu: bool, read: impl FnOnce(&str) -> Option<(String, Preview)>) {
        let Some(chat) = self.chat.as_ref() else { return; };
        let (prompt, reply) = read(&chat.id).unwrap_or_else(|| (String::new(), Preview::Unavailable));
        let prompt = if prompt.trim().is_empty() && self.codex_completion.is_none() { &chat.fallback_prompt } else { &prompt };
        let answer = match &reply {
            Preview::Text(text) => text.as_str(),
            _ => "",
        };
        let labels = if chat.zh { ["最近提问", "最新回复"] } else { ["Last prompt", "Last answer"] };
        let fields = [(prompt.as_str(), PROMPT_LIMIT), (answer, ANSWER_LIMIT)];
        self.detail = labels.into_iter().zip(fields)
            .map(|(label, (text, limit))| (label, notification_excerpt(text, limit)))
            .filter(|(_, text)| !text.is_empty())
            .map(|(label, text)| format!("{label} · {text}"))
            .collect::<Vec<_>>().join("\n\n");
        if feishu {
            let image_label = if chat.zh { "查看图片" } else { "View image" };
            let prompt = feishu_markdown::excerpt(prompt, PROMPT_LIMIT, image_label);
            if !prompt.is_empty() {
                let label = if chat.zh { "💬 您的提问" } else { "💬 Your question" };
                self.feishu_sections.push(markdown_section(label, &prompt, None));
            }
            if !answer.trim().is_empty() {
                let label = if chat.zh { "💡 本次解答" } else { "💡 This reply" };
                self.feishu_answer = Some((label, answer.to_owned()));
            }
        }
    }

    fn feishu_text(&self) -> String {
        let header = self.feishu_preview.as_ref().map_or_else(|| self.title.clone(), FeishuChat::plain_header);
        if self.detail.is_empty() {
            header
        } else {
            let separator = if self.feishu_preview.is_some() { "\n\n" } else { "\n" };
            format!("{header}{separator}{}", self.detail)
        }
    }

    fn feishu_card(&self, continuation: bool, options: FeishuCardOptions<'_>) -> Value {
        let Some(preview) = self.feishu_preview.as_ref() else {
            return json!({"msg_type":"text", "content":{"text":self.feishu_text()}});
        };
        let mut elements = Vec::new();
        let title_icon = options.icon.filter(|_| !continuation);
        if let Some(icon) = title_icon {
            elements.push(preview.title_row(icon));
        }
        if !continuation {
            elements.push(preview.metadata());
            for section in &self.feishu_sections {
                elements.push(json!({"tag":"hr"}));
                elements.push(section.clone());
            }
        }
        let mut payload = json!({
            "msg_type": "interactive",
            "card": {
                "schema": "2.0",
                "config": {"summary":{"content":preview.title}},
                "body": {"direction":"vertical","elements":elements}
            }
        });
        if title_icon.is_none() {
            payload["card"]["header"] = json!({"template":preview.color(),
                "title":{"tag":"plain_text","content":preview.title}});
        }
        payload
    }

    fn feishu_actions(&self, options: FeishuCardOptions<'_>) -> Option<Value> {
        let preview = self.feishu_preview.as_ref()?;
        let mut buttons = Vec::new();
        if let Some(link) = &self.feishu_link {
            buttons.push(json!({"tag":"button","type":"primary_filled",
                "text":{"tag":"plain_text","content":format!("{} ↗",link.label)},
                "behaviors":[{"type":"open_url","default_url":link.url}]}));
        }
        if options.reply {
            let label = if preview.zh { "↩ 回复" } else { "↩ Reply" };
            buttons.push(json!({"tag":"button","type":"primary_filled",
                "text":{"tag":"plain_text","content":label},
                "behaviors":[{"type":"callback","value":{"session_bar":"reply","zh":preview.zh}}]}));
        }
        (!buttons.is_empty()).then(|| feishu_columns(buttons.into_iter()
            .map(|button| feishu_column(button, "auto", "center")).collect()))
    }

    fn feishu_payloads(&self, signed: bool) -> Result<Vec<Value>> {
        self.feishu_payloads_with(signed, FeishuCardOptions::default())
    }

    fn feishu_payloads_with(&self, signed: bool, options: FeishuCardOptions<'_>) -> Result<Vec<Value>> {
        self.feishu_payloads_with_images(signed, options, |_| None)
    }

    fn feishu_payloads_with_images(&self, signed: bool, options: FeishuCardOptions<'_>,
        mut upload: impl FnMut(&str) -> Option<String>) -> Result<Vec<Value>> {
        let actions = self.feishu_actions(options);
        let append_actions = |card: &mut Value| {
            if let Some(actions) = &actions {
                append_section(card, json!({"tag":"hr"}));
                append_section(card, actions.clone());
            }
        };
        let add_answer = |card: &mut Value, label: &str, text: &str, page: Option<(usize, usize)>| {
            if !card["card"]["body"]["elements"].as_array().unwrap().is_empty() {
                append_section(card, json!({"tag":"hr"}));
            }
            append_section(card, markdown_section(label, text, page));
        };
        let mut first = self.feishu_card(false, options);
        let mut header_with_actions = first.clone();
        append_actions(&mut header_with_actions);
        let mut messages = Vec::new();
        let overflow = self.feishu_preview.as_ref().filter(|_| feishu_wire_size(&header_with_actions, signed) > FEISHU_BODY_LIMIT);
        if let Some(preview) = overflow {
            // Text messages have a larger limit, so large tag sets can keep every label.
            let mut text = if self.feishu_answer.is_some() { preview.plain_header() } else { self.feishu_text() };
            if let Some(link) = &self.feishu_link {
                text.push_str(&format!("\n{} · {}", link.label, link.url));
            }
            messages.push(json!({"msg_type":"text", "content":{"text":text}}));
            first = self.feishu_card(true, options);
        }
        let Some((label, answer)) = &self.feishu_answer else {
            if messages.is_empty() { messages.push(header_with_actions); }
            return Ok(messages);
        };
        let image_label = if self.feishu_preview.as_ref().is_some_and(|preview| preview.zh) { "查看图片" } else { "View image" };
        let mut images = Vec::new();
        let answer = feishu_markdown::full_reply(answer, image_label, |target, caption| {
            let Some(key) = upload(target) else { return false };
            images.push(json!({"tag":"img", "img_key":key, "preview":true,
                "alt":{"tag":"plain_text", "content":notification_excerpt(caption, 120)}}));
            true
        });
        let append_images = |card: &mut Value| {
            for image in &images { append_section(card, image.clone()); }
        };
        add_answer(&mut first, label, &answer, None);
        append_images(&mut first);
        if overflow.is_none() { append_actions(&mut first); }
        if feishu_wire_size(&first, signed) <= FEISHU_BODY_LIMIT {
            messages.push(first);
            return Ok(messages);
        }

        let mut template = self.feishu_card(overflow.is_some(), options);
        add_answer(&mut template, label, "", Some((usize::MAX, usize::MAX)));
        append_images(&mut template);
        if overflow.is_none() { append_actions(&mut template); }
        let budget = FEISHU_BODY_LIMIT.saturating_sub(feishu_wire_size(&template, signed));
        ensure!(budget > 300, "Feishu card header exceeds the request limit");
        let pages = feishu_markdown::pages(&answer, budget);
        let count = pages.len();
        messages.extend(pages.into_iter().enumerate().map(|(index, text)| {
            let mut card = self.feishu_card(overflow.is_some() || index != 0, options);
            add_answer(&mut card, label, &text, Some((index + 1, count)));
            if index + 1 == count { append_images(&mut card); }
            if overflow.is_none() && index == 0 { append_actions(&mut card); }
            card
        }));
        Ok(messages)
    }
}

fn markdown_section(label: &str, text: &str, part: Option<(usize, usize)>) -> Value {
    let number = part.map_or_else(String::new, |(index, count)| format!(" ({index}/{count})"));
    json!({"tag":"markdown", "content":format!("**{label}{number}**\n\n{text}")})
}

fn append_section(card: &mut Value, section: Value) {
    card["card"]["body"]["elements"].as_array_mut().unwrap().push(section);
}

fn feishu_wire_size(card: &Value, signed: bool) -> usize {
    let bytes = card.to_string().len();
    if signed {
        // Signature is 44 Base64 bytes. Reserve the JSON keys and any i64 timestamp.
        bytes + r#","timestamp":"-9223372036854775808","sign":"""#.len() + 44
    } else {
        bytes
    }
}

fn notification_excerpt(raw: &str, limit: usize) -> String {
    let mut result = String::new();
    let mut remaining = limit;
    for word in raw.split_whitespace() {
        if !result.is_empty() {
            if remaining < 2 { result.push('…'); break; }
            result.push(' ');
            remaining -= 1;
        }
        for grapheme in word.graphemes(true) {
            let length = grapheme.chars().count();
            if length > remaining {
                result.truncate(result.trim_end().len());
                result.push('…');
                return result;
            }
            remaining -= length;
            result.extend(grapheme.chars().filter(|ch| !ch.is_control()).map(|ch| match ch {
                '<' => '＜',
                '>' => '＞',
                ch => ch,
            }));
        }
    }
    result
}

fn form_value(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            output.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(output, "%{byte:02X}");
        }
    }
    output
}

fn send(channel: Channel, credentials: &Credentials, message: &Message, next_feishu: &mut Instant, proceed: impl Fn() -> bool) -> Status {
    if !proceed() { return Status::Idle; }
    if channel == Channel::Wechat {
        let title: String = message.title.chars().take(32).collect();
        let form = format!("title={}&desp={}", form_value(&title), form_value(&message.detail));
        return response_status(channel, http::post(w!("sctapi.ftqq.com"), &format!("/{}.send", credentials.send_key),
            "application/x-www-form-urlencoded; charset=utf-8", form.as_bytes()));
    }
    let signed = !credentials.signing_secret.is_empty();
    let Ok(cards) = message.feishu_payloads(signed) else { return Status::InvalidResponse; };
    for mut body in cards {
        while proceed() && Instant::now() < *next_feishu {
            thread::sleep(next_feishu.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
        }
        if !proceed() { return Status::Idle; }
        *next_feishu = Instant::now() + Duration::from_millis(650);
        let attempt = (|| -> Result<(u32, Value)> {
            if signed {
                let at = crate::now() as i64;
                body["timestamp"] = json!(at.to_string());
                body["sign"] = json!(feishu_sign(at, &credentials.signing_secret)?);
            }
            let object = credentials.webhook.strip_prefix("https://open.feishu.cn").context("Invalid destination")?;
            let bytes = serde_json::to_vec(&body)?;
            ensure!(bytes.len() <= FEISHU_BODY_LIMIT, "Feishu request would exceed the body limit");
            http::post(w!("open.feishu.cn"), object, "application/json; charset=utf-8", &bytes)
        })();
        let status = response_status(channel, attempt);
        if status != Status::Accepted { return status; }
    }
    Status::Accepted
}

fn response_status(channel: Channel, attempt: Result<(u32, Value)>) -> Status {
    match attempt {
        Ok((status, _)) if !(200..300).contains(&status) => Status::Http(status),
        Ok((_, reply)) => match server_code(channel, &reply) {
            Some(0) => Status::Accepted,
            Some(code) => Status::Rejected(code),
            None => Status::InvalidResponse,
        },
        Err(_) => Status::Connection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_feishu_app_takes_priority_over_the_group_webhook() {
        let mut config = Settings { enabled: [true, true], feishu_reply: true, ..Default::default() };
        let mut credentials = Credentials {
            send_key: "SCT_example".into(),
            webhook: format!("{FEISHU_WEBHOOK}example"),
            app: feishu_reply::Credentials {
                app_id: "cli_0123456789abcdef".into(),
                secret: "fixture_secret".into(),
                recipient: "ou_recipient".into(),
            },
            ..Default::default()
        };
        assert!(config.uses_feishu_app(&credentials));
        assert!(!config.enabled_channel(Channel::Feishu, &credentials));
        assert!(config.enabled_channel(Channel::Wechat, &credentials));

        config.feishu_reply = false;
        assert!(config.enabled_channel(Channel::Feishu, &credentials));
        config.feishu_reply = true;
        credentials.app.recipient.clear();
        assert!(!config.uses_feishu_app(&credentials));
        assert!(config.enabled_channel(Channel::Feishu, &credentials));
    }

    #[test]
    fn server_responses_need_a_success_code_and_credentials_are_restricted() {
        assert_eq!(server_code(Channel::Wechat, &json!({"code":0})), Some(0));
        assert_eq!(server_code(Channel::Feishu, &json!({"code":19021,"StatusCode":0})), Some(19021));
        assert_eq!(server_code(Channel::Feishu, &json!({"StatusCode":0})), Some(0));
        assert_eq!(server_code(Channel::Wechat, &json!({"ok":true})), None);
        assert_eq!(form_value("你 & +"), "%E4%BD%A0%20%26%20%2B");
        let mut credentials = Credentials {
            send_key: "SCT_fixture123".into(),
            webhook: "https://open.feishu.cn/open-apis/bot/v2/hook/fake-uuid".into(),
            signing_secret: "example-signing-key".into(),
            ..Default::default()
        };
        assert!(Channel::ALL.into_iter().all(|channel| credentials.validate(channel).is_ok()));
        credentials.webhook.push_str("?redirect=elsewhere");
        assert_eq!(credentials.validate(Channel::Feishu), Err("webhook"));
    }

    #[test]
    fn feishu_signature_matches_the_documented_algorithm() -> Result<()> {
        assert_eq!(feishu_sign(1599360473, "example-signing-key")?,
            "trM01qIX6cvAV9VYiEL1lxu4FeBX5risJNEwn+sRksw=");
        Ok(())
    }

    #[test]
    fn credentials_are_round_tripped_without_plaintext_settings() -> Result<()> {
        let credentials = Credentials {
            send_key: "SCT_fixture_uses_a_secret".into(),
            webhook: "https://open.feishu.cn/open-apis/bot/v2/hook/another-secret".into(),
            signing_secret: "third-secret".into(),
            ..Default::default()
        };
        let mut config = Settings::default();
        config.set_credentials(&credentials)?;
        let encoded = serde_json::to_string(&config)?;
        assert!(!encoded.contains("secret"));
        let read = serde_json::from_str::<Settings>(&encoded)?.credentials()?;
        assert_eq!(read.send_key, credentials.send_key);
        assert_eq!(read.webhook, credentials.webhook);
        assert_eq!(read.signing_secret, credentials.signing_secret);
        Ok(())
    }

    #[test]
    fn watcher_baselines_old_rows_and_only_sends_new_state_changes() {
        let mut watch = Watch::default();
        let config = Settings::default();
        let row = |state: &str, at| Row { id:"fixture".into(), state:state.into(), updated_at:at, label:"Sensitive title".into(), ..Default::default() };
        let custom = crate::tags::Custom::default();
        let mut observe = |state, at| watch.observe(Provider::Codex, &[row(state, at)], at, &config, &custom, false);
        assert!(observe("Waiting", 100.).is_empty());
        assert!(observe("Busy", 101.).is_empty());
        let waiting = observe("Waiting", 102.);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].0, Event::Waiting);
        assert_eq!(waiting[0].1.title, "Codex Input needed");
        assert!(observe("Unknown", 103.).is_empty());
        assert!(observe("Waiting", 104.).is_empty());
        let failed = observe("Failed", 105.);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, Event::Failed);
        assert!(observe("Done", 106.).is_empty());
    }

    #[test]
    fn claude_completion_is_sent_once_per_confirmed_turn() {
        let mut watch = Watch::default();
        let mut config = Settings::default();
        config.events[Event::Completed.index()] = true;
        let custom = crate::tags::Custom::default();
        let mut observe = |state: &str, turns, edge, at| {
            let row = Row {
                id: "claude:fixture".into(), state: state.into(), updated_at: at,
                claude_completed_turns: turns,
                activity: crate::data::Activity {
                    last_at: edge,
                    last_kind: if edge.is_some() { "completed".into() } else { "response".into() },
                    ..Default::default()
                },
                ..Default::default()
            };
            watch.observe(Provider::Claude, &[row], at, &config, &custom, false)
        };
        assert!(observe("Done", Some(19), Some(95.), 100.).is_empty());
        for at in [101., 103., 105.] {
            assert!(observe("Busy", Some(19), None, at).is_empty());
            assert!(observe("Done", Some(19), Some(95.), at + 1.).is_empty());
        }
        assert!(observe("Unknown", Some(19), None, 107.).is_empty());
        assert!(observe("Busy", Some(20), None, 108.).is_empty());
        let result = observe("Done", Some(20), Some(108.), 109.);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, Event::Completed);
        assert_eq!(result[0].1.claude_completion, Some((20, 108.)));
        assert!(observe("Done", None, None, 110.).is_empty());
        assert!(observe("Done", Some(20), Some(108.), 111.).is_empty());
        let result = observe("Done", Some(21), Some(112.), 113.);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].1.claude_completion, Some((21, 112.)));
        assert!(observe("Done", Some(22), Some(114.), 180.).is_empty());
    }

    #[test]
    fn feishu_card_puts_the_chat_title_before_provider_machine_and_tags() {
        let config = Settings {
            events: [true, true, true, false], include_title: true, ..Settings::default()
        };
        let mut watch = Watch::default();
        let mut custom = crate::tags::Custom::default();
        custom.add("fixture", "X31", 0).unwrap();
        let mut row = Row {
            id: "fixture".into(), label: "调试 FPGA\n时钟".into(), state: "Busy".into(),
            tags: vec![
                crate::tags::Tag { key: "workspace".into(), label: "pre-research".into(), kind: crate::tags::Kind::Project, color: 0 },
                crate::tags::Tag { key: "group".into(), label: "HW <IP>".into(), kind: crate::tags::Kind::Group, color: 0 },
            ],
            updated_at: 100., ..Default::default()
        };
        assert!(watch.observe(Provider::Antigravity, std::slice::from_ref(&row), 100., &config, &custom, true).is_empty());
        row.state = "Done".into();
        row.updated_at = 101.;
        let mut outgoing = watch.observe(Provider::Antigravity, &[row], 101., &config, &custom, true);
        assert_eq!(outgoing.len(), 1);
        let message = &mut outgoing[0].1;
        message.feishu_preview.as_mut().unwrap().machine = Some("WORKSTATION".into());
        let options = FeishuCardOptions { icon: Some("img_v2_provider"), reply: true };
        let payload = message.feishu_payloads_with(false, options).unwrap().remove(0);
        let card = &payload["card"];
        let body = card["body"]["elements"].as_array().unwrap();
        assert_eq!(body[0]["columns"][0]["elements"][0]["text"]["content"], "调试 FPGA 时钟");
        assert_eq!(body[0]["columns"][1]["elements"][0]["icon"]["img_key"], "img_v2_provider");
        assert_eq!(card["config"]["summary"]["content"], "调试 FPGA 时钟");
        assert_eq!(body[0]["background_style"], "purple-100");
        let metadata = body[1]["columns"][0]["elements"][0]["content"].as_str().unwrap();
        assert_eq!(metadata, "<text_tag color='neutral'>WORKSTATION</text_tag> <text_tag color='blue'>pre-research</text_tag> <text_tag color='purple'>HW &lt;IP&gt;</text_tag> <text_tag color='green'>X31</text_tag>");
        assert_eq!(body[1]["columns"][1]["elements"][0]["content"], "<text_tag color='green'>● 已完成</text_tag>");
        let reply = &body.last().unwrap()["columns"][0]["elements"][0];
        assert_eq!(reply["behaviors"][0]["value"]["session_bar"], "reply");
        assert_eq!(Message::chat(Provider::Codex, Event::Waiting, Some("X31 review"), false).feishu_text(),
            "X31 review\nCodex\nInput needed");
        let claude = Message::chat(Provider::Claude, Event::Failed, None, false);
        assert_eq!(claude.feishu_text(), "Session notification\nClaude\nFailed");
        assert_eq!(claude.feishu_card(false, FeishuCardOptions::default())["card"]["header"]["template"], "orange");
        assert_eq!(Message::quota(Provider::Codex, "3h00m", "7d".into(), true).feishu_text(), "Codex 周额度复位 · 3h00m\n7d");
    }

    #[test]
    fn mobile_links_distinguish_exact_sessions_and_list_fallbacks() {
        let id = "5d760dc3-0350-4b01-8b01-13bbdb5dd94e";
        let ctx = |id| ChatContext { id, title: String::new(), fallback_prompt: String::new(), zh: true };
        let ag = ctx(format!("antigravity:{id}"));
        let instance = parse_antigravity_instance("https://antigravity.google.com/r/host_42?p=c%2Fother#part");
        assert_eq!(instance, Some("host_42"));
        assert_eq!(parse_antigravity_instance("https://antigravity.google.com/u/4/r/host_42-v2?p=c"),
            Some("host_42-v2"));
        assert!(parse_antigravity_instance("https://antigravity.google.com/u/account/r/host").is_none());
        assert!(parse_antigravity_instance("https://antigravity.google.com/u//r/host").is_none());
        assert!(parse_antigravity_instance("https://antigravity.google.com.evil.example/r/host").is_none());
        assert!(parse_antigravity_instance("https://antigravity.google.com/r/host/redirect").is_none());
        let direct = ag.mobile_link(instance, |_| None).unwrap();
        assert_eq!(direct.url, format!("https://antigravity.google.com/r/host_42?p=c%2F{id}"));
        let fallback = ag.mobile_link(Some("../wrong"), |_| None).unwrap();
        assert_eq!(fallback.url, AG_WEB);
        assert!(fallback.label.contains("列表"));

        let claude = ctx(format!("claude:local_{id}"));
        let direct = claude.mobile_link(None, |native| {
            assert_eq!(native, format!("local_{id}"));
            Some("session_verified".into())
        }).unwrap();
        assert_eq!(direct.url, "https://claude.ai/code/session_verified");
        assert!(claude.mobile_link(None, |_| None).unwrap().label.contains("列表"));
        assert!(ctx(id.to_owned()).mobile_link(instance, |_| None).is_none());
    }

    #[test]
    fn feishu_shows_chat_action_after_the_exchange_on_the_first_card() {
        let mut message = Message::chat(Provider::Antigravity, Event::Completed, Some("Clock review"), false);
        message.feishu_link = Some(MobileLink { label: "Open chat", url: AG_WEB.into() });
        message.feishu_answer = Some(("Last answer", "one result line\n".repeat(2500)));
        message.feishu_sections.push(markdown_section("Last prompt", "Review the clock.", None));
        let cards = message.feishu_payloads(true).unwrap();
        assert!(cards.len() > 1);
        let first = cards[0]["card"]["body"]["elements"].as_array().unwrap();
        assert_eq!(first[0]["tag"], "column_set");
        assert_eq!(first[2]["tag"], "markdown");
        let open = &first.last().unwrap()["columns"][0]["elements"][0];
        assert_eq!(open["type"], "primary_filled");
        assert_eq!(open["behaviors"][0]["default_url"], AG_WEB);
        for card in &cards[1..] {
            assert!(card["card"]["body"]["elements"].as_array().unwrap().iter().all(|item| item["tag"] != "button"));
        }
        assert!(cards.iter().all(|card| feishu_wire_size(card, true) <= FEISHU_BODY_LIMIT));
        assert!(!message.feishu_text().contains(AG_WEB));
    }

    #[test]
    fn feishu_preserves_a_long_title_without_reserving_space_for_the_source() {
        let title = "👩🏽‍💻 红外图像处理架构与跨场时序验证";
        let message = Message::chat(Provider::Claude, Event::Completed, Some(title), true).feishu_text();
        let (preview, detail) = message.split_once('\n').unwrap();
        assert_eq!(preview, title);
        assert_eq!(detail, "Claude\n完成");
    }

    #[test]
    fn many_feishu_tags_keep_the_session_title_and_full_answer() {
        let mut message = Message::chat(Provider::Codex, Event::Completed, Some("标签很多的会话"), true);
        let preview = message.feishu_preview.as_mut().unwrap();
        preview.tags = (0..256).map(|index| crate::tags::Tag {
            label: format!("{}{index}", "实".repeat(29)),
            ..Default::default()
        }).collect();
        message.feishu_answer = Some(("最新回复", "完整回复".into()));
        let messages = message.feishu_payloads(true).unwrap();
        assert_eq!(messages.len(), 2);
        let first = messages[0]["content"]["text"].as_str().unwrap();
        assert!(first.starts_with("标签很多的会话\nCodex"));
        assert_eq!(first.matches(&"实".repeat(29)).count(), 256);
        assert!(messages[1]["card"]["body"]["elements"][0]["content"].as_str().unwrap().contains("完整回复"));
    }

    #[test]
    fn chat_notification_keeps_the_header_and_sends_a_bounded_current_exchange() {
        let mut message = Message::chat(Provider::Antigravity, Event::Completed, Some("调试时钟"), true);
        message.chat = Some(ChatContext { id: "selected-chat".into(), title: String::new(), fallback_prompt: "缓存提问".into(), zh: true });
        let prefix = "已验证时钟同步。 ";
        let long_reply = format!("{prefix}{}尾部内容", "测".repeat(ANSWER_LIMIT));
        message.add_exchange(false, |id| {
            assert_eq!(id, "selected-chat");
            Some(("检查 FPGA\n  时钟同步".into(), Preview::Text(long_reply)))
        });
        let text = message.feishu_text();
        assert_eq!(message.chat.as_ref().map(|chat| chat.id.as_str()), Some("selected-chat"));
        assert!(text.starts_with("调试时钟\nAntigravity\n完成\n\n最近提问 · 检查 FPGA 时钟同步\n\n最新回复 · 已验证时钟同步。"));
        assert!(!text.contains("尾部内容"));
        let (_, answer) = message.detail.rsplit_once("最新回复 · ").unwrap();
        assert_eq!(answer.chars().count(), ANSWER_LIMIT + 1);
        assert!(answer.ends_with('…'));
        assert_eq!(notification_excerpt("A👩🏽‍💻Z", 3), "A…");
    }

    #[test]
    fn feishu_webhook_card_keeps_markdown_links_and_only_embeds_feishu_images() {
        let mut message = Message::chat(Provider::Codex, Event::Completed, Some("时钟评审"), true);
        message.chat = Some(ChatContext { id: "chat".into(), title: String::new(), fallback_prompt: String::new(), zh: true });
        message.add_exchange(true, |_| Some((
            "**验证范围**\n- [接口说明](https://example.com/reference)".into(),
            Preview::Text("已验证。\n![示波器](img_v2_fixture123)\n![](https://example.com/plot.png)\n![本地截图](C:/out.png)\n[会话](codex://threads/123)\n<at id=all></at>".into()),
        )));
        let payload = message.feishu_payloads(false).unwrap().remove(0);
        assert_eq!(payload["msg_type"], "interactive");
        let card = &payload["card"];
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["config"]["summary"]["content"], "时钟评审");
        assert_eq!(card["header"]["template"], "blue");
        assert_eq!(card["header"]["title"]["content"], card["config"]["summary"]["content"]);
        let sections = card["body"]["elements"].as_array().unwrap();
        assert_eq!(sections[1]["tag"], "hr");
        assert_eq!(sections[2]["content"], "**💬 您的提问**\n\n**验证范围**\n- [接口说明](https://example.com/reference)");
        let answer = sections[4]["content"].as_str().unwrap();
        assert!(answer.starts_with("**💡 本次解答**\n\n已验证。"));
        assert!(answer.contains("![示波器](img_v2_fixture123)\n[查看图片](https://example.com/plot.png)\n本地截图\n会话"));
        assert!(!answer.contains("C:/out.png") && !answer.contains("codex://") && !answer.contains("<at"));
        assert_eq!(feishu_markdown::excerpt("~~~rust\nlet a = 1;\nlet b = 2;\n~~~", 17, "View image"),
            "~~~rust\nlet a = 1\n~~~\n…");
    }

    #[test]
    fn feishu_app_card_embeds_uploaded_answer_images_and_keeps_text_on_failure() {
        let mut message = Message::chat(Provider::Codex, Event::Completed, Some("测试图片"), true);
        message.feishu_answer = Some(("本次解答", concat!("收到\n",
            "![实际截图](<D:/session/plot chart.jpg>)\n",
            "\x60![示例](D:/session/example.jpg)\x60\n",
            "~~~md\n![代码示例](D:/session/example.jpg)\n~~~\n",
            "![缺失截图](D:/session/missing.jpg)\n![](https://example.com/ref.png)").into()));
        let mut targets = Vec::new();
        let cards = message.feishu_payloads_with_images(false, FeishuCardOptions::default(), |target| {
            targets.push(target.to_owned());
            (target == "<D:/session/plot chart.jpg>").then(|| "img_v3_fixture-key".into())
        }).unwrap();
        assert_eq!(targets, ["<D:/session/plot chart.jpg>", "D:/session/missing.jpg"]);
        let nodes = cards[0]["card"]["body"]["elements"].as_array().unwrap();
        let image = nodes.iter().find(|node| node["tag"] == "img").unwrap();
        assert_eq!(image["img_key"], "img_v3_fixture-key");
        assert_eq!(image["alt"]["content"], "实际截图");
        assert_eq!(image["preview"], true);
        let text = nodes.iter().find(|node| node["tag"] == "markdown").unwrap()["content"].as_str().unwrap();
        assert!(text.contains("收到") && text.contains("缺失截图") && text.contains("[查看图片](https://example.com/ref.png)"));
        assert!(!text.contains("plot chart.jpg") && !text.contains("missing.jpg"));
    }

    #[test]
    fn notification_uses_the_cached_prompt_without_labeling_an_older_answer_current() {
        let mut message = Message::chat(Provider::Codex, Event::Waiting, None, false);
        message.chat = Some(ChatContext {
            id: "waiting-chat".into(), title: String::new(), fallback_prompt: notification_excerpt("Check <at>the pins</at>", PROMPT_LIMIT), zh: false,
        });
        message.add_exchange(true, |_| Some((String::new(), Preview::Previous("Unrelated answer".into()))));
        assert_eq!(message.feishu_text(), "Session notification\nCodex\nInput needed\n\nLast prompt · Check ＜at＞the pins＜/at＞");
        assert_eq!(message.detail, "Last prompt · Check ＜at＞the pins＜/at＞");
        let mut quota = Message::quota(Provider::Codex, "3h00m", "7d".into(), false);
        quota.add_exchange(true, |_| panic!("Quota reminders should not read chats"));
        assert_eq!(quota.feishu_text(), "Codex Weekly reset · 3h00m\n7d");
    }

    #[test]
    fn feishu_sends_a_full_reply_and_splits_only_when_the_signed_payload_exceeds_the_limit() {
        let make = |answer: String| {
            let mut message = Message::chat(Provider::Codex, Event::Completed, Some("验证报告"), true);
            message.chat = Some(ChatContext { id: "chat".into(), title: String::new(), fallback_prompt: "请检查时钟".into(), zh: true });
            message.add_exchange(true, |_| Some((String::new(), Preview::Text(answer))));
            message.feishu_payloads(true).unwrap()
        };
        let single = make("校验通过。".repeat(500));
        assert_eq!(single.len(), 1);
        assert_eq!(single[0]["card"]["body"]["elements"][4]["content"].as_str().unwrap().matches("校验通过。").count(), 500);

        let line = "校验通过。👩🏽‍💻 \"quoted\" \\ payload [link](https://example.com/a)\n";
        let output = make(format!("~~~text\n{}最后一行\n~~~", line.repeat(900)));
        assert!(output.len() > 1);
        let mut checks = 0;
        for (i, card) in output.iter().enumerate() {
            let mut signed = card.clone();
            signed["timestamp"] = json!("-9223372036854775808");
            signed["sign"] = json!("a".repeat(44));
            assert_eq!(serde_json::to_vec(&signed).unwrap().len(), feishu_wire_size(card, true));
            assert!(serde_json::to_vec(&signed).unwrap().len() <= FEISHU_BODY_LIMIT);
            let elements = card["card"]["body"]["elements"].as_array().unwrap();
            assert_eq!(elements.len(), if i == 0 { 5 } else { 1 });
            let content = elements.last().unwrap()["content"].as_str().unwrap();
            assert!(content.starts_with(&format!("**💡 本次解答 ({}/{})**\n\n~~~text\n", i + 1, output.len())));
            assert!(content.trim_end().ends_with("~~~"));
            checks += content.matches("校验通过。").count();
            assert_eq!(content.contains("最后一行"), i + 1 == output.len());
        }
        assert_eq!(checks, 900);
    }
}

fn server_code(channel: Channel, response: &Value) -> Option<i64> {
    response["code"].as_i64().or_else(|| {
        (channel == Channel::Feishu).then(|| response["StatusCode"].as_i64()).flatten()
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Sending,
    Accepted,
    Http(u32),
    Rejected(i64),
    InvalidResponse,
    Connection,
    QueueFull,
}

enum Delivery {
    Automatic(u64, Event, Message),
    Test(Channel, Credentials, bool, Message),
}

struct Active {
    revision: u64,
    config: Settings,
    credentials: Credentials,
    reply_active: Arc<AtomicBool>,
}

pub struct Service {
    active: Arc<Mutex<Active>>,
    outcomes: Arc<Mutex<[Status; 2]>>,
    testing: Arc<Mutex<[bool; 2]>>,
    listening: Arc<Mutex<feishu_reply::Listening>>,
    tx: mpsc::SyncSender<Delivery>,
    handle: thread::JoinHandle<()>,
}

impl Service {
    pub fn start(config: &Settings, stop: Stop, paths: Paths, actions: mpsc::Sender<crate::desktop::Action>) -> Option<Self> {
        let credentials = config.credentials().unwrap_or_default();
        let active = Arc::new(Mutex::new(Active {
            revision: 0, config: config.clone(), reply_active: Arc::new(AtomicBool::new(config.feishu_reply && credentials.app.valid())),
            credentials,
        }));
        let outcomes = Arc::new(Mutex::new([Status::Idle; 2]));
        let testing = Arc::new(Mutex::new([false; 2]));
        let listening = Arc::new(Mutex::new(feishu_reply::Listening::Disabled));
        let reply_status = listening.clone();
        let (tx, rx) = mpsc::sync_channel(32);
        let (current, results, tests) = (active.clone(), outcomes.clone(), testing.clone());
        let handle = thread::Builder::new().name("message-push".into()).spawn(move || {
            let mut next_feishu = Instant::now();
            let mut replies = feishu_reply::Worker::new(paths.clone(), actions);
            let mut reply_revision = None;
            while !stop.load(Ordering::Relaxed) {
                let job = rx.recv_timeout(Duration::from_millis(250));
                {
                    let active = current.lock().unwrap();
                    if reply_revision != Some(active.revision) {
                        let app = active.reply_active.load(Ordering::Acquire).then(|| active.credentials.app.clone());
                        replies.configure(app, active.reply_active.clone());
                        reply_revision = Some(active.revision);
                    }
                }
                let reply_state = replies.tick();
                *reply_status.lock().unwrap() = reply_state;
                let job = match job {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                };
                match job {
                    Delivery::Automatic(revision, event, mut message) => {
                        let (eligible, feishu, app_bot, ag_instance) = {
                            let active = current.lock().unwrap();
                            if active.revision != revision || !active.config.events[event.index()] { continue; }
                            let app_bot = active.config.uses_feishu_app(&active.credentials);
                            let feishu = app_bot || active.config.enabled_channel(Channel::Feishu, &active.credentials);
                            (feishu || active.config.enabled_channel(Channel::Wechat, &active.credentials), feishu, app_bot,
                                feishu.then(|| active.config.antigravity_instance.clone()).flatten())
                        };
                        if !eligible || stop.load(Ordering::Relaxed) { continue; }
                        if feishu {
                            message.feishu_link = message.chat.as_ref().and_then(|chat|
                                chat.mobile_link(ag_instance.as_deref(), crate::claude::mobile_session_id));
                        }
                        let mut reader = ChatReader::notifications(feishu);
                        if let (Some((started, completed)), Some(chat)) = (message.codex_completion, &message.chat) {
                            // The list can see Done before the final message has been projected.
                            let until = Instant::now() + Duration::from_secs(3);
                            while !stop.load(Ordering::Relaxed) && current.lock().unwrap().revision == revision {
                                if let Ok(Some(exchange)) = reader.completed_exchange(&paths, &chat.id, started, completed) {
                                    message.add_exchange(feishu, |_| Some(exchange));
                                    break;
                                }
                                if Instant::now() >= until { break; }
                                thread::sleep(Duration::from_millis(250));
                            }
                        } else {
                            message.add_exchange(feishu, |id| reader.read(&paths, id).ok());
                        }
                        if let (Some((turns, at)), Some(chat)) = (message.claude_completion, &message.chat) {
                            if !crate::claude::completion_is_current(&chat.id, turns, at) { continue; }
                        }
                        if app_bot {
                            let result = if reply_revision == Some(revision) {
                                replies.notify(&message, || !stop.load(Ordering::Relaxed) && current.lock().unwrap().revision == revision)
                            } else {
                                Status::Connection
                            };
                            if current.lock().unwrap().revision == revision {
                                results.lock().unwrap()[Channel::Feishu.index()] = result;
                            }
                        }
                        for channel in Channel::ALL {
                            let credentials = {
                                let active = current.lock().unwrap();
                                if active.revision != revision || !active.config.events[event.index()]
                                    || !active.config.enabled_channel(channel, &active.credentials)
                                { continue; }
                                active.credentials.clone()
                            };
                            if stop.load(Ordering::Relaxed) { break; }
                            let result = send(channel, &credentials, &message, &mut next_feishu, || {
                                !stop.load(Ordering::Relaxed) && current.lock().unwrap().revision == revision
                            });
                            let active = current.lock().unwrap();
                            if active.revision == revision {
                                results.lock().unwrap()[channel.index()] = result;
                            }
                        }
                    }
                    Delivery::Test(channel, credentials, app_bot, message) => {
                        if stop.load(Ordering::Relaxed) { break; }
                        let result = if app_bot {
                            feishu_reply::test_notification(credentials.app, &message)
                        } else {
                            send(channel, &credentials, &message, &mut next_feishu, || !stop.load(Ordering::Relaxed))
                        };
                        results.lock().unwrap()[channel.index()] = result;
                        tests.lock().unwrap()[channel.index()] = false;
                    }
                }
            }
        }).ok()?;
        Some(Self { active, outcomes, testing, listening, tx, handle })
    }

    pub fn configure(&self, config: &Settings, credentials: Credentials) {
        let mut active = self.active.lock().unwrap();
        let same = active.config.feishu_reply == config.feishu_reply && active.credentials.app == credentials.app;
        let reply_active = if same { active.reply_active.clone() } else {
            active.reply_active.store(false, Ordering::Release);
            Arc::new(AtomicBool::new(config.feishu_reply && credentials.app.valid()))
        };
        *active = Active { revision: active.revision.wrapping_add(1), config: config.clone(), credentials, reply_active };
    }

    pub fn reply_status(&self) -> feishu_reply::Listening { *self.listening.lock().unwrap() }

    pub fn status(&self, channel: Channel) -> Status {
        let index = channel.index();
        if self.testing.lock().unwrap()[index] { Status::Sending } else { self.outcomes.lock().unwrap()[index] }
    }

    pub fn submit(&self, event: Event, message: Message) -> bool {
        let active = self.active.lock().unwrap();
        let result = self.tx.try_send(Delivery::Automatic(active.revision, event, message));
        if result.is_err() {
            let mut outcomes = self.outcomes.lock().unwrap();
            for channel in Channel::ALL.into_iter().filter(|&channel| active.config.enabled_channel(channel, &active.credentials)
                || channel == Channel::Feishu && active.config.uses_feishu_app(&active.credentials)) {
                outcomes[channel.index()] = Status::QueueFull;
            }
        }
        result.is_ok()
    }

    pub fn test(&self, channel: Channel, credentials: Credentials, app_bot: bool, zh: bool) {
        let index = channel.index();
        let mut tests = self.testing.lock().unwrap();
        if tests[index] { return; }
        tests[index] = true;
        let title = if zh { "测试提醒" } else { "Test notification" };
        let message = Message::plain(title.into(), String::new());
        if self.tx.try_send(Delivery::Test(channel, credentials, app_bot, message)).is_err() {
            tests[index] = false;
            self.outcomes.lock().unwrap()[index] = Status::QueueFull;
        }
    }

    pub fn join(self) {
        drop(self.tx);
        let _ = self.handle.join();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State { Busy, Waiting, Failed, Completed, Idle }

#[derive(Default)]
pub struct Watch {
    previous: [Option<HashMap<String, (State, f64, Option<f64>)>>; 3],
    claude_completed: HashMap<String, u64>,
}

impl Watch {
    pub fn observe(&mut self, provider: Provider, rows: &[Row], at: f64, config: &Settings, custom: &crate::tags::Custom, zh: bool) -> Vec<(Event, Message)> {
        if rows.is_empty() { return Vec::new(); }
        let first = self.previous[provider as usize].is_none();
        let previous = self.previous[provider as usize].get_or_insert_with(HashMap::new);
        let mut visible = std::collections::HashSet::new();
        let mut messages = Vec::new();
        for row in rows.iter().filter(|row| row.parent_id.is_none()) {
            visible.insert(row.id.as_str());
            let claude_completion = if provider == Provider::Claude {
                let turns = row.claude_completed_turns.unwrap_or_default();
                let baseline = self.claude_completed.entry(row.id.clone()).or_insert(turns);
                if row.state == "Done" && row.activity.last_kind == "completed" && turns > *baseline {
                    *baseline = turns;
                    row.activity.last_at.filter(|stamp| (0. ..=60.).contains(&(at - stamp)))
                        .map(|stamp| (turns, stamp))
                } else { None }
            } else { None };
            let (state, event) = match row.state.as_str() {
                "Busy" => (State::Busy, None),
                "Waiting" => (State::Waiting, Some(Event::Waiting)),
                "Failed" => (State::Failed, Some(Event::Failed)),
                "Done" => (State::Completed, Some(Event::Completed)),
                "Unknown" => continue,
                _ => (State::Idle, None),
            };
            let stamp = row.activity.last_at.unwrap_or(row.updated_at);
            let before = previous.insert(row.id.clone(), (state, stamp, row.started_at));
            let Some(event) = event.filter(|e| config.events[e.index()] && !first) else { continue; };
            let fresh = (0. ..=60.).contains(&(at - stamp));
            let changed = match before {
                _ if provider == Provider::Claude && event == Event::Completed => claude_completion.is_some(),
                Some((old, old_stamp, old_start)) if old == state => {
                    provider == Provider::Codex && event == Event::Completed && fresh
                        && row.activity.last_kind == "completed" && stamp > old_stamp
                        && row.started_at.is_some() && row.started_at != old_start
                }
                Some((State::Busy | State::Waiting, _, start)) => {
                    event == Event::Waiting || start.is_none_or(|started| stamp >= started)
                }
                Some((_, old_stamp, _)) => event == Event::Waiting || (fresh && stamp > old_stamp),
                None => fresh && matches!(event, Event::Waiting | Event::Failed),
            };
            if changed {
                let chat_title = config.include_title.then_some(row.label.as_str());
                let mut message = Message::chat(provider, event, chat_title, zh);
                if let Some(preview) = &mut message.feishu_preview {
                    preview.machine = std::env::var("COMPUTERNAME").ok()
                        .map(|name| notification_excerpt(&name, 64))
                        .filter(|name| !name.is_empty())
                        .or_else(|| Some(if zh { "未知机器" } else { "Unknown machine" }.into()));
                    preview.tags = custom.for_row(row);
                }
                if provider == Provider::Codex && event == Event::Completed {
                    let completed = if row.activity.last_kind == "completed" { row.activity.last_at } else { None };
                    message.codex_completion = Some((row.started_at, completed));
                }
                message.claude_completion = claude_completion;
                message.chat = Some(ChatContext {
                    id: row.id.clone(), title: row.label.chars().take(180).collect(),
                    fallback_prompt: crate::replies::prompt_excerpt(&row.prompt), zh,
                });
                messages.push((event, message));
            }
        }
        previous.retain(|id, _| visible.contains(id.as_str()));
        if provider == Provider::Claude {
            self.claude_completed.retain(|id, _| visible.contains(id.as_str()));
        }
        messages
    }
}
