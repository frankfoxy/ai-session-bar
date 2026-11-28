//! Opt-in, one-way alerts through ServerChan Turbo and Feishu group bots.
mod http;
mod feishu_markdown;

use crate::{data::Row, provider::Provider, replies::{ChatReader, Preview}, Paths, Stop};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_instance: Option<String>,
    protected: Vec<u8>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: [false; 2], events: [true, true, false, false], include_title: false,
            antigravity_instance: None, protected: Vec::new() }
    }
}

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Credentials {
    pub send_key: String,
    pub webhook: String,
    pub signing_secret: String,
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
    pub fn credentials(&self) -> Result<Credentials> {
        if self.protected.is_empty() { return Ok(Credentials::default()); }
        ensure!(self.protected.len() <= 4096, "Invalid credential storage");
        let mut decoded = crypt(&self.protected, false)?;
        let result = serde_json::from_slice(&decoded).context("Cannot read push credentials");
        decoded.fill(0);
        result
    }
    pub fn set_credentials(&mut self, value: &Credentials) -> Result<()> {
        if value.send_key.is_empty() && value.webhook.is_empty() && value.signing_secret.is_empty() {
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
    feishu_preview: Option<String>,
    feishu_sections: Vec<Value>,
    feishu_answer: Option<(&'static str, String)>,
    feishu_link: Option<MobileLink>,
    chat: Option<ChatContext>,
}

struct ChatContext {
    id: String,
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
        message.feishu_preview = Some(feishu_chat(provider, event, chat_title, zh));
        message
    }

    pub fn quota(provider: Provider, countdown: &str, detail: String, zh: bool) -> Self {
        Self::plain(format!("{} · {countdown}", preview_header(provider, Event::Quota, zh)), detail)
    }

    fn plain(title: String, detail: String) -> Self {
        Self { title, detail, feishu_preview: None, feishu_sections: Vec::new(), feishu_answer: None,
            feishu_link: None, chat: None }
    }

    fn add_exchange(&mut self, feishu: bool, read: impl FnOnce(&str) -> Option<(String, Preview)>) {
        let Some(chat) = self.chat.take() else { return; };
        let (prompt, reply) = read(&chat.id).unwrap_or_else(|| (String::new(), Preview::Unavailable));
        let prompt = if prompt.trim().is_empty() { &chat.fallback_prompt } else { &prompt };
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
                self.feishu_sections.push(markdown_section(labels[0], &prompt, None));
            }
            let answer = feishu_markdown::full_reply(answer, image_label);
            if !answer.is_empty() {
                self.feishu_answer = Some((labels[1], answer));
            }
        }
    }

    fn feishu_text(&self) -> String {
        let header = self.feishu_preview.as_ref().unwrap_or(&self.title);
        if self.detail.is_empty() {
            header.clone()
        } else {
            let separator = if self.feishu_preview.is_some() { "\n\n" } else { "\n" };
            format!("{header}{separator}{}", self.detail)
        }
    }

    fn feishu_card(&self, continuation: bool) -> Value {
        let Some(preview) = self.feishu_preview.as_deref() else {
            return json!({"msg_type":"text", "content":{"text":self.feishu_text()}});
        };
        let (headline, status) = preview.split_once('\n').unwrap_or((preview, ""));
        if status.is_empty() && self.feishu_sections.is_empty() && self.feishu_answer.is_none() && self.feishu_link.is_none() {
            return json!({"msg_type":"text", "content":{"text":self.feishu_text()}});
        }
        let mut elements = Vec::new();
        if !continuation {
            if !status.is_empty() {
                elements.push(json!({"tag":"div", "text":{"tag":"plain_text","content":status}}));
            }
            if let Some(link) = &self.feishu_link {
                elements.push(json!({"tag":"button", "type":"primary",
                    "text":{"tag":"plain_text","content":link.label},
                    "behaviors":[{"type":"open_url","default_url":link.url}]}));
            }
            elements.extend(self.feishu_sections.iter().cloned());
        }
        json!({
            "msg_type": "interactive",
            "card": {
                "schema": "2.0",
                "config": {"summary":{"content":headline}},
                "header": {"title":{"tag":"plain_text","content":headline}},
                "body": {"direction":"vertical","elements":elements}
            }
        })
    }

    fn feishu_payloads(&self, signed: bool) -> Result<Vec<Value>> {
        let mut first = self.feishu_card(false);
        let Some((label, answer)) = &self.feishu_answer else { return Ok(vec![first]); };
        append_section(&mut first, markdown_section(label, answer, None));
        if feishu_wire_size(&first, signed) <= FEISHU_BODY_LIMIT { return Ok(vec![first]); }

        let mut template = self.feishu_card(false);
        append_section(&mut template, markdown_section(label, "", Some((usize::MAX, usize::MAX))));
        let budget = FEISHU_BODY_LIMIT.saturating_sub(feishu_wire_size(&template, signed));
        ensure!(budget > 300, "Feishu card header exceeds the request limit");
        let pages = feishu_markdown::pages(answer, budget);
        let count = pages.len();
        Ok(pages.into_iter().enumerate().map(|(index, text)| {
            let mut card = self.feishu_card(index != 0);
            append_section(&mut card, markdown_section(label, &text, Some((index + 1, count))));
            card
        }).collect())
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

fn feishu_chat(provider: Provider, event: Event, title: Option<&str>, zh: bool) -> String {
    const PREVIEW_COLUMNS: usize = 30;
    let source = match provider {
        Provider::Codex => "⬡ Codex",
        Provider::Antigravity => "🌈 AG",
        Provider::Claude => "✴️ Claude",
    };
    let status = event.preview_label(zh);
    let Some(title) = title else { return format!("{source} · {status}"); };
    let suffix = format!(" · {source}");
    let title_columns = PREVIEW_COLUMNS.saturating_sub(suffix.width());
    if title.width() <= title_columns {
        return format!("{title}{suffix}\n{status}");
    }
    // Leave room for the source even when Feishu shows only the first line.
    let mut remaining = title_columns.saturating_sub(1);
    let mut end = 0;
    for grapheme in title.graphemes(true) {
        let width = grapheme.width();
        if width > remaining {
            break;
        }
        remaining -= width;
        end += grapheme.len();
    }
    let preview = title[..end].trim_end();
    format!("{preview}…{suffix}\n{status} · {title}")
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
        let mut observe = |state, at| watch.observe(Provider::Codex, &[row(state, at)], at, &config, false);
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
    fn feishu_preview_puts_the_source_and_chat_title_on_the_first_line() {
        let config = Settings {
            events: [true, true, true, false], include_title: true, ..Settings::default()
        };
        let mut watch = Watch::default();
        let mut row = Row {
            id: "fixture".into(), label: "调试 FPGA\n时钟".into(), state: "Busy".into(),
            updated_at: 100., ..Default::default()
        };
        assert!(watch.observe(Provider::Antigravity, std::slice::from_ref(&row), 100., &config, true).is_empty());
        row.state = "Done".into();
        row.updated_at = 101.;
        let outgoing = watch.observe(Provider::Antigravity, &[row], 101., &config, true);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].1.feishu_text(), "调试 FPGA 时钟 · 🌈 AG\n完成");
        assert_eq!(Message::chat(Provider::Codex, Event::Waiting, Some("X31 review"), false).feishu_text(),
            "X31 review · ⬡ Codex\nInput needed");
        assert_eq!(Message::chat(Provider::Claude, Event::Failed, None, false).feishu_text(), "✴️ Claude · Failed");
        assert_eq!(Message::quota(Provider::Codex, "3h00m", "7d".into(), true).feishu_text(), "Codex 周额度复位 · 3h00m\n7d");
    }

    #[test]
    fn mobile_links_distinguish_exact_sessions_and_list_fallbacks() {
        let id = "5d760dc3-0350-4b01-8b01-13bbdb5dd94e";
        let ctx = |id| ChatContext { id, fallback_prompt: String::new(), zh: true };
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
    fn feishu_opens_the_chat_before_the_exchange_without_adding_to_continuation_cards() {
        let mut message = Message::chat(Provider::Antigravity, Event::Completed, Some("Clock review"), false);
        message.feishu_link = Some(MobileLink { label: "Open chat", url: AG_WEB.into() });
        message.feishu_answer = Some(("Last answer", "one result line\n".repeat(2500)));
        message.feishu_sections.push(markdown_section("Last prompt", "Review the clock.", None));
        let cards = message.feishu_payloads(true).unwrap();
        assert!(cards.len() > 1);
        let first = cards[0]["card"]["body"]["elements"].as_array().unwrap();
        assert_eq!(first[0]["tag"], "div");
        assert_eq!(first[1]["tag"], "button");
        assert_eq!(first[1]["behaviors"][0]["default_url"], AG_WEB);
        assert_eq!(first[2]["tag"], "markdown");
        for card in &cards[1..] {
            assert!(card["card"]["body"]["elements"].as_array().unwrap().iter().all(|item| item["tag"] != "button"));
        }
        assert!(cards.iter().all(|card| feishu_wire_size(card, true) <= FEISHU_BODY_LIMIT));
        assert!(!message.feishu_text().contains(AG_WEB));
    }

    #[test]
    fn feishu_long_titles_leave_room_for_the_source_and_are_kept_in_the_message() {
        let title = "👩🏽‍💻 红外图像处理架构与跨场时序验证";
        let message = Message::chat(Provider::Claude, Event::Completed, Some(title), true).feishu_text();
        let (preview, detail) = message.split_once('\n').unwrap();
        assert!(preview.starts_with("👩🏽‍💻 红外"));
        assert!(preview.ends_with("… · ✴️ Claude"));
        assert!(preview.width() <= 30);
        assert_eq!(detail, format!("完成 · {title}"));
    }

    #[test]
    fn chat_notification_keeps_the_header_and_sends_a_bounded_current_exchange() {
        let mut message = Message::chat(Provider::Antigravity, Event::Completed, Some("调试时钟"), true);
        message.chat = Some(ChatContext { id: "selected-chat".into(), fallback_prompt: "缓存提问".into(), zh: true });
        let prefix = "已验证时钟同步。 ";
        let long_reply = format!("{prefix}{}尾部内容", "测".repeat(ANSWER_LIMIT));
        message.add_exchange(false, |id| {
            assert_eq!(id, "selected-chat");
            Some(("检查 FPGA\n  时钟同步".into(), Preview::Text(long_reply)))
        });
        let text = message.feishu_text();
        assert!(text.starts_with("调试时钟 · 🌈 AG\n完成\n\n最近提问 · 检查 FPGA 时钟同步\n\n最新回复 · 已验证时钟同步。"));
        assert!(!text.contains("尾部内容"));
        let (_, answer) = message.detail.rsplit_once("最新回复 · ").unwrap();
        assert_eq!(answer.chars().count(), ANSWER_LIMIT + 1);
        assert!(answer.ends_with('…'));
        assert_eq!(notification_excerpt("A👩🏽‍💻Z", 3), "A…");
    }

    #[test]
    fn feishu_webhook_card_keeps_markdown_links_and_only_embeds_feishu_images() {
        let mut message = Message::chat(Provider::Codex, Event::Completed, Some("时钟评审"), true);
        message.chat = Some(ChatContext { id: "chat".into(), fallback_prompt: String::new(), zh: true });
        message.add_exchange(true, |_| Some((
            "**验证范围**\n- [接口说明](https://example.com/reference)".into(),
            Preview::Text("已验证。\n![示波器](img_v2_fixture123)\n![](https://example.com/plot.png)\n![本地截图](C:/out.png)\n[会话](codex://threads/123)\n<at id=all></at>".into()),
        )));
        let payload = message.feishu_payloads(false).unwrap().remove(0);
        assert_eq!(payload["msg_type"], "interactive");
        let card = &payload["card"];
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["config"]["summary"]["content"], "时钟评审 · ⬡ Codex");
        assert_eq!(card["header"]["title"]["content"], card["config"]["summary"]["content"]);
        let sections = card["body"]["elements"].as_array().unwrap();
        assert_eq!(sections[1]["tag"], "markdown");
        assert_eq!(sections[1]["content"], "**最近提问**\n\n**验证范围**\n- [接口说明](https://example.com/reference)");
        let answer = sections[2]["content"].as_str().unwrap();
        assert!(answer.starts_with("**最新回复**\n\n已验证。"));
        assert!(answer.contains("![示波器](img_v2_fixture123)\n[查看图片](https://example.com/plot.png)\n本地截图\n会话"));
        assert!(!answer.contains("C:/out.png") && !answer.contains("codex://") && !answer.contains("<at"));
        assert_eq!(feishu_markdown::excerpt("~~~rust\nlet a = 1;\nlet b = 2;\n~~~", 17, "View image"),
            "~~~rust\nlet a = 1\n~~~\n…");
    }

    #[test]
    fn notification_uses_the_cached_prompt_without_labeling_an_older_answer_current() {
        let mut message = Message::chat(Provider::Codex, Event::Waiting, None, false);
        message.chat = Some(ChatContext {
            id: "waiting-chat".into(), fallback_prompt: notification_excerpt("Check <at>the pins</at>", PROMPT_LIMIT), zh: false,
        });
        message.add_exchange(true, |_| Some((String::new(), Preview::Previous("Unrelated answer".into()))));
        assert_eq!(message.feishu_text(), "⬡ Codex · Input needed\n\nLast prompt · Check ＜at＞the pins＜/at＞");
        assert_eq!(message.detail, "Last prompt · Check ＜at＞the pins＜/at＞");
        let mut quota = Message::quota(Provider::Codex, "3h00m", "7d".into(), false);
        quota.add_exchange(true, |_| panic!("Quota reminders should not read chats"));
        assert_eq!(quota.feishu_text(), "Codex Weekly reset · 3h00m\n7d");
    }

    #[test]
    fn feishu_sends_a_full_reply_and_splits_only_when_the_signed_payload_exceeds_the_limit() {
        let make = |answer: String| {
            let mut message = Message::chat(Provider::Codex, Event::Completed, Some("验证报告"), true);
            message.chat = Some(ChatContext { id: "chat".into(), fallback_prompt: "请检查时钟".into(), zh: true });
            message.add_exchange(true, |_| Some((String::new(), Preview::Text(answer))));
            message.feishu_payloads(true).unwrap()
        };
        let single = make("校验通过。".repeat(500));
        assert_eq!(single.len(), 1);
        assert_eq!(single[0]["card"]["body"]["elements"][2]["content"].as_str().unwrap().matches("校验通过。").count(), 500);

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
            assert_eq!(elements.len(), if i == 0 { 3 } else { 1 });
            let content = elements.last().unwrap()["content"].as_str().unwrap();
            assert!(content.starts_with(&format!("**最新回复 ({}/{})**\n\n~~~text\n", i + 1, output.len())));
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
    Test(Channel, Credentials, Message),
}

struct Active {
    revision: u64,
    config: Settings,
    credentials: Credentials,
}

pub struct Service {
    active: Arc<Mutex<Active>>,
    outcomes: Arc<Mutex<[Status; 2]>>,
    testing: Arc<Mutex<[bool; 2]>>,
    tx: mpsc::SyncSender<Delivery>,
    handle: thread::JoinHandle<()>,
}

impl Service {
    pub fn start(config: &Settings, stop: Stop, paths: Paths) -> Option<Self> {
        let active = Arc::new(Mutex::new(Active {
            revision: 0, config: config.clone(), credentials: config.credentials().unwrap_or_default(),
        }));
        let outcomes = Arc::new(Mutex::new([Status::Idle; 2]));
        let testing = Arc::new(Mutex::new([false; 2]));
        let (tx, rx) = mpsc::sync_channel(32);
        let (current, results, tests) = (active.clone(), outcomes.clone(), testing.clone());
        let handle = thread::Builder::new().name("message-push".into()).spawn(move || {
            let mut next_feishu = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let job = match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                };
                match job {
                    Delivery::Automatic(revision, event, mut message) => {
                        let (eligible, feishu, ag_instance) = {
                            let active = current.lock().unwrap();
                            let allowed = |channel: Channel| active.revision == revision
                                && active.config.events[event.index()] && active.config.enabled[channel.index()]
                                && active.credentials.validate(channel).is_ok();
                            let feishu = allowed(Channel::Feishu);
                            (feishu || allowed(Channel::Wechat), feishu,
                                feishu.then(|| active.config.antigravity_instance.clone()).flatten())
                        };
                        if !eligible || stop.load(Ordering::Relaxed) { continue; }
                        if feishu {
                            message.feishu_link = message.chat.as_ref().and_then(|chat|
                                chat.mobile_link(ag_instance.as_deref(), crate::claude::mobile_session_id));
                        }
                        message.add_exchange(feishu, |id| ChatReader::notifications(feishu).read(&paths, id).ok());
                        for channel in Channel::ALL {
                            let credentials = {
                                let active = current.lock().unwrap();
                                if active.revision != revision || !active.config.enabled[channel.index()]
                                    || !active.config.events[event.index()] || active.credentials.validate(channel).is_err()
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
                    Delivery::Test(channel, credentials, message) => {
                        if stop.load(Ordering::Relaxed) { break; }
                        let result = send(channel, &credentials, &message, &mut next_feishu, || !stop.load(Ordering::Relaxed));
                        results.lock().unwrap()[channel.index()] = result;
                        tests.lock().unwrap()[channel.index()] = false;
                    }
                }
            }
        }).ok()?;
        Some(Self { active, outcomes, testing, tx, handle })
    }

    pub fn configure(&self, config: &Settings, credentials: Credentials) {
        let mut active = self.active.lock().unwrap();
        *active = Active { revision: active.revision.wrapping_add(1), config: config.clone(), credentials };
    }

    pub fn status(&self, channel: Channel) -> Status {
        let index = channel.index();
        if self.testing.lock().unwrap()[index] { Status::Sending } else { self.outcomes.lock().unwrap()[index] }
    }

    pub fn submit(&self, event: Event, message: Message) -> bool {
        let active = self.active.lock().unwrap();
        let result = self.tx.try_send(Delivery::Automatic(active.revision, event, message));
        if result.is_err() {
            let mut outcomes = self.outcomes.lock().unwrap();
            for channel in Channel::ALL.into_iter().filter(|channel| active.config.enabled[channel.index()]) {
                outcomes[channel.index()] = Status::QueueFull;
            }
        }
        result.is_ok()
    }

    pub fn test(&self, channel: Channel, credentials: Credentials, zh: bool) {
        let index = channel.index();
        let mut tests = self.testing.lock().unwrap();
        if tests[index] { return; }
        tests[index] = true;
        let title = if zh { "测试提醒" } else { "Test notification" };
        let message = Message::plain(title.into(), String::new());
        if self.tx.try_send(Delivery::Test(channel, credentials, message)).is_err() {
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
}

impl Watch {
    pub fn observe(&mut self, provider: Provider, rows: &[Row], at: f64, config: &Settings, zh: bool) -> Vec<(Event, Message)> {
        if rows.is_empty() { return Vec::new(); }
        let first = self.previous[provider as usize].is_none();
        let previous = self.previous[provider as usize].get_or_insert_with(HashMap::new);
        let mut visible = std::collections::HashSet::new();
        let mut messages = Vec::new();
        for row in rows.iter().filter(|row| row.parent_id.is_none()) {
            visible.insert(row.id.as_str());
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
                Some((old, _, _)) if old == state => false,
                Some((State::Busy | State::Waiting, _, start)) => {
                    event == Event::Waiting || start.is_none_or(|started| stamp >= started)
                }
                Some((_, old_stamp, _)) => event == Event::Waiting || (fresh && stamp > old_stamp),
                None => fresh && matches!(event, Event::Waiting | Event::Failed),
            };
            if changed {
                let chat_title = config.include_title.then_some(row.label.as_str());
                let mut message = Message::chat(provider, event, chat_title, zh);
                message.chat = Some(ChatContext {
                    id: row.id.clone(), fallback_prompt: crate::replies::prompt_excerpt(&row.prompt), zh,
                });
                messages.push((event, message));
            }
        }
        previous.retain(|id, _| visible.contains(id.as_str()));
        messages
    }
}
