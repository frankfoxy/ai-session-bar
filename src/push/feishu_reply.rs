use super::{feishu_icons, http, FeishuCardOptions, Message, Status};
use crate::{desktop::Action, provider::Provider, Paths};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::windows::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{core::w, Win32::System::Threading::CREATE_NO_WINDOW};

const ROUTE_TTL: i64 = 14 * 24 * 60 * 60;
const INCOMING_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_IMAGES: usize = 4;
const REPLY_SELECTION_TTL: i64 = 10 * 60;
const RETAINED_IMAGES_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const RETAINED_IMAGES_MARKER: &str = "codex-reference";
const SDK: &str = "feishu-sdk/node_modules/@larksuiteoapi/node-sdk/package.json";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub app_id: String,
    pub secret: String,
    pub recipient: String,
}
impl Credentials {
    pub fn valid(&self) -> bool {
        self.app_id
            .strip_prefix("cli_")
            .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && word(&self.secret)
            && (self.recipient.is_empty() || valid_id(&self.recipient, "ou_"))
    }
    pub fn ready(&self) -> bool {
        self.valid() && !self.recipient.is_empty()
    }
    pub fn empty(&self) -> bool {
        self.app_id.is_empty() && self.secret.is_empty() && self.recipient.is_empty()
    }
}
fn word(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn valid_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(word)
}
pub(crate) fn is_thread(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub(super) fn routable(id: &str) -> bool {
    is_thread(id) || crate::antigravity::id(id).is_some() || crate::claude::id(id).is_some()
}

fn background_reply_supported(id: &str) -> bool {
    is_thread(id) || crate::antigravity::id(id).is_some() && crate::antigravity::feishu_sidecar_configured()
}

#[derive(Debug)]
pub(crate) struct CodexReply {
    pub thread: String,
    pub text: String,
    pub images: ReplyImages,
    pub result: mpsc::Sender<Outcome>,
    enabled: Arc<AtomicBool>,
    before: Instant,
}
impl CodexReply {
    pub fn active(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && Instant::now() < self.before
    }
}
pub(crate) enum Outcome {
    Sent,
    Busy,
    AntigravityMissingSession,
    AntigravityActiveSession,
    AntigravityImageBridgeOld,
    AntigravityInvalidImages,
    AntigravitySidecarUnavailable,
    Unavailable,
    BackgroundUnavailable,
    Unconfirmed,
}

#[derive(Debug, Default)]
pub(crate) struct ReplyImages {
    directory: Option<PathBuf>,
    files: Vec<PathBuf>,
    retained: bool,
}
impl ReplyImages {
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub fn codex_prompt(&mut self, text: &str) -> Result<String> {
        let Some(directory) = &self.directory else { return Ok(text.to_owned()) };
        let paths = serde_json::to_string(&self.files)?;
        // Codex may start reading after the native API acknowledges the prompt.
        fs::write(directory.join(RETAINED_IMAGES_MARKER), b"")?;
        self.retained = true;
        Ok(format!(
            "{text}\n\n[飞书图片] 请读取图片，并在回复中用 Markdown 图片标签内嵌原图。\n{paths}"
        ).trim_start().to_owned())
    }
}
impl Drop for ReplyImages {
    fn drop(&mut self) {
        if self.retained { return; }
        for file in &self.files {
            let _ = fs::remove_file(file);
        }
        if let Some(directory) = &self.directory {
            let _ = fs::remove_dir(directory);
        }
    }
}

fn prune_referenced_images(runtime: &Path) {
    const REPARSE_POINT: u32 = 0x400;
    let Ok(entries) = fs::read_dir(runtime) else { return };
    for folder in entries.flatten() {
        if !fs::symlink_metadata(folder.path()).is_ok_and(|meta| meta.is_dir()
            && meta.file_attributes() & REPARSE_POINT == 0)
            || !folder.file_name().to_str().and_then(|name| name.strip_prefix("feishu-images-"))
                .is_some_and(|name| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let marker = folder.path().join(RETAINED_IMAGES_MARKER);
        let expired = fs::symlink_metadata(&marker).is_ok_and(|metadata| {
            metadata.is_file() && metadata.modified().ok().and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age >= RETAINED_IMAGES_TTL)
        });
        if !expired { continue; }
        let Ok(files) = fs::read_dir(folder.path()) else { continue };
        for file in files.flatten() {
            let name = file.file_name();
            let owned = (1..=MAX_IMAGES).any(|index| ["png","jpg","webp","gif"].into_iter()
                .any(|ext| name == format!("Feishu-image-{index}.{ext}").as_str()));
            if owned && file.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(file.path());
            }
        }
        if fs::read_dir(folder.path()).is_ok_and(|files| files.count() == 1) {
            let _ = fs::remove_file(marker);
            let _ = fs::remove_dir(folder.path());
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Listening {
    #[default]
    Disabled,
    MissingSdk,
    Starting,
    Pairing,
    Configured,
    Interrupted,
}

#[derive(Deserialize)]
struct Incoming {
    sender: String,
    id: String,
    #[serde(default)]
    quote: Option<String>,
    at: String,
    text: String,
    #[serde(default)]
    images: Vec<String>,
}
impl Incoming {
    fn valid(&self, now_ms: i64) -> bool {
        valid_id(&self.sender, "ou_")
            && valid_id(&self.id, "om_")
            && self
                .at
                .parse::<i64>()
                .is_ok_and(|at| (-60_000..=INCOMING_TTL_MS).contains(&now_ms.saturating_sub(at)))
            && (!self.text.trim().is_empty() || !self.images.is_empty())
            && self.text.len() <= 12_000
            && self.images.iter().all(|key| valid_id(key, "img_"))
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Frame {
    Connection { connected: bool },
    Reply(Incoming),
    SelectReply { request: u64, sender: String, message: String, until: i64 },
}

struct Listener {
    child: Child,
    input: ChildStdin,
    inbox: mpsc::Receiver<Frame>,
    connected: bool,
}
impl Listener {
    fn start(paths: &Paths, config: &Credentials) -> Result<Self> {
        let node = crate::desktop::find_node().context("Node.js not found")?;
        let mut child = Command::new(node)
            .args(["-e", include_str!("feishu_listener.cjs")])
            .current_dir(&paths.app)
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let json =
            json!({"appId":config.app_id,"appSecret":config.secret,"recipient":config.recipient});
        if let Err(error) = serde_json::to_writer(&mut input, &json)
            .map_err(std::io::Error::other)
            .and_then(|_| input.write_all(b"\n"))
            .and_then(|_| input.flush())
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        let stdout = child.stdout.take().unwrap();
        let (send, inbox) = mpsc::sync_channel(64);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match reader.by_ref().take(65_537).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.last() != Some(&b'\n') || line.len() > 65_536 => break,
                    _ => {}
                }
                if let Ok(event) = serde_json::from_slice(&line) {
                    if send.send(event).is_err() {
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            input,
            inbox,
            connected: false,
        })
    }

    fn reply_selection_ack(&mut self, request: u64, title: &str) {
        let _ = writeln!(self.input, "{}", json!({"request":request, "title":title}));
        let _ = self.input.flush();
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Api {
    config: Credentials,
    token: Option<(String, Instant)>,
    icon_retry: Option<Instant>,
}
impl Api {
    fn new(config: Credentials) -> Self {
        Self { config, token: None, icon_retry: None }
    }

    fn request(path: &str, token: Option<&str>, value: &Value) -> Result<Value> {
        let (status, data) = http::post_with_bearer(
            w!("open.feishu.cn"),
            path,
            "application/json; charset=utf-8",
            &serde_json::to_vec(value)?,
            token,
        )?;
        ensure!(
            (200..300).contains(&status) && data["code"] == 0,
            "Feishu did not accept the request"
        );
        Ok(data)
    }
    fn token(&mut self) -> Result<&str> {
        if self
            .token
            .as_ref()
            .is_none_or(|(_, until)| Instant::now() >= *until)
        {
            let response = Self::request(
                "/open-apis/auth/v3/tenant_access_token/internal",
                None,
                &json!({"app_id":self.config.app_id,"app_secret":self.config.secret}),
            )?;
            let token = response["tenant_access_token"]
                .as_str()
                .context("Missing Feishu access token")?;
            let seconds = response["expire"].as_u64().unwrap_or(3600).clamp(60, 7200) - 30;
            self.token = Some((token.into(), Instant::now() + Duration::from_secs(seconds)));
        }
        Ok(self.token.as_ref().unwrap().0.as_str())
    }
    fn call(&mut self, path: &str, value: &Value) -> Result<Value> {
        let result = Self::request(path, Some(self.token()?), value);
        if result.is_err() {
            self.token = None;
        }
        result
    }
    fn images(&mut self, runtime: &Path, id: &str, keys: &[String]) -> Result<ReplyImages> {
        if keys.is_empty() {
            return Ok(ReplyImages::default());
        }
        ensure!(keys.len() <= MAX_IMAGES, "Too many images");
        let folder = runtime.join(format!("feishu-images-{:016x}", rand::random::<u64>()));
        fs::create_dir(&folder)?;
        let mut images = ReplyImages { directory: Some(folder.clone()), files: Vec::new(), retained: false };
        let token = self.token()?;
        let mut size = 0usize;
        for (index, key) in keys.iter().enumerate() {
            let (status, bytes) = http::feishu_image(
                &format!("/open-apis/im/v1/messages/{id}/resources/{key}?type=image"), token)?;
            ensure!(status == 200, "Feishu image request failed ({status})");
            size += bytes.len();
            ensure!(size <= 24 * 1024 * 1024, "Feishu image batch exceeds limit");
            let extension = match image::guess_format(&bytes)? {
                image::ImageFormat::Png => "png",
                image::ImageFormat::Jpeg => "jpg",
                image::ImageFormat::WebP => "webp",
                image::ImageFormat::Gif => "gif",
                _ => anyhow::bail!("Unsupported Feishu image format"),
            };
            let path = folder.join(format!("Feishu-image-{}.{extension}", index + 1));
            let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&path)?;
            images.files.push(path);
            file.write_all(&bytes)?;
        }
        Ok(images)
    }
    fn notify(&mut self, card: &Value) -> Result<String> {
        let kind = card["msg_type"].as_str().unwrap_or("text");
        let content = if kind == "interactive" { &card["card"] } else { &card["content"] };
        let payload = json!({"receive_id":self.config.recipient,"msg_type":kind,"content":content.to_string()});
        let value = self.call(
            "/open-apis/im/v1/messages?receive_id_type=open_id",
            &payload,
        )?;
        let id = value["data"]["message_id"]
            .as_str()
            .filter(|id| valid_id(id, "om_"))
            .context("Missing notification ID")?;
        Ok(id.into())
    }

    fn upload_image(&mut self, bytes: &[u8], extension: &str, mime: &str) -> Result<String> {
        let boundary = format!("session-bar-{:016x}", rand::random::<u64>());
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image_type\"\r\n\r\nmessage\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"image.{extension}\"\r\n\
             Content-Type: {mime}\r\n\r\n"
        ).into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let token = self.token()?;
        let (status, value) = http::post_with_bearer(w!("open.feishu.cn"), "/open-apis/im/v1/images",
            &format!("multipart/form-data; boundary={boundary}"), &body, Some(token))?;
        ensure!(status == 200 && value["code"] == 0, "Feishu could not upload the image");
        value["data"]["image_key"].as_str().filter(|key| valid_id(key, "img_"))
            .map(str::to_owned).context("Feishu did not return an image key")
    }

    fn source_icon(&mut self, ledger: &Ledger, provider: Provider) -> Option<String> {
        const ICON_VERSION: i64 = 1;
        if let Ok(Some(icon)) = ledger.0.query_row(
            "SELECT image FROM source_icon WHERE app=?1 AND provider=?2 AND version=?3",
            params![self.config.app_id, provider.label(), ICON_VERSION], |row| row.get::<_, String>(0),
        ).optional() {
            return Some(icon);
        }
        if self.icon_retry.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let result = (|| -> Result<String> {
            let png = feishu_icons::png(provider)?;
            let icon = self.upload_image(&png, "png", "image/png")?;
            ledger.0.execute("INSERT OR REPLACE INTO source_icon VALUES (?1,?2,?3,?4)",
                params![self.config.app_id, provider.label(), ICON_VERSION, icon])?;
            Ok(icon)
        })();
        match result {
            Ok(icon) => Some(icon),
            Err(_) => {
                self.icon_retry = Some(Instant::now() + Duration::from_secs(300));
                None
            }
        }
    }
    fn reply(&mut self, id: &str, text: &str) {
        if valid_id(id, "om_") {
            let body = json!({"msg_type":"text","content":json!({"text":text}).to_string()});
            let _ = self.call(&format!("/open-apis/im/v1/messages/{id}/reply"), &body);
        }
    }

    fn reply_outcome(&mut self, id: &str, outcome: Outcome) {
        if let Some(text) = receipt(outcome) {
            self.reply(id, text);
        }
    }
}

pub(super) fn test_notification(config: Credentials, message: &Message) -> Status {
    let mut api = Api::new(config);
    match api.notify(&message.feishu_card(false, FeishuCardOptions::default())) {
        Ok(_) => Status::Accepted,
        Err(_) => Status::Connection,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Route {
    thread: String,
    title: String,
}
struct Ledger(Connection);
impl Ledger {
    fn open(paths: &Paths) -> Result<Self> {
        Self::initialize(Connection::open(paths.runtime.join("feishu-reply.sqlite"))?)
    }
    fn initialize(db: Connection) -> Result<Self> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS route (
            app TEXT, recipient TEXT, message TEXT, thread TEXT, title TEXT, at INTEGER,
            PRIMARY KEY(app, recipient, message));
            CREATE TABLE IF NOT EXISTS seen (app TEXT, message TEXT, at INTEGER, PRIMARY KEY(app, message));
            CREATE TABLE IF NOT EXISTS source_icon (app TEXT, provider TEXT, version INTEGER, image TEXT,
                PRIMARY KEY(app, provider));
            CREATE TABLE IF NOT EXISTS reply_selection (app TEXT, recipient TEXT, message TEXT, expires INTEGER,
                PRIMARY KEY(app, recipient));")?;
        let ledger = Self(db);
        ledger.prune(crate::now() as i64)?;
        Ok(ledger)
    }
    fn prune(&self, now: i64) -> Result<()> {
        self.0
            .execute("DELETE FROM route WHERE at < ?1", [now - ROUTE_TTL])?;
        self.0
            .execute("DELETE FROM seen WHERE at < ?1", [now - ROUTE_TTL])?;
        Ok(())
    }
    fn save(&self, config: &Credentials, message: &str, route: &Route, now: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO route VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                config.app_id,
                config.recipient,
                message,
                route.thread,
                route.title,
                now
            ],
        )?;
        Ok(())
    }
    fn resolve(&self, config: &Credentials, message: Option<&str>, now: i64) -> Result<Option<Route>> {
        Ok(self.0.query_row("SELECT thread, title FROM route WHERE app=?1 AND recipient=?2 AND (?3 IS NULL OR message=?3) AND at>=?4 ORDER BY rowid DESC LIMIT 1",
            params![config.app_id, config.recipient, message, now - ROUTE_TTL],
            |r| Ok(Route { thread:r.get(0)?,title:r.get(1)? })).optional()?)
    }
    fn select_reply(&self, config: &Credentials, message: &str, now: i64) -> Result<Option<Route>> {
        let route = self.resolve(config, Some(message), now)?.filter(|route| background_reply_supported(&route.thread));
        if route.is_some() {
            self.0.execute("INSERT OR REPLACE INTO reply_selection VALUES (?1,?2,?3,?4)",
                params![config.app_id, config.recipient, message, now + REPLY_SELECTION_TTL])?;
        }
        Ok(route)
    }
    fn resolve_incoming(&self, config: &Credentials, quoted: Option<&str>, now: i64) -> Result<Option<Route>> {
        let selected: Option<(String, i64)> = self.0.query_row(
            "DELETE FROM reply_selection WHERE app=?1 AND recipient=?2 RETURNING message, expires",
            params![config.app_id, config.recipient], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        match (quoted, selected) {
            (Some(quoted), _) => self.resolve(config, Some(quoted), now),
            (None, Some((message, expires))) if expires >= now => self.resolve(config, Some(&message), now),
            (None, Some(_)) => Ok(None),
            (None, None) => self.resolve(config, None, now),
        }
    }
    fn claim(&self, config: &Credentials, message: &str, now: i64) -> Result<bool> {
        Ok(self.0.execute(
            "INSERT OR IGNORE INTO seen VALUES (?1,?2,?3)",
            params![config.app_id, message, now],
        )? == 1)
    }
}

struct Pending {
    id: String,
    result: mpsc::Receiver<Outcome>,
    expires: Instant,
}

pub(super) struct Worker {
    paths: Paths,
    actions: mpsc::Sender<Action>,
    active: Arc<AtomicBool>,
    api: Option<Api>,
    ledger: Option<Ledger>,
    listener: Option<Listener>,
    retry: Instant,
    prune_due: Instant,
    pending: Vec<Pending>,
}
impl Worker {
    pub fn new(paths: Paths, actions: mpsc::Sender<Action>) -> Self {
        Self {
            paths,
            actions,
            active: Arc::new(AtomicBool::new(false)),
            api: None,
            ledger: None,
            listener: None,
            retry: Instant::now(),
            prune_due: Instant::now() + Duration::from_secs(3600),
            pending: Vec::new(),
        }
    }
    pub fn configure(&mut self, config: Option<Credentials>, active: Arc<AtomicBool>) {
        if self.api.as_ref().map(|api| &api.config) != config.as_ref() {
            self.listener = None;
            self.pending.clear();
            self.api = config.map(Api::new);
            self.retry = Instant::now();
        }
        self.active = active;
    }
    pub fn tick(&mut self) -> Listening {
        if self.api.is_none() || !self.active.load(Ordering::Acquire) {
            return Listening::Disabled;
        }
        if self.listener.is_none() && !self.paths.app.join(SDK).is_file() {
            return Listening::MissingSdk;
        }
        if self.ledger.is_none() && Instant::now() >= self.retry {
            self.ledger = Ledger::open(&self.paths).ok();
        }
        if Instant::now() >= self.prune_due {
            if let Some(ledger) = &self.ledger {
                let _ = ledger.prune(crate::now() as i64);
            }
            prune_referenced_images(&self.paths.runtime);
            self.prune_due = Instant::now() + Duration::from_secs(3600);
        }
        if self
            .listener
            .as_mut()
            .is_some_and(|listener| !matches!(listener.child.try_wait(), Ok(None)))
        {
            self.listener = None;
            self.retry = Instant::now() + Duration::from_secs(10);
        }
        if self.listener.is_none() {
            if Instant::now() < self.retry {
                return Listening::Interrupted;
            }
            let api = self.api.as_ref().unwrap();
            self.listener = Listener::start(&self.paths, &api.config).ok();
            self.retry = Instant::now() + Duration::from_secs(10);
            if self.listener.is_none() || self.ledger.is_none() {
                return Listening::Interrupted;
            }
            return Listening::Starting;
        }
        for _ in 0..4 {
            let listener = self.listener.as_mut().unwrap();
            match listener.inbox.try_recv() {
                Ok(Frame::Connection { connected }) => listener.connected = connected,
                Ok(Frame::Reply(event)) => self.receive(event),
                Ok(Frame::SelectReply { request, sender, message, until }) => {
                    let title = self.select_reply(&sender, &message, until);
                    self.listener.as_mut().unwrap().reply_selection_ack(request, &title);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.listener = None;
                    self.retry = Instant::now() + Duration::from_secs(10);
                    return Listening::Interrupted;
                }
            }
        }
        let api = self.api.as_mut().unwrap();
        self.pending.retain(|pending| {
            let outcome = match pending.result.try_recv() {
                Ok(outcome) => outcome,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.expires => return true,
                Err(_) => Outcome::Unconfirmed,
            };
            api.reply_outcome(&pending.id, outcome);
            false
        });
        if self.ledger.is_none() {
            Listening::Interrupted
        } else if !self
            .listener
            .as_ref()
            .is_some_and(|listener| listener.connected)
        {
            Listening::Starting
        } else if api.config.recipient.is_empty() {
            Listening::Pairing
        } else {
            Listening::Configured
        }
    }
    fn select_reply(&self, sender: &str, message: &str, until: i64) -> String {
        let now = crate::now();
        if !self.active.load(Ordering::Acquire) || !valid_id(message, "om_")
            || until < (now * 1000.) as i64 || until > (now * 1000.) as i64 + 2500
        {
            return String::new();
        }
        let Some(api) = &self.api else { return String::new() };
        if sender != api.config.recipient || !api.config.ready() {
            return String::new();
        }
        let Some(route) = self.ledger.as_ref()
            .and_then(|ledger| ledger.select_reply(&api.config, message, now as i64).ok().flatten())
        else { return String::new() };
        let title: String = route.title.chars().filter(|ch| !ch.is_control()).take(60).collect();
        if title.trim().is_empty() { Provider::of(&route.thread).label().into() } else { title }
    }
    fn receive(&mut self, event: Incoming) {
        let Some(ledger) = &self.ledger else { return };
        let api = self.api.as_mut().unwrap();
        let now = crate::now() as i64;
        if !self.active.load(Ordering::Acquire) || !event.valid(now * 1000) {
            return;
        }
        if event.images.is_empty() && event.text.trim() == "/whoami"
            && (api.config.recipient.is_empty() || api.config.recipient == event.sender)
        {
            if ledger.claim(&api.config, &event.id, now).unwrap_or(false) {
                api.reply(&event.id, &format!("你的 Open ID\n{}", event.sender));
            }
            return;
        }
        if event.sender != api.config.recipient {
            return;
        }
        if !ledger.claim(&api.config, &event.id, now).unwrap_or(false) {
            return;
        }
        let route = ledger.resolve_incoming(&api.config, event.quote.as_deref(), now);
        let Ok(Some(route)) = route else {
            api.reply(
                &event.id,
                "没有匹配到可回复的会话。请引用「AI 协作」发出的会话通知。",
            );
            return;
        };
        let antigravity = crate::antigravity::id(&route.thread).is_some();
        if !background_reply_supported(&route.thread) {
            api.reply_outcome(&event.id, if antigravity {
                Outcome::AntigravitySidecarUnavailable
            } else {
                Outcome::BackgroundUnavailable
            });
            return;
        }
        if self.pending.len() >= 16 || !routable(&route.thread) {
            api.reply_outcome(&event.id, Outcome::Unavailable);
            return;
        }
        let (result, receive) = mpsc::channel();
        let images = match api.images(&self.paths.runtime, &event.id, &event.images) {
            Ok(images) => images,
            Err(_) => {
                api.reply(&event.id, "图片下载失败。请检查机器人是否有读取消息资源的权限。每条最多支持 4 张图片、单张 10 MB、合计 24 MB。");
                return;
            }
        };
        let before = Instant::now() + Duration::from_secs(45);
        let request = CodexReply {
            thread: route.thread,
            text: event.text,
            images,
            result,
            enabled: self.active.clone(),
            before,
        };
        if self.actions.send(Action::FeishuReply(request)).is_err() {
            api.reply_outcome(&event.id, Outcome::Unavailable);
            return;
        }
        self.pending.push(Pending {
            id: event.id,
            result: receive,
            expires: before + Duration::from_secs(30),
        });
    }
    pub fn notify(&mut self, message: &Message, proceed: impl Fn() -> bool) -> Status {
        let route = message.chat.as_ref().filter(|chat| routable(&chat.id)).map(|chat| Route {
            thread: chat.id.clone(),
            title: chat.title.clone(),
        });
        let Some(api) = self.api.as_mut().filter(|api| api.config.ready()) else {
            return Status::Connection;
        };
        if route.is_some() && self.ledger.is_none() {
            self.ledger = Ledger::open(&self.paths).ok();
        }
        let routing = match (route.as_ref(), self.ledger.as_ref()) {
            (Some(route), Some(ledger)) => Some((route, ledger)),
            (Some(_), None) => return Status::Connection,
            (None, _) => None,
        };
        let icon = if proceed() {
            message.feishu_preview.as_ref().zip(self.ledger.as_ref())
                .and_then(|(preview, ledger)| api.source_icon(ledger, preview.provider))
        } else { return Status::Idle; };
        let options = FeishuCardOptions { icon: icon.as_deref(),
            reply: routing.is_some_and(|(route, _)| background_reply_supported(&route.thread)) };
        let mut files = None;
        let mut attempts = 0;
        let Ok(cards) = message.feishu_payloads_with_images(false, options, |target| {
            if attempts >= MAX_IMAGES || !proceed() { return None; }
            let chat = message.chat.as_ref()?;
            let files = files.get_or_insert_with(|| super::feishu_images::LocalImages::new(&self.paths, &chat.id));
            let image = files.read(target)?;
            attempts += 1;
            api.upload_image(&image.bytes, image.extension, image.mime).ok()
        }) else {
            return Status::InvalidResponse;
        };
        for (index, card) in cards.iter().enumerate() {
            if !proceed() {
                return Status::Idle;
            }
            if index > 0 {
                thread::sleep(Duration::from_millis(650));
            }
            if !proceed() {
                return Status::Idle;
            }
            let Ok(id) = api.notify(card) else {
                return Status::Connection;
            };
            if let Some((route, ledger)) = routing {
                if ledger.save(&api.config, &id, route, crate::now() as i64).is_err() {
                    return Status::InvalidResponse;
                }
            }
        }
        Status::Accepted
    }
}

fn receipt(outcome: Outcome) -> Option<&'static str> {
    match outcome {
        Outcome::Sent => None,
        Outcome::Busy => Some("目标会话正在运行、等待输入，或已有草稿。本次未发送。"),
        Outcome::AntigravityMissingSession => Some("Antigravity 桌面端找不到原会话。本次未发送。"),
        Outcome::AntigravityActiveSession => Some("Antigravity 拒绝在当前会话运行时接收这条消息。请先查看原会话。"),
        Outcome::AntigravityImageBridgeOld => Some("当前运行的 Antigravity Sidecar 不支持图片。请更新并重新加载 Sidecar。本次未发送。"),
        Outcome::AntigravityInvalidImages => Some("Antigravity 图片不可读取、格式无效或超出限制。本次未发送。"),
        Outcome::AntigravitySidecarUnavailable => Some("Antigravity 桌面回复连接不可用。请确认桌面端已打开，并已启用 Session Bar 的 Sidecar。"),
        Outcome::Unavailable => Some("暂时无法定位目标会话或确认发送控件。本次未发送。"),
        Outcome::BackgroundUnavailable => Some("此应用暂时没有可用的后台回复接口。请直接在该应用回复。"),
        Outcome::Unconfirmed => Some("投递结果未确认，请先查看原会话，避免重复发送。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_message_identity_and_quote_select_a_single_original_chat() -> Result<()> {
        let config = Credentials {
            app_id: "cli_0123456789abcdef".into(),
            secret: "example".into(),
            recipient: "ou_owner".into(),
        };
        assert!(config.ready());
        let db = Ledger::initialize(Connection::open_in_memory()?)?;
        let older = Route {
            thread: "00000000-0000-4000-8000-000000000001".into(),
            title: "旧会话".into(),
        };
        let latest = Route {
            thread: "00000000-0000-4000-8000-000000000002".into(),
            title: "最新会话".into(),
        };
        db.save(&config, "om_first", &older, 100)?;
        db.save(&config, "om_next", &latest, 101)?;
        assert_eq!(db.resolve(&config, Some("om_first"), 102)?.as_ref(), Some(&older));
        assert_eq!(db.resolve(&config, None, 102)?.as_ref(), Some(&latest));
        assert!(db.resolve(&config, Some("om_unknown"), 102)?.is_none());
        let other = Credentials {
            recipient: "ou_other".into(),
            ..config.clone()
        };
        assert!(db.resolve(&other, None, 102)?.is_none());
        assert!(db.select_reply(&other, "om_first", 102)?.is_none());
        assert_eq!(db.select_reply(&config, "om_first", 102)?.as_ref(), Some(&older));
        assert_eq!(db.resolve_incoming(&config, None, 103)?.as_ref(), Some(&older));
        assert_eq!(db.resolve_incoming(&config, None, 104)?.as_ref(), Some(&latest));
        db.select_reply(&config, "om_first", 105)?;
        assert_eq!(db.resolve_incoming(&config, Some("om_next"), 106)?, Some(latest));
        db.select_reply(&config, "om_first", 107)?;
        assert!(db.resolve_incoming(&config, None, 108 + REPLY_SELECTION_TTL)?.is_none());
        assert!(db
            .resolve(&config, Some("om_first"), 100 + ROUTE_TTL + 1)?
            .is_none());
        assert!(db.claim(&config, "om_reply", 100)?);
        assert!(!db.claim(&config, "om_reply", 101)?);
        assert_eq!(receipt(Outcome::Sent), None);
        assert!(receipt(Outcome::Busy).is_some());
        Ok(())
    }

    #[test]
    fn listener_frame_accepts_unicode_and_checks_stale_or_invalid_input() -> Result<()> {
        let event: Frame = serde_json::from_value(json!({"kind":"reply","sender":"ou_owner",
            "id":"om_reply","quote":"om_notification","at":"100000","text":"把结果写到 README。"}))?;
        let Frame::Reply(event) = event else {
            panic!("expected a reply event")
        };
        assert!(event.valid(100_000));
        assert!(!event.valid(100_000 + INCOMING_TTL_MS + 1));
        assert!(!event.valid(1_000));
        assert_eq!(event.quote.as_deref(), Some("om_notification"));
        Ok(())
    }

    #[test]
    fn listener_frame_accepts_image_only_replies_and_rejects_invalid_resource_keys() -> Result<()> {
        let mut payload = json!({"kind":"reply","sender":"ou_owner","id":"om_reply",
            "quote":"om_notification","at":"100000","text":"","images":["img_v2_example"]});
        let Frame::Reply(event) = serde_json::from_value(payload.clone())? else {
            panic!("expected a reply event")
        };
        assert!(event.valid(100_000));
        assert_eq!(event.images, ["img_v2_example"]);
        payload["images"] = json!(["img_v2_../example"]);
        let Frame::Reply(invalid) = serde_json::from_value(payload)? else {
            panic!("expected a reply event")
        };
        assert!(!invalid.valid(100_000));
        Ok(())
    }

    #[test]
    fn codex_photo_reference_outlives_the_reply_job() -> Result<()> {
        let tmp = crate::guard::test_workspace().join("tmp").canonicalize()?;
        let directory = tmp.join(format!("feishu-reference-test-{:016x}", rand::random::<u64>()));
        fs::create_dir(&directory)?;
        let image = directory.join("Feishu-image-1.png");
        fs::write(&image, [])?;
        let mut batch = ReplyImages { directory: Some(directory.clone()), files: vec![image.clone()], retained: false };
        let prompt = batch.codex_prompt("请看截图")?;
        assert!(prompt.starts_with("请看截图"));
        assert_eq!(serde_json::from_str::<Vec<PathBuf>>(prompt.split_once('\n').unwrap().1
            .trim_start().split_once('\n').unwrap().1)?, vec![image.clone()]);
        drop(batch);
        assert!(image.is_file());
        fs::remove_file(image)?;
        fs::remove_file(directory.join(RETAINED_IMAGES_MARKER))?;
        fs::remove_dir(directory)?;
        assert_eq!(ReplyImages::default().codex_prompt("普通回复")?, "普通回复");
        Ok(())
    }

    #[test]
    fn incoming_event_dispatches_only_once_to_the_quoted_codex_chat() -> Result<()> {
        let config = Credentials {
            app_id: "cli_0123456789abcdef".into(),
            secret: "example".into(),
            recipient: "ou_owner".into(),
        };
        let db = Ledger::initialize(Connection::open_in_memory()?)?;
        let route = Route {
            thread: "00000000-0000-4000-8000-000000000001".into(),
            title: "原来那条会话".into(),
        };
        let now = crate::now() as i64;
        db.save(&config, "om_old_notice", &route, now)?;
        db.save(
            &config,
            "om_new_notice",
            &Route {
                thread: "00000000-0000-4000-8000-000000000002".into(),
                title: "新通知".into(),
            },
            now,
        )?;
        let (actions, outbound) = mpsc::channel();
        let app = std::env::current_dir()?;
        let mut worker = Worker::new(
            Paths {
                app: app.clone(),
                home: app.clone(),
                runtime: app,
                instance: String::new(),
            },
            actions,
        );
        worker.ledger = Some(db);
        let enabled = Arc::new(AtomicBool::new(true));
        worker.configure(Some(config), enabled.clone());
        let event = |sender: &str, id: &str, quote: Option<&str>| Incoming {
            sender: sender.into(),
            id: id.into(),
            quote: quote.map(str::to_owned),
            at: (now * 1000).to_string(),
            text: "请补一段结论。".into(),
            images: Vec::new(),
        };
        worker.receive(event("ou_intruder", "om_invalid", Some("om_old_notice")));
        assert!(outbound.try_recv().is_err());
        worker.receive(event("ou_owner", "om_reply", Some("om_old_notice")));
        worker.receive(event("ou_owner", "om_reply", Some("om_old_notice")));
        let Action::FeishuReply(job) = outbound.try_recv()? else {
            panic!("expected a Codex follow-up")
        };
        assert_eq!(job.thread, route.thread);
        assert_eq!(job.text, "请补一段结论。");
        assert!(outbound.try_recv().is_err());
        assert!(job.active());
        worker.receive(event("ou_owner", "om_without_quote", None));
        let Action::FeishuReply(latest) = outbound.try_recv()? else {
            panic!("expected a follow-up to the latest notification")
        };
        assert_eq!(latest.thread, "00000000-0000-4000-8000-000000000002");
        enabled.store(false, Ordering::Release);
        assert!(!job.active());
        Ok(())
    }
}
