pub(crate) mod remote;
use crate::{
    data::{quotas, Catalog, Store},
    now, Paths, Shared, State, Stop,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum Action {
    CapacityRetry(crate::capacity_retry::Request),
    FeishuReply(crate::push::feishu_reply::CodexReply),
    Navigate(String, Option<crate::reveal::Target>),
    Icon(String, String),
    Refresh,
}

// Reduce the page size after a desktop timeout without omitting older chats.
struct ListLimit {
    limit: usize,
    probe_at: Option<Instant>,
}
impl Default for ListLimit {
    fn default() -> Self { Self { limit: 20, probe_at: None } }
}
impl ListLimit {
    fn request(&self, now: Instant) -> usize {
        if self.probe_at.is_some_and(|at| now >= at) { 20 } else { self.limit }
    }
    fn success(&mut self, requested: usize) {
        if requested == 20 { *self = Self::default(); }
    }
    fn failed(&mut self, requested: usize, error: &str, now: Instant) {
        if !error.contains("Desktop request timed out") { return; }
        // A one-row page would require hundreds of calls to rebuild history.
        self.limit = if requested >= 20 { 10 } else { 5 };
        self.probe_at = Some(now + Duration::from_secs(300));
    }
}

// The recent sidebar snapshot is bounded; history mode provides all local
// unarchived chat statuses through cursor pages. Never publish an incomplete
// scan as fresh, because it could hide a running or capacity-failed chat.
fn history_statuses(limit:usize, fetch:impl FnMut(Option<&str>,usize)->Result<Value>)->Result<Vec<Value>>{
    history_statuses_for("local",limit,fetch)
}
fn history_statuses_for(host:&str,limit:usize, mut fetch:impl FnMut(Option<&str>,usize)->Result<Value>)->Result<Vec<Value>>{
    let mut cursor:Option<String>=None;let mut seen=std::collections::HashSet::new();let mut rows=Vec::new();
    loop {
        // Fall back to the local projection before retrying with a smaller
        // page, rather than waiting through five consecutive timeouts.
        let page=fetch(cursor.as_deref(),limit).context("Could not read all chat status pages")?;
        let entries=page["threads"].as_array().context("Chat status page lacks threads")?;
        anyhow::ensure!(entries.len()<=limit,"Chat status page exceeded its requested limit");
        rows.extend(entries.iter().filter(|entry|entry["kind"]=="codex" && entry["hostId"]==host).cloned());
        match page.get("nextCursor"){
            None|Some(Value::Null)=>break,
            Some(Value::String(next)) if !next.is_empty()=>{
                anyhow::ensure!(seen.insert(next.clone()) && seen.len()<=10000,"Chat status page cursor did not advance");cursor=Some(next.clone());
            },
            _=>bail!("Invalid chat status page cursor"),
        }
    }
    Ok(rows)
}
fn local_status_payload(rpc:&mut Rpc, ctx:&str, limit:usize, sections:&Value)->Result<Value>{
    let rows=history_statuses(limit, |cursor,limit|{
        let mut args=json!({"mode":"history","source":"codex","hostId":"local","limit":limit});
        if let Some(cursor)=cursor {args["cursor"]=json!(cursor);}
        rpc.read_tool("list_threads",args,ctx)
    })?;
    let mut payload=json!({"sections":sections});
    payload["threads"]=Value::Array(rows);
    Ok(payload)
}

// Reuse recent snapshots for previously active chats; only query missing IDs.
// Unavailable snapshots remain tracked and never authorize a continuation.
fn priority_statuses(tracked:&mut Vec<String>,payload:&Value,mut fetch:impl FnMut(&str)->Result<Value>)->(Vec<Value>,bool){
    let mut output=Vec::new();let mut finished=std::collections::HashSet::new();let mut incomplete=false;
    for id in tracked.iter(){
        let recent=["pinnedThreads","threads"].iter().flat_map(|key|payload[*key].as_array().into_iter().flatten()).find(|row|row["id"].as_str()==Some(id));
        let status=if let Some(row)=recent {row["status"].as_str().map(str::to_owned)} else {
            match fetch(id){Ok(value) if value["thread"]["id"].as_str()==Some(id)=>value["thread"]["status"]["type"].as_str().map(str::to_owned),_=>None}
        };
        if let Some(status)=status {
            if !matches!(status.as_str(),"active"|"busy"|"running"|"inProgress"){finished.insert(id.clone());}
            if recent.is_none(){output.push(json!({"kind":"codex","hostId":"local","id":id,"status":status}));}
        } else {incomplete=true;}
    }
    tracked.retain(|id|!finished.contains(id));(output,incomplete)
}
fn merge_priority(payload:&mut Value,mut priority:Vec<Value>){
    if let Some(rows)=payload.get_mut("threads").and_then(Value::as_array_mut){priority.append(rows);*rows=priority;}
}
// The desktop list reports "active" for both working and waiting threads.
// Read only active threads for the native flags, with a short cache so that
// frequent list refreshes do not repeatedly query every session.
fn mark_attention(payload: &mut Value, cache: &mut std::collections::HashMap<String,(Instant,bool)>, now: Instant, mut fetch: impl FnMut(&str)->Result<Value>) {
    let ids: std::collections::HashSet<String> = ["pinnedThreads","threads"].iter()
        .flat_map(|key| payload[*key].as_array().into_iter().flatten())
        .filter(|row| row["kind"]=="codex" && row["hostId"]=="local" && matches!(row["status"].as_str(),Some("active"|"busy"|"running"|"inProgress")))
        .filter_map(|row| row["id"].as_str().map(str::to_owned)).collect();
    cache.retain(|id,_| ids.contains(id));
    // Current desktop versions already include activeFlags, including an
    // empty array for working turns. Only older responses need read_thread.
    for row in payload["threads"].as_array().into_iter().flatten() {
        if let (Some(id), Some(flags)) = (row["id"].as_str(), row["activeFlags"].as_array()) {
            if ids.contains(id) && row["hostId"]=="local" && row["kind"]=="codex" {
                let waiting=flags.iter().any(|v| matches!(v.as_str(),Some("waitingOnUserInput"|"waitingOnApproval")));
                cache.insert(id.to_owned(),(now,waiting));
            }
        }
    }
    for id in &ids {
        if cache.get(id).is_none_or(|(at,_)| now.saturating_duration_since(*at)>=Duration::from_secs(5)) {
            if let Ok(value)=fetch(id) {
                if value["thread"]["id"].as_str()==Some(id.as_str()) {
                    let status=&value["thread"]["status"];
                    if status["type"].as_str()==Some("active") {
                        let waiting=status["activeFlags"].as_array().is_some_and(|flags| flags.iter().any(|v| matches!(v.as_str(),Some("waitingOnUserInput"|"waitingOnApproval"))));
                        cache.insert(id.clone(),(now,waiting));
                    }
                }
            }
        }
    }
    for key in ["pinnedThreads","threads"] {
        if let Some(rows)=payload[key].as_array_mut() {
            for row in rows {
                if let Some((at,true))=row["id"].as_str().and_then(|id|cache.get(id)) {
                    if now.saturating_duration_since(*at)<Duration::from_secs(5) && matches!(row["status"].as_str(),Some("active"|"busy"|"running"|"inProgress")) {row["status"]=json!("needsAttention");}
                }
            }
        }
    }
}
pub struct Rpc {
    paths: Paths,
    stop: Stop,
    child: Option<Child>,
    input: Option<ChildStdin>,
    replies: Option<mpsc::Receiver<Value>>,
    next: u64,
    pipe: String,
    timeout: Duration,
}
impl Rpc {
    pub fn new(paths: &Paths, stop: Stop) -> Self {
        Self {
            paths: paths.clone(),
            stop,
            child: None,
            input: None,
            replies: None,
            next: 0,
            pipe: String::new(),
            timeout: Duration::from_secs(15),
        }
    }
    fn start(&mut self) -> Result<()> {
        self.close();
        let node = find_node().context("Node.js was not found")?;
        let root = self
            .paths
            .home
            .join("plugins/cache/openai-bundled/codex-app-tools");
        let mut adapters: Vec<_> = fs::read_dir(root)?
            .filter_map(|entry| entry.ok())
            .map(|e| e.path().join("server.mjs"))
            .filter(|p| p.is_file())
            .collect();
        // Bundled files can retain old packaging timestamps after an update.
        adapters.sort_by_key(|p| (p.parent().and_then(Path::file_name).map(|n|n.to_string_lossy().split('.').filter_map(|v|v.parse::<u64>().ok()).collect::<Vec<_>>()).unwrap_or_default(),fs::metadata(p).and_then(|m| m.modified()).ok()));
        let adapter = adapters
            .pop()
            .context("Codex Desktop App Tools adapter unavailable")?;
        let configured = env::var("CODEX_APP_TOOLS_PIPE_PATH")
            .ok()
            .filter(|p| Path::new(p).exists());
        self.pipe = if let Some(p) = configured {
            p
        } else {
            let pipes: Vec<String> = fs::read_dir(r"\\.\pipe\")?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("codex-app-tools-"))
                .map(|n| format!(r"\\.\pipe\{n}"))
                .collect();
            anyhow::ensure!(
                pipes.len() == 1,
                "Cannot uniquely identify the Codex desktop connection"
            );
            pipes[0].clone()
        };
        let error_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.paths.runtime.join("rust-desktop-stderr.log"))?;
        let mut child = node
            .command()
            .arg("--max-semi-space-size=2")
            .arg(adapter)
            .env("CODEX_APP_TOOLS_PIPE_PATH", &self.pipe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(error_file)
            .creation_flags(0x08000000)
            .spawn()?;
        let stdout = child.stdout.take().context("Adapter stdout unavailable")?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match (&mut reader).take(1024 * 1024).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    _ => {}
                }
                if line.last() != Some(&b'\n') {
                    break;
                }
                if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                    if v.get("id").is_some() && sender.send(v).is_err() {
                        return;
                    }
                }
            }
            let _ = sender.send(json!({"id":-1,"error":{"message":"Desktop connection closed"}}));
        });
        self.input = child.stdin.take();
        self.child = Some(child);
        self.replies = Some(receiver);
        self.call_raw("initialize",json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"codex-session-bar-rust","version":env!("CARGO_PKG_VERSION")}}))?;
        self.write(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(())
    }
    fn write(&mut self, value: &Value) -> Result<()> {
        let input = self.input.as_mut().context("Desktop not connected")?;
        serde_json::to_writer(&mut *input, value)?;
        input.write_all(b"\n")?;
        input.flush()?;
        Ok(())
    }
    fn call_raw(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + self.timeout;
        while Instant::now() < deadline && !self.stop.load(Ordering::Relaxed) {
            match self
                .replies
                .as_ref()
                .context("Desktop reader unavailable")?
                .recv_timeout(Duration::from_millis(100))
            {
                Ok(v) if v["id"].as_u64() == Some(id) || v["id"].as_i64() == Some(-1) => {
                    if let Some(e) = v.get("error") {
                        bail!("{}", e["message"].as_str().unwrap_or("Desktop error"));
                    }
                    return Ok(v["result"].clone());
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => bail!("Desktop connection closed"),
            }
        }
        bail!("Desktop request timed out")
    }
    pub fn tool(&mut self, name: &str, args: Value, context: &str) -> Result<Value> {
        self.tool_attempts(name, args, context, 2)
    }
    fn tool_once(&mut self,name:&str,args:Value,context:&str)->Result<Value>{self.tool_attempts(name,args,context,1)}
    fn read_tool(&mut self, name: &str, args: Value, context: &str) -> Result<Value> {
        // Background retries are scheduled externally; avoid chaining two
        // blocking requests before allowing the other source to update.
        self.tool_attempts(name, args, context, 1)
    }
    fn tool_attempts(&mut self, name: &str, args: Value, context: &str, attempts: usize) -> Result<Value> {
        for attempt in 0..attempts {
            if self
                .child
                .as_mut()
                .map_or(true, |p| p.try_wait().ok().flatten().is_some())
                || !Path::new(&self.pipe).exists()
            {
                if let Err(error)=self.start(){self.close();return Err(error);}
            }
            match self.call_raw(
                "tools/call",
                json!({"name":name,"arguments":args,"_meta":{"codexThreadId":context}}),
            ) {
                Ok(result) => return payload(&result),
                Err(e) => {
                    self.close();
                    if attempt + 1 == attempts || self.stop.load(Ordering::Relaxed) {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }
    fn close(&mut self) {
        self.input.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.replies.take();
    }
}
impl Drop for Rpc {
    fn drop(&mut self) {
        self.close();
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeRuntime {
    pub(crate) executable: PathBuf,
    pub(crate) electron_as_node: bool,
}

impl NodeRuntime {
    pub(crate) fn standalone(executable: PathBuf) -> Self {
        Self { executable, electron_as_node: false }
    }

    pub(crate) fn electron(executable: PathBuf) -> Self {
        Self { executable, electron_as_node: true }
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        if self.electron_as_node {
            command.env("ELECTRON_RUN_AS_NODE", "1");
        } else {
            command.env_remove("ELECTRON_RUN_AS_NODE");
        }
        command
    }
}

struct NodeSearch<'a> {
    env_node: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    app_data: Option<PathBuf>,
    appx_packages: &'a [(String, PathBuf)],
    antigravity_exe: Option<PathBuf>,
    path_env: Option<std::ffi::OsString>,
}

pub(crate) fn find_node() -> Option<NodeRuntime> {
    let appx_packages = appx_package_roots();
    resolve_node(NodeSearch {
        env_node: env::var_os("CODEX_MCP_NODE_PATH").map(PathBuf::from),
        local_app_data: env::var_os("LOCALAPPDATA").map(PathBuf::from),
        app_data: env::var_os("APPDATA").map(PathBuf::from),
        appx_packages: &appx_packages,
        antigravity_exe: crate::antigravity::executable(),
        path_env: env::var_os("PATH"),
    })
}

fn resolve_node(search: NodeSearch<'_>) -> Option<NodeRuntime> {
    if let Some(path) = search.env_node.filter(|p| p.is_file()) {
        return Some(NodeRuntime::standalone(path));
    }
    if let Some(path) = codex_bundled_node(search.local_app_data.as_deref(), search.appx_packages) {
        return Some(NodeRuntime::standalone(path));
    }
    if let Some(path) = claude_bundled_node(
        search.local_app_data.as_deref(),
        search.app_data.as_deref(),
        search.appx_packages,
    ) {
        return Some(NodeRuntime::standalone(path));
    }
    if let Some(exe) = search.antigravity_exe.filter(|p| p.is_file()) {
        return Some(NodeRuntime::electron(exe));
    }
    search
        .path_env
        .and_then(|paths| {
            env::split_paths(&paths)
                .map(|p| p.join("node.exe"))
                .find(|p| p.is_file())
        })
        .map(NodeRuntime::standalone)
}

fn codex_bundled_node(local: Option<&Path>, packages: &[(String, PathBuf)]) -> Option<PathBuf> {
    if let Some(path) = local.and_then(|l| bundled_nodes(&l.join("OpenAI/Codex/runtimes/cua_node")).into_iter().next()) {
        return Some(path);
    }
    if let Some(path) = sorted_package_executable(packages, "openai.codex_", &["app/resources/cua_node/bin/node.exe"]) {
        return Some(path);
    }
    if let Some(path) = sorted_package_executable(packages, "openai.codexprimaryruntime.", &["dependencies/node/bin/node.exe"]) {
        return Some(path);
    }
    local
        .map(|l| l.join("Programs/Codex/resources/cua_node/bin/node.exe"))
        .filter(|p| p.is_file())
}

fn claude_bundled_node(
    local: Option<&Path>,
    app_data: Option<&Path>,
    packages: &[(String, PathBuf)],
) -> Option<PathBuf> {
    const STORE_RELS: &[&str] = &[
        "app/resources/node/bin/node.exe",
        "resources/node/bin/node.exe",
        "app/resources/node.exe",
        "node.exe",
    ];
    const INSTALL_RELS: &[&str] = &[
        "resources/node/bin/node.exe",
        "resources/node.exe",
        "node.exe",
    ];
    if let Some(path) = sorted_package_executable(packages, "claude_", STORE_RELS) {
        return Some(path);
    }
    if let Some(local) = local {
        let anthropic = local.join("AnthropicClaude");
        if let Some(path) = INSTALL_RELS.iter().map(|rel| anthropic.join(rel)).find(|p| p.is_file()) {
            return Some(path);
        }
        let mut app_dirs: Vec<_> = fs::read_dir(&anthropic)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .take(32)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.to_ascii_lowercase().starts_with("app-") || !e.path().is_dir() {
                    return None;
                }
                let exe = INSTALL_RELS.iter().map(|rel| e.path().join(rel)).find(|p| p.is_file())?;
                let modified = fs::metadata(&exe).and_then(|m| m.modified()).ok();
                Some((msix_version(&name), modified, name, exe))
            })
            .collect();
        app_dirs.sort_by(|a, b| (b.0.cmp(&a.0)).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));
        if let Some((_, _, _, exe)) = app_dirs.into_iter().next() {
            return Some(exe);
        }
        let programs = local.join("Programs/claude");
        if let Some(path) = INSTALL_RELS.iter().map(|rel| programs.join(rel)).find(|p| p.is_file()) {
            return Some(path);
        }
        for entry in fs::read_dir(local.join("Claude-Data")).into_iter().flatten().filter_map(|e| e.ok()).take(32) {
            let sub = entry.path();
            if !sub.is_dir() {
                continue;
            }
            let direct = sub.join("node/bin/node.exe");
            if direct.is_file() {
                return Some(direct);
            }
            if let Some(path) = bundled_nodes(&sub.join("runtimes/node")).into_iter().next() {
                return Some(path);
            }
        }
    }
    if let Some(roaming) = app_data {
        let claude = roaming.join("Claude");
        for rel in ["node/bin/node.exe", "node.exe"] {
            let p = claude.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(path) = bundled_nodes(&claude.join("runtimes/node")).into_iter().next() {
            return Some(path);
        }
    }
    None
}

fn desktop_cli() -> Option<PathBuf> {
    sorted_package_executable(&appx_package_roots(), "openai.codex_", &["app/resources/codex.exe"])
        .or_else(|| env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .map(|dir| dir.join("Programs/Codex/resources/codex.exe")).filter(|exe| exe.is_file()))
}

fn sorted_package_executable(packages: &[(String, PathBuf)], prefix: &str, rel_paths: &[&str]) -> Option<PathBuf> {
    let mut hits: Vec<_> = packages
        .iter()
        .filter(|(name, _)| name.to_ascii_lowercase().starts_with(prefix))
        .filter_map(|(name, root)| {
            let exe = rel_paths.iter().map(|rel| root.join(rel)).find(|p| p.is_file())?;
            let modified = fs::metadata(&exe).and_then(|m| m.modified()).ok();
            Some((msix_version(name), modified, name.clone(), exe))
        })
        .collect();
    hits.sort_by(|a, b| (b.0.cmp(&a.0)).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));
    hits.into_iter().next().map(|(_, _, _, exe)| exe)
}

fn msix_version(name: &str) -> Vec<u64> {
    let version = name
        .strip_prefix("app-")
        .or_else(|| name.split('_').nth(1))
        .unwrap_or("");
    version.split('.').filter_map(|part| part.parse::<u64>().ok()).collect()
}

struct RegKey(windows::Win32::System::Registry::HKEY);
impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
        }
    }
}

fn reg_query_string(key: windows::Win32::System::Registry::HKEY, name: windows::core::PCWSTR) -> Option<PathBuf> {
    use windows::Win32::{
        Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS},
        System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE},
    };
    let mut kind = REG_VALUE_TYPE(0);
    let mut bytes: u32 = 1024;
    let mut buf = vec![0u8; bytes as usize];
    let status = unsafe {
        RegQueryValueExW(key, name, None, Some(&mut kind), Some(buf.as_mut_ptr()), Some(&mut bytes))
    };
    let status = if status == ERROR_MORE_DATA && (2..=65_536).contains(&bytes) {
        buf.resize(bytes as usize, 0);
        unsafe {
            RegQueryValueExW(key, name, None, Some(&mut kind), Some(buf.as_mut_ptr()), Some(&mut bytes))
        }
    } else {
        status
    };
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let len = (bytes as usize).min(buf.len()) / 2;
    let mut units = Vec::with_capacity(len);
    for chunk in buf[..len * 2].chunks_exact(2) {
        units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    while units.last() == Some(&0) {
        units.pop();
    }
    let path = PathBuf::from(String::from_utf16(&units).ok()?);
    path.is_absolute().then_some(path)
}

fn appx_package_roots() -> Vec<(String, PathBuf)> {
    use windows::{
        core::{w, PCWSTR, PWSTR},
        Win32::{
            Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
            System::Registry::{RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ},
        },
    };
    let mut raw = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\Repository\\Packages"),
            0,
            KEY_READ,
            &mut raw,
        )
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let packages = RegKey(raw);
    let mut roots = Vec::new();
    for index in 0..8192u32 {
        let mut name_buf = [0u16; 260];
        let mut name_len = name_buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                packages.0,
                index,
                PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS {
            continue;
        }
        let slice = &name_buf[..name_len as usize];
        let Ok(name) = String::from_utf16(slice) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !(lower.starts_with("openai.codex_")
            || lower.starts_with("openai.codexprimaryruntime.")
            || lower.starts_with("claude_"))
        {
            continue;
        }
        let mut wide = slice.to_vec();
        wide.push(0);
        let mut sub_raw = HKEY::default();
        if unsafe { RegOpenKeyExW(packages.0, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut sub_raw) }
            != ERROR_SUCCESS
        {
            continue;
        }
        let sub = RegKey(sub_raw);
        if let Some(root) = reg_query_string(sub.0, w!("PackageRootFolder")) {
            roots.push((name, root));
        }
    }
    roots
}

fn bundled_nodes(root:&Path)->Vec<PathBuf>{
    let mut nodes:Vec<_>=fs::read_dir(root).into_iter().flatten().filter_map(|entry|entry.ok()).take(32).map(|entry|entry.path().join("bin/node.exe")).filter(|p|p.is_file()).collect();
    nodes.sort_by_key(|p|std::cmp::Reverse(fs::metadata(p).and_then(|m|m.modified()).ok()));nodes
}
fn payload(value: &Value) -> Result<Value> {
    if value["isError"].as_bool() == Some(true) {
        bail!(
            "{}",
            value["content"]
                .as_array()
                .and_then(|a| a.iter().find_map(|v| v["text"].as_str()))
                .unwrap_or("Desktop action failed")
        );
    }
    if let Some(content) = value["content"].as_array() {
        for item in content {
            if item["type"] == "text" {
                if let Some(text) = item["text"].as_str() {
                    if let Ok(v) = serde_json::from_str::<Value>(text) {
                        if v.is_object() {
                            return Ok(v);
                        }
                    }
                }
            }
        }
    }
    if let Some(v) = value.get("structuredContent").filter(|v| v.is_object()) {
        return Ok(v.clone());
    }
    bail!("Desktop response did not include structured data")
}
// The Desktop assistant tool can return a successful RPC with renamed=false.
// Only the explicit manual-title case supports a user-driven prefix edit.
fn confirm_icon_change(
    response: &Value, id: &str, label: &str, manual: impl FnOnce() -> Result<()>,
) -> Result<()> {
    anyhow::ensure!(response["threadId"] == id, "Codex did not confirm the target chat");
    if response["renamed"] == false {
        let reason = response["reason"].as_str().unwrap_or("Codex declined the title change");
        if reason.to_ascii_lowercase().contains("manually chosen titles must be preserved") {
            return manual();
        }
        bail!("{reason}");
    }
    anyhow::ensure!(response["title"] == label, "Codex did not confirm the title change");
    Ok(())
}

fn synced_quotas(value: &Value) -> Result<Vec<crate::data::Quota>> {
    let windows = quotas(value);
    anyhow::ensure!(!windows.is_empty(), "Account limits not available yet; retrying");
    Ok(windows)
}
fn context(state: &Shared) -> String {
    state
        .view
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.fixed_thread.clone())
}

pub struct Workers {
    pub actions: mpsc::Sender<Action>,
    handles: Vec<thread::JoinHandle<()>>,
    stop: Stop,
}
impl Workers {
    pub fn start(paths: &Paths, state: &State, stop: &Stop, catalog: &Catalog) -> Self {
        let mut handles = Vec::new();
        let (sender, receiver) = mpsc::channel();
        handles.push(crate::refresh::watch(paths, state.lock().unwrap().refresh_events.clone(), stop.clone()));
        let (p, s, done) = (paths.clone(), state.clone(), stop.clone());
        handles.push(thread::spawn(move || {
            let mut store = Store::new(&p);
            let mut last_id = String::new();
            let mut gate = crate::refresh::Gate::new();
            let mut retry = crate::refresh::Retry::default();
            let events = s.lock().unwrap().refresh_events.clone();
            while !done.load(Ordering::Relaxed) {
                let (id, auto) = {
                    let live = s.lock().unwrap();
                    (
                        if live.auto_thread {
                            live.view.clone()
                        } else {
                            Some(live.fixed_thread.clone())
                        },
                        live.auto_thread,
                    )
                };
                if let Some(id) = id.filter(|id| !id.is_empty()) {
                    let cfg = s.lock().unwrap().refresh_options.clone();
                    if id != last_id { retry.success(); }
                    if retry.waiting() || (id == last_id && !retry.due() && !gate.due(events.generation(), cfg.current_secs, cfg.fallback_secs)) {
                        if retry.pending() { events.wait(events.generation(),Duration::from_secs(1)); }
                        else { gate.pause(&events,cfg.current_secs); }
                        continue;
                    }
                    last_id = id.clone();
                    gate.mark(events.generation());
                    match store.read(&id) {
                        Ok(snapshot) => {
                            retry.success();
                            let mut live = s.lock().unwrap();
                            if (auto && live.auto_thread && live.view.as_deref() == Some(&id))
                                || (!auto && !live.auto_thread && live.fixed_thread == id)
                            {
                                live.snapshot = Some(snapshot);
                                live.snapshot_error.clear();
                            }
                        }
                        Err(e) => {
                            retry.failed();
                            let mut live = s.lock().unwrap();
                            if (auto && live.auto_thread && live.view.as_deref() == Some(&id))
                                || (!auto && !live.auto_thread && live.fixed_thread == id) {
                                live.snapshot_error = format!("{e:#}");
                            }
                        }
                    }
                } else {
                    last_id.clear();
                    retry.success();
                }
                events.wait(events.generation(),Duration::from_secs(1));
            }
        }));
        let (p, s, done) = (paths.clone(), state.clone(), stop.clone());
        handles.push(thread::spawn(move||{
            let mut rpc=Rpc::new(&p,done.clone());let mut store=Store::new(&p);
            let mut last_quota: Option<Instant> = None;
            let mut last_cache: Option<Instant> = None;
            let mut list_retry=crate::refresh::Retry::default();
            let mut list_limit=ListLimit::default();
            let mut sections=Value::Null;
            let mut sidebar_due=Instant::now();
            let mut remote=remote::Monitor::default();
            rpc.timeout=Duration::from_secs(4);
            let mut quota_retry=crate::refresh::Retry::default();
            let events=s.lock().unwrap().refresh_events.clone();let mut gate=crate::refresh::Gate::new();
            let mut capacity_fallback=crate::capacity_retry::NativeFallback::default();
            let mut tracked:Vec<String>=s.lock().unwrap().recent.busy_metrics.iter().map(|row|row.id.clone()).collect();
            let mut attention_cache=std::collections::HashMap::new();
            let mut was_online = false;
            while !done.load(Ordering::Relaxed) {
                let cfg=s.lock().unwrap().refresh_options.clone();
                let forced=s.lock().unwrap().quota_at<0.;
                // Release the Node adapter when the desktop is gone. A
                // minimized window still has bounds and keeps its connection.
                let host = s.lock().unwrap().host;
                let online = unsafe { crate::host::bounds(host) }.is_some();
                let reconnected = online && !was_online;
                if online != was_online {
                    if !online {
                        s.lock().unwrap().remote_codex=Default::default();
                        remote=remote::Monitor::default();
                    }
                    list_retry.success();
                    quota_retry.success();
                    was_online = online;
                }
                if !online {
                    rpc.close();
                }
                // A pending manual quota refresh stays flagged until success;
                // it must not keep refreshing a healthy chat list every second.
                let list_due = if list_retry.pending() { list_retry.due() } else { reconnected || (online && forced && !quota_retry.pending()) || gate.due(events.generation(),cfg.list_secs,cfg.fallback_secs) };
                let quota_due = online && (if quota_retry.pending() { quota_retry.due() } else { reconnected || forced || last_quota.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) });
                let remote_force=reconnected || (forced && !quota_retry.pending());
                let remote_due=online && (remote_force || remote.due());
                if !list_due && !quota_due && !remote_due {
                    if list_retry.pending() || quota_retry.pending() { events.wait(events.generation(),Duration::from_secs(1)); }
                    else { gate.pause(&events,cfg.list_secs); }
                    continue;
                }
                let ctx=context(&s.lock().unwrap());
                if list_due {
                gate.mark(events.generation());
                let requested=list_limit.request(Instant::now());
                let list = if online {
                    local_status_payload(&mut rpc,&ctx,requested,&sections)
                } else {
                    Err(anyhow::anyhow!("Codex Desktop is disconnected"))
                };
                match list.and_then(|mut payload|{
                    let mut next_tracked=tracked.clone();
                    let (priority,priority_incomplete)=priority_statuses(&mut next_tracked,&payload,|id|rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":64}),&ctx));
                    merge_priority(&mut payload,priority);
                    mark_attention(&mut payload,&mut attention_cache,Instant::now(),|id|rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":64}),&ctx));
                    store.recent(&payload).map(|recent|(recent,priority_incomplete,next_tracked))
                }) {
                    Ok((mut recent,priority_incomplete,next_tracked))=>{
                        list_limit.success(requested);
                        tracked=next_tracked;
                        if priority_incomplete {recent.error="Some live statuses are temporarily unavailable".into();}
                        let capacity_enabled=s.lock().unwrap().capacity_options.enabled;
                        capacity_fallback.resolve(&p,&mut recent,capacity_enabled,|id|rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":256}),&ctx));
                        for row in &recent.busy_metrics {if !tracked.contains(&row.id){tracked.push(row.id.clone());}}
                        list_retry.success();
                        let mut live=s.lock().unwrap();
                        recent.carry_read_state(&live.recent);
                        recent.apply_opened(&mut live.opened_results);
                        if last_cache.is_none_or(|at| at.elapsed()>=Duration::from_secs(cfg.cache_secs)) {
                            p.write("recent-cache.json",&json!({"schema":1,"rows":recent.rows,"all_rows":recent.all_rows,"busy_count":recent.busy_count,"busy_metrics":recent.busy_metrics,"loaded_at":recent.loaded_at,"stale":false}));
                            last_cache=Some(Instant::now());
                        }
                        live.recent=std::sync::Arc::new(recent);
                        drop(live);
                        // The mixed Codex/ChatGPT sidebar can stall even when
                        // local history works. Publish first and only cache groups.
                        if reconnected || Instant::now() >= sidebar_due {
                            let sidebar=rpc.read_tool("list_threads",json!({"limit":1}),&ctx);
                            if let Ok(mut data)=sidebar {
                                if data["sections"].is_array() {sections=data["sections"].take();}
                            }
                            sidebar_due=Instant::now()+Duration::from_secs(60);
                        }
                    },
                    Err(e)=>{let error=format!("{e:#}");if online {list_limit.failed(requested,&error,Instant::now());list_retry.failed();}
                        // Local history can show recent work but must never
                        // authorize cleanup, retries or completion notifications.
                        let local=store.local_recent(&sections).ok();
                        let mut live=s.lock().unwrap();if let Some(mut local)=local{local.stale=true;local.error=error;local.carry_read_state(&live.recent);local.apply_opened(&mut live.opened_results);live.recent=std::sync::Arc::new(local);}else{let recent=std::sync::Arc::make_mut(&mut live.recent);recent.stale=true;recent.error=error;}
                    }
                }
                }
                if quota_due {
                    match rpc.read_tool("get_usage_limits",json!({}),&ctx).and_then(|value|synced_quotas(&value)){
                        Ok(windows)=>{quota_retry.success();let mut live=s.lock().unwrap();live.quota=windows;live.quota_at=now();live.quota_error.clear();last_quota=Some(Instant::now());}
                        Err(e)=>{quota_retry.failed();s.lock().unwrap().quota_error=format!("{e:#}");}
                    }
                }
                if remote_due && !done.load(Ordering::Relaxed) {
                    let mut view=remote.refresh(&mut rpc,&ctx,remote_force,cfg.list_secs);
                    let mut live=s.lock().unwrap();
                    view.remove_conflicts(&live);
                    live.remote_codex=std::sync::Arc::new(view);
                }
                events.wait(events.generation(),Duration::from_secs(1));
            }
        }));
        let (p, s, done, cat) = (paths.clone(), state.clone(), stop.clone(), catalog.clone());
        handles.push(thread::spawn(move || {
            let mut rpc = Rpc::new(&p, done.clone());
            let store = Store::new(&p);
            let mut pending = std::collections::VecDeque::new();
            let mut last_action=Instant::now();
            while !done.load(Ordering::Relaxed) {
                let action = if let Some(v) = pending.pop_front() {
                    v
                } else {
                    match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(v) => v,
                        Err(_)=>{if last_action.elapsed()>=Duration::from_secs(30){rpc.close();}continue;},
                    }
                };
                last_action=Instant::now();
                for next in receiver.try_iter() {
                    if matches!(next, Action::Navigate(..)) {
                        pending.retain(|a| !matches!(a, Action::Navigate(..)));
                    }
                    pending.push_back(next);
                }
                let action = if matches!(action, Action::Navigate(..))
                    && pending.iter().any(|a| matches!(a, Action::Navigate(..)))
                {
                    continue;
                } else {
                    action
                };
                let ctx = context(&s.lock().unwrap());
                if let Action::FeishuReply(mut job) = action {
                    use crate::push::feishu_reply::{is_thread, Outcome};
                    if crate::antigravity::id(&job.thread).is_some() {
                        crate::antigravity::submit_feishu_reply(&s, &done, job);
                        continue;
                    }
                    let args = json!({"threadId":job.thread,"hostId":"local","turnLimit":1,
                        "includeOutputs":false,"maxOutputCharsPerItem":256});
                    let result = if !job.active() {
                        Outcome::Unavailable
                    } else if !is_thread(&job.thread) {
                        Outcome::BackgroundUnavailable
                    } else {
                        match rpc.read_tool("read_thread", args, &job.thread) {
                            Ok(value) if value["thread"]["archived"] == true => Outcome::Unavailable,
                            Ok(value) if validate_inactive_thread(&value, &job.thread).is_err() => Outcome::Busy,
                            Ok(_) if job.active() => {
                                match job.images.codex_prompt(&job.text) {
                                    Ok(prompt) if job.active() => {
                                        let sent = rpc.tool_once("send_message_to_thread",
                                            json!({"threadId":job.thread,"hostId":"local","prompt":prompt}), &job.thread);
                                        if sent.as_ref().is_ok_and(|value| value["threadId"] == job.thread) {
                                            Outcome::Sent
                                        } else { Outcome::Unconfirmed }
                                    }
                                    _ => Outcome::Unavailable,
                                }
                            }
                            _ => Outcome::Unavailable,
                        }
                    };
                    let _ = job.result.send(result);
                    continue;
                }
                let capacity_action=matches!(action,Action::CapacityRetry(_));
                let result = (|| -> Result<String> {
                    match action {
                        Action::FeishuReply(_) => unreachable!(),
                        Action::CapacityRetry(ref request)=>{
                            let check=if crate::capacity_retry::eligible(&s,request){rpc.read_tool("read_thread",json!({"threadId":request.failure.thread_id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":256}),&ctx)}else{Ok(Value::Null)};
                            if !crate::capacity_retry::check_native(&p,&s,request,check)? {return Ok("Capacity retry skipped".into());}
                            let mut verified=request.clone();verified.failure.native_verified_at=Some(crate::now());
                            crate::capacity_retry::dispatch(&p,&s,&store,&verified,|thread,prompt|{
                            let value=rpc.tool_once("send_message_to_thread",json!({"threadId":thread,"hostId":"local","prompt":prompt}),&ctx)?;
                            anyhow::ensure!(value["threadId"]==thread,"Codex did not confirm the continuation target");Ok(())
                        })},
                        Action::Refresh => {
                            s.lock().unwrap().quota_at = -1.0;
                            Ok("Refreshing account limits…".into())
                        }
                        Action::Navigate(ref id, _) => {
                            let hwnd = s.lock().unwrap().host;
                            if hwnd != 0 {
                                anyhow::ensure!(
                                    unsafe { crate::host::focus(windows::Win32::Foundation::HWND(hwnd as *mut _)) },
                                    "Could not bring Codex to the foreground"
                                );
                            }
                            if let Some(project)=store.unique_project_name(id) {
                                let _=crate::host::expand_project(hwnd,&project);
                            }
                            let value =
                                rpc.tool("navigate_to_codex_page", json!({"threadId":id}), &ctx)?;
                            anyhow::ensure!(
                                value["navigated"] == true,
                                "Codex did not confirm navigation"
                            );
                            let mut live=s.lock().unwrap();
                            if let Some(at)=std::sync::Arc::make_mut(&mut live.recent).mark_opened(id) {
                                live.opened_results.insert(id.clone(),at);
                            }
                            Ok("Chat opened in Codex".into())
                        }
                        Action::Icon(ref id, ref icon) => {
                            let old = store.label(id)?;
                            let label = cat.rename(&old, icon);
                            anyhow::ensure!(!label.is_empty(), "Cannot remove the entire chat title");
                            if label != old {
                                let value = rpc.tool_once(
                                    "set_thread_title", json!({"threadId":id,"title":label}), id,
                                )?;
                                confirm_icon_change(&value, id, &label, || {
                                    let exe = desktop_cli().context("Codex Desktop CLI not found")?;
                                    crate::manager::set_icon_prefix(&p, &exe, &store, id, &old, &label)
                                })?;
                            }
                            let mut live = s.lock().unwrap();
                            if let Some(snapshot) = live.snapshot.as_mut().filter(|v| v.id == *id) {
                                snapshot.label = label.clone();
                            }
                            let recent = std::sync::Arc::make_mut(&mut live.recent);
                            recent.loaded_at=now();
                            for row in recent.rows.iter_mut().chain(&mut recent.all_rows).chain(&mut recent.busy_metrics) {
                                if row.id == *id {
                                    row.label = label.clone();
                                }
                            }
                            live.refresh_events.notify();
                            Ok("Icon synced to Codex".into())
                        }
                    }
                })();
                let mut live = s.lock().unwrap();
                if capacity_action {if let Err(error)=&result {live.capacity_retry.last_error=format!("{error:#}").chars().take(300).collect();}}
                if let Action::Navigate(id, _) = &action {
                    live.codex_navigation_result = Some((id.clone(), result.as_ref().map(|_| ()).map_err(|error| format!("{error:#}"))));
                }
                let navigated = result.is_ok();
                if matches!(action, Action::Icon(..)) {
                    live.codex_icon_error = result.as_ref().err().map(|e|format!("{e:#}"));
                }
                live.action_note = match result {
                    Ok(note) => note,
                    Err(e) => format!("Action failed: {e:#}"),
                };
                live.action_pending = false;
                let hwnd = live.host;
                drop(live);
                // Release the popup immediately. Only the desktop worker waits
                // for Codex to materialize the requested part of the transcript.
                if let Action::Navigate(id, Some(target)) = action {
                    if navigated {
                        let found=crate::reveal::show(&p, hwnd, &id, &target,
                            || done.load(Ordering::Relaxed) || s.lock().unwrap().action_pending);
                        let mut live=s.lock().unwrap();
                        if !live.action_pending {
                            live.action_note=if found {"Opened search match in Codex"} else {"Chat opened, search match unavailable"}.into();
                        }
                    }
                }
            }
        }));
        Self {
            actions: sender,
            handles,
            stop: stop.clone(),
        }
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

pub fn inspect_capacity(paths:&Paths)->Result<()> {
    let stop=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut rpc=Rpc::new(paths,stop);
    let mut store=Store::new(paths);
    let context=default_context(paths);
    let payload=rpc.read_tool("list_threads",json!({"limit":50}),&context)?;
    let mut recent=store.recent(&payload)?;
    crate::capacity_retry::NativeFallback::default().resolve(paths,&mut recent,true,|id|rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":256}),&context));
    let mut rows=Vec::new();
    for failure in recent.capacity_failures.iter().take(12) {
        let mut row=json!({"thread_id":failure.thread_id,"name":failure.label,"failed_turn":failure.turn_id,"failed_at":failure.failed_at,"observed_at":failure.observed_at,"eligible":failure.fresh(crate::now())});
        if failure.fresh(crate::now()) {
            match rpc.read_tool("read_thread",json!({"threadId":failure.thread_id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":256}),&context) {
                Ok(value)=>{row["native_confirms"]=json!(crate::capacity_retry::native_matches(&value,failure));row["native_status"]=value["thread"]["status"].clone();}
                Err(error)=>row["native_error"]=json!(format!("{error:#}")),
            }
        }
        rows.push(row);
    }
    println!("{}",json!({"version":env!("CARGO_PKG_VERSION"),"available":recent.capacity_available,"failures":rows,"mutations":false}));Ok(())
}
pub fn inspect_prompts(paths:&Paths)->Result<()> {
    let stop=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut rpc=Rpc::new(paths,stop);let mut store=Store::new(paths);let context=default_context(paths);
    let payload=rpc.read_tool("list_threads",json!({"limit":50}),&context)?;
    let cold=Instant::now();let recent=store.recent(&payload)?;let cold_ms=cold.elapsed().as_secs_f64()*1000.;
    let warm=Instant::now();let _=store.recent(&payload)?;let warm_ms=warm.elapsed().as_secs_f64()*1000.;
    let rows:Vec<_>=recent.rows.iter().take(12).map(|row|json!({"id":row.id,"name":row.label,"prompt":row.prompt,"history_source":store.prompt_source(&row.id)})).collect();
    println!("{}",json!({"version":env!("CARGO_PKG_VERSION"),"mutations":false,"rows":rows,"local_chats":recent.rows.len(),"cold_ms":cold_ms,"warm_ms":warm_ms}));Ok(())
}
pub fn inspect(paths: &Paths) -> Result<()> {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut rpc = Rpc::new(paths, stop);
    let mut store = Store::new(paths);
    let context = default_context(paths);
    let payload=rpc.tool("list_threads", json!({"limit":50}), &context)?;
    let cold=Instant::now();
    let recent=store.recent(&payload)?;
    let cold_ms=cold.elapsed().as_secs_f64()*1000.;
    let warm=Instant::now();
    for _ in 0..3 {let _=store.recent(&payload)?;}
    let warm_ms=warm.elapsed().as_secs_f64()*1000./3.;
    let cat=Catalog::load(paths)?;
    let mut search=crate::search::ChatSearch::default();search.sync(&recent.rows,&cat);
    let titles=Instant::now();for _ in 0..1000 {std::hint::black_box(search.filter(&recent.rows,"huihua",false));}
    let title_us=titles.elapsed().as_secs_f64()*1e6/1000.;
    let icons=Instant::now();for _ in 0..1000 {std::hint::black_box(cat.filter("camera","默认集合"));}
    let emoji_us=icons.elapsed().as_secs_f64()*1e6/1000.;
    let custom=crate::tags::Custom::load(paths);let tag_catalog=custom.catalog(&recent.rows);
    let chosen=tag_catalog.first().map(|(tag,_)|std::collections::HashSet::from([tag.key.clone()])).unwrap_or_default();
    let tags=Instant::now();for _ in 0..1000{std::hint::black_box(recent.rows.iter().filter(|row|custom.matches(row,&chosen)).count());}
    let tag_us=tags.elapsed().as_secs_f64()*1e6/1000.;
    let mut tag_names=crate::search::LabelSearch::default();tag_names.sync(tag_catalog.iter().map(|(t,_)|(t.key.as_str(),t.label.as_str())));
    let tag_pinyin=Instant::now();for _ in 0..1000{std::hint::black_box(tag_catalog.iter().filter(|(tag,_)|tag_names.matches(&tag.key,"pc")).count());}
    let tag_pinyin_us=tag_pinyin.elapsed().as_secs_f64()*1e6/1000.;
    let metrics=json!({"metadata_cold_ms":cold_ms,"metadata_warm_ms":warm_ms,"title_pinyin_filter_us":title_us,"emoji_filter_us":emoji_us,"tag_filter_us":tag_us,"tag_pinyin_filter_us":tag_pinyin_us,
        "prompt_coverage":recent.rows.iter().filter(|r|!r.prompt.is_empty()).count(),"project_tag_chats":recent.rows.iter().filter(|r|r.tags.iter().any(|t|t.kind==crate::tags::Kind::Project)).count(),
        "group_tag_chats":recent.rows.iter().filter(|r|r.tags.iter().any(|t|t.kind==crate::tags::Kind::Group)).count()});
    let sorted = recent.rows.windows(2).all(|w| w[0].updated_at >= w[1].updated_at);
    let local_count = recent.rows.len();
    let quota = quotas(&rpc.tool("get_usage_limits", json!({}), &context)?);
    paths.write("rust-inspect.json",&json!({"time":now(),"rows":recent.rows.len(),"local_chats":local_count,"sorted_by_recency":sorted,"busy":recent.busy_count,"quota":quota,"performance":metrics,"runtime":"rust","mutations":false}));
    println!(
        "{}",
        json!({"rows":recent.rows.len(),"local_chats":local_count,"sorted_by_recency":sorted,"busy":recent.busy_count,"quota_windows":quota.len(),"performance":metrics,"runtime":"rust","mutations":false})
    );
    Ok(())
}

pub fn default_context(paths: &Paths) -> String {
    // Transport metadata never determines the visible chat or home overview.
    env::var("CODEX_THREAD_ID")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            crate::read_json(&paths.app.join("settings.json"), 16384)
                .get("thread")
                .and_then(Value::as_str)
                .map(String::from)
                .filter(|v| !v.is_empty())
        })
        .or_else(|| {
            Store::new(paths)
                .sessions()
                .ok()?
                .into_iter()
                .next()
                .map(|r| r.id)
        })
        .unwrap_or_default()
}

/// A missing local projection is not evidence of inactivity. Ask the live
/// desktop and accept only an unloaded/idle thread with a terminal last turn.
pub(crate) fn confirm_unloaded_terminal(paths:&Paths,id:&str,stop:&Stop)->Result<()> {
    let mut rpc=Rpc::new(paths,stop.clone());let value=rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":64}),&default_context(paths))?;
    validate_unloaded_terminal(&value,id)
}
pub(crate) fn confirm_inactive_for_delete(paths:&Paths,id:&str,stop:&Stop)->Result<()> {
    let mut rpc=Rpc::new(paths,stop.clone());let value=rpc.read_tool("read_thread",json!({"threadId":id,"hostId":"local","turnLimit":1,"includeOutputs":false,"maxOutputCharsPerItem":64}),&default_context(paths))?;
    validate_inactive_for_delete(&value,id)
}
fn validate_inactive_thread(value:&Value,id:&str)->Result<()> {
    if value.pointer("/thread/id").and_then(Value::as_str)==Some(id) && matches!(value.pointer("/thread/status/type").and_then(Value::as_str),Some("notLoaded"|"not_loaded"|"idle")) && value.get("turns").and_then(Value::as_array).is_some_and(|turns|turns.is_empty()){return Ok(())}
    validate_unloaded_terminal(&value,id)
}
fn validate_inactive_for_delete(value:&Value,id:&str)->Result<()> {
    validate_inactive_thread(value, id)
}
fn validate_unloaded_terminal(value:&Value,id:&str)->Result<()> {
    anyhow::ensure!(value.pointer("/thread/id").and_then(Value::as_str)==Some(id),"Codex did not confirm the session identity");
    let status=value.pointer("/thread/status/type").and_then(Value::as_str).unwrap_or("");
    anyhow::ensure!(matches!(status,"notLoaded"|"not_loaded"|"idle"),"Codex cannot confirm the session is inactive");
    let turn=value.pointer("/turns/0/status").and_then(Value::as_str).unwrap_or("");
    anyhow::ensure!(matches!(turn,"completed"|"failed"|"interrupted"|"cancelled"|"canceled"),"Codex cannot confirm that the latest turn has finished");Ok(())
}

#[cfg(test)]mod tests {
    use super::*;
    #[test]fn missing_projection_requires_confirmed_unloaded_terminal_turn(){
        let mut value=json!({"thread":{"id":"a","status":{"type":"notLoaded"}},"turns":[{"status":"completed"}]});assert!(validate_unloaded_terminal(&value,"a").is_ok());assert!(validate_unloaded_terminal(&value,"b").is_err());value["thread"]["status"]["type"]=json!("active");assert!(validate_unloaded_terminal(&value,"a").is_err());value["thread"]["status"]["type"]=json!("notLoaded");value["turns"][0]["status"]=json!("inProgress");assert!(validate_unloaded_terminal(&value,"a").is_err());value["turns"]=json!([]);assert!(validate_unloaded_terminal(&value,"a").is_err());
    }
    #[test]fn deletion_accepts_empty_inactive_chat_but_refuses_active_or_wrong_identity(){let mut v=json!({"thread":{"id":"a","status":{"type":"notLoaded"}},"turns":[]});assert!(validate_inactive_for_delete(&v,"a").is_ok());assert!(validate_inactive_for_delete(&v,"b").is_err());v["thread"]["status"]["type"]=json!("active");assert!(validate_inactive_for_delete(&v,"a").is_err());}
    #[test]fn timeout_reduces_only_status_window_and_periodically_retries_full_window(){
        let now=Instant::now();let mut policy=ListLimit::default();assert_eq!(policy.request(now),20);
        policy.failed(20,"Desktop request timed out",now);assert_eq!(policy.request(now),10);
        policy.success(10);assert_eq!(policy.request(now+Duration::from_secs(299)),10);
        assert_eq!(policy.request(now+Duration::from_secs(300)),20);
        policy.failed(20,"Desktop request timed out",now+Duration::from_secs(300));assert_eq!(policy.request(now+Duration::from_secs(301)),10);
        policy.failed(10,"Desktop request timed out",now);assert_eq!(policy.request(now),5);
        policy.failed(5,"Desktop request timed out",now);assert_eq!(policy.request(now),5);
        policy.success(20);assert_eq!(policy.request(now),20);
        policy.failed(20,"permission denied",now);assert_eq!(policy.request(now),20);
    }
    #[test]fn history_pages_collect_all_statuses_and_preserve_sidebar_metadata(){
        let mut calls=Vec::new();
        let history=history_statuses(20,|cursor,limit|{calls.push((cursor.map(str::to_owned),limit));match cursor {
            None=>Ok(json!({"threads":[{"kind":"codex","hostId":"local","id":"first","status":"active","isUnread":true}],"nextCursor":"next"})),
            Some("next")=>Ok(json!({"threads":[{"kind":"codex","hostId":"local","id":"older","status":"active"}],"nextCursor":null})),
            _=>panic!("unexpected cursor"),
        }}).unwrap();
        assert_eq!(calls,vec![(None,20),(Some("next".into()),20)]);assert_eq!(history.len(),2);
        assert_eq!(history[0]["status"],"active");assert_eq!(history[0]["isUnread"],true);assert_eq!(history[1]["id"],"older");
    }
    #[test]fn history_falls_back_on_first_timeout_and_rejects_partial_or_looping_pages(){
        let mut calls=0;
        assert!(history_statuses(20,|_,_|{calls+=1;Err(anyhow::anyhow!("Desktop request timed out"))}).is_err());
        assert_eq!(calls,1);
        assert!(history_statuses(20,|_,_|Ok(json!({"threads":[],"nextCursor":"repeat"}))).is_err());
        assert!(history_statuses(20,|cursor,_|if cursor.is_none(){Ok(json!({"threads":[],"nextCursor":"next"}))}else{Err(anyhow::anyhow!("connection closed"))}).is_err());
    }
    #[test]fn inline_attention_flags_supersede_cached_waiting_without_fetching_turns(){
        let at=Instant::now(); let mut cache=std::collections::HashMap::new();
        cache.insert("a".to_string(),(at,true));
        let mut payload=json!({"threads":[
            {"id":"a","kind":"codex","hostId":"local","status":"active","activeFlags":[]},
            {"id":"b","kind":"codex","hostId":"local","status":"active","activeFlags":["waitingOnUserInput"]}
        ]});
        mark_attention(&mut payload,&mut cache,at,|_|panic!("unnecessary read_thread"));
        assert_eq!(payload["threads"][0]["status"],"active");
        assert_eq!(payload["threads"][1]["status"],"needsAttention");
    }
    #[test]
    #[ignore = "Reads the running Codex desktop and local history without modifying chats"]
    fn live_local_status_scan() -> Result<()> {
        let paths=Paths::discover()?;
        let mut rpc=Rpc::new(&paths,std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        rpc.timeout=Duration::from_secs(4);
        let ctx=default_context(&paths);
        let mut payload=local_status_payload(&mut rpc,&ctx,20,&Value::Null)?;
        let mut store=Store::new(&paths);
        let mut cache=std::collections::HashMap::new();
        mark_attention(&mut payload,&mut cache,Instant::now(),|_|bail!("no inline flags"));
        let recent=store.recent(&payload)?;
        let local=store.local_recent(&Value::Null)?;
        println!("Desktop {} rows, {:?} active. Local fallback {:?} active",recent.rows.len(),recent.busy_count,local.busy_count);
        for row in &recent.busy_metrics {
            println!("Active {} local match {}",row.id.chars().take(9).collect::<String>(),local.busy_metrics.iter().any(|r| r.id==row.id));
        }
        assert!(local.stale && !recent.stale);
        Ok(())
    }
    #[test]fn priority_snapshots_track_active_and_failed_chats_without_reusing_missing_status(){
        let mut tracked=vec!["running".into(),"capacity".into(),"unavailable".into()];
        let mut list=json!({"threads":[{"id":"running","status":"active"}]});
        let (rows,incomplete)=priority_statuses(&mut tracked,&list,|id|{
            assert_ne!(id,"running");
            if id=="capacity"{Ok(json!({"thread":{"id":id,"status":{"type":"systemError"}}}))}else{Err(anyhow::anyhow!("timeout"))}
        });
        assert!(incomplete);assert_eq!(tracked,vec!["running","unavailable"]);
        assert_eq!(rows.len(),1);assert_eq!(rows[0]["status"],"systemError");
        merge_priority(&mut list,rows);assert_eq!(list["threads"][0]["id"],"capacity");assert_eq!(list["threads"][1]["id"],"running");
        let (rows,incomplete)=priority_statuses(&mut tracked,&json!({"threads":[]}),|_|Err(anyhow::anyhow!("timeout")));
        assert!(rows.is_empty()&&incomplete);assert_eq!(tracked,vec!["running","unavailable"]);
        let (rows,incomplete)=priority_statuses(&mut tracked,&json!({"threads":[{"id":"running","status":"active"}]}),|id|Ok(json!({"thread":{"id":id,"status":{"type":"idle"}}})));
        assert!(!incomplete);assert_eq!(rows.len(),1);assert_eq!(tracked,vec!["running"]);
    }
    #[test]fn attention_flags_are_polled_only_for_active_local_chats_and_expire() {
        let at=Instant::now(); let mut cache=std::collections::HashMap::new();
        let input=json!({"threads":[{"id":"a","kind":"codex","hostId":"local","status":"active"},{"id":"b","kind":"codex","hostId":"local","status":"idle"}]});
        let mut payload=input.clone(); let mut calls=0;
        mark_attention(&mut payload,&mut cache,at,|id|{calls+=1;assert_eq!(id,"a");Ok(json!({"thread":{"id":"a","status":{"type":"active","activeFlags":["waitingOnUserInput"]}}}))});
        assert_eq!(calls,1);assert_eq!(payload["threads"][0]["status"],"needsAttention");assert_eq!(payload["threads"][1]["status"],"idle");
        let mut payload=input.clone();mark_attention(&mut payload,&mut cache,at+Duration::from_secs(1),|_|panic!("cached"));assert_eq!(payload["threads"][0]["status"],"needsAttention");
        let mut payload=input.clone();mark_attention(&mut payload,&mut cache,at+Duration::from_secs(6),|_|Err(anyhow::anyhow!("unavailable")));assert_eq!(payload["threads"][0]["status"],"active");
        let mut payload=input;mark_attention(&mut payload,&mut cache,at+Duration::from_secs(7),|_|Ok(json!({"thread":{"id":"a","status":{"type":"active","activeFlags":["waitingOnApproval"]}}})));assert_eq!(payload["threads"][0]["status"],"needsAttention");
    }
    #[test]fn empty_startup_limits_are_retryable_until_real_data_arrives(){
        assert!(synced_quotas(&json!({"rateLimits":null})).is_err());
        assert!(synced_quotas(&json!({"rateLimitsByLimitId":{}})).is_err());
        let ready=synced_quotas(&json!({"rateLimits":{"primary":{"usedPercent":0,"windowDurationMins":10080,"resetsAt":1800000000}}})).unwrap();
        assert_eq!(ready[0].remaining,100.);
    }
    #[test]fn bundled_runtime_discovery_ignores_missing_and_unrelated_entries(){
        let paths=Paths::discover().unwrap();let dir=paths.runtime.join(format!("runtime-discovery-test-{}",std::process::id()));
        fs::create_dir_all(dir.join("new-runtime/bin")).unwrap();fs::create_dir_all(dir.join("missing/bin")).unwrap();
        fs::write(dir.join("new-runtime/bin/node.exe"),b"fixture").unwrap();
        assert_eq!(bundled_nodes(&dir),vec![dir.join("new-runtime/bin/node.exe")]);
        assert!(bundled_nodes(&dir.join("absent")).is_empty());fs::remove_dir_all(dir).unwrap();
    }

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(prefix: &str) -> Result<Self> {
            let root = crate::guard::test_workspace().join("tmp");
            fs::create_dir_all(&root)?;
            let dir = root.join(format!("{prefix}-{:016x}", rand::random::<u64>()));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
        fn touch(&self, rel: &str) -> Result<PathBuf> {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, b"fixture")?;
            Ok(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn manual_icon_edit_requires_an_explicit_refusal_for_the_same_thread() -> Result<()> {
        let name = "📷 X13 usb SP1 cam";
        let mut response = json!({"threadId":"a","renamed":false,
            "reason":"The title was left unchanged. Manually chosen titles must be preserved."});
        let mut called = false;
        confirm_icon_change(&response, "a", name, || { called = true; Ok(()) })?;
        assert!(called);
        assert!(confirm_icon_change(&response, "b", name, || panic!()).is_err());
        response["reason"] = json!("Unavailable");
        assert!(confirm_icon_change(&response, "a", name, || panic!()).is_err());
        response["title"] = json!(name);
        response["renamed"] = json!(true);
        confirm_icon_change(&response, "a", name, || panic!())?;
        assert!(confirm_icon_change(&response, "a", "other", || panic!()).is_err());
        Ok(())
    }

    #[test]
    fn node_runtime_resolution_prefers_codex_claude_antigravity_then_path() -> Result<()> {
        let dir = TestDir::new("node-resolve")?;
        let env_node = dir.touch("env/node.exe")?;
        let local_app = dir.0.join("local");
        let app_data = dir.0.join("roaming");
        let path_dir = dir.0.join("sys_path");
        fs::create_dir_all(&local_app)?;
        fs::create_dir_all(&app_data)?;
        let path_node = dir.touch("sys_path/node.exe")?;
        let ag_exe = dir.touch("Programs/Antigravity/Antigravity.exe")?;

        let codex_v1 = dir.touch("store/codex_26.1100.1.0/app/resources/cua_node/bin/node.exe")?;
        let codex_v2 = dir.touch("store/codex_26.1201.5006.0/app/resources/cua_node/bin/node.exe")?;
        let codex_rt_v1 = dir.touch("store/rt_26.1204.861.0/dependencies/node/bin/node.exe")?;
        let codex_rt_v2 = dir.touch("store/rt_26.1205.35.0/dependencies/node/bin/node.exe")?;
        let claude_store_node = dir.touch("store/claude_19.0.0.0/app/resources/node/bin/node.exe")?;
        let _claude_exe_only = dir.touch("store/claude_18.0.0.0/app/claude.exe")?;
        let claude_app_node = dir.touch("local/AnthropicClaude/app-1.2.3/resources/node/bin/node.exe")?;

        let path_env = Some(env::join_paths([path_dir.as_path()])?);

        // 1. Explicit CODEX_MCP_NODE_PATH override wins over everything else.
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: Some(env_node.clone()),
                local_app_data: Some(local_app.clone()),
                app_data: Some(app_data.clone()),
                appx_packages: &[("OpenAI.Codex_26.1201.5006.0_x64__pkg".into(), dir.0.join("store/codex_26.1201.5006.0"))],
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::standalone(env_node))
        );

        // 2. Store OpenAI.Codex_* picks highest MSIX version that actually has node.exe.
        let _ = codex_v1;
        let codex_packages = vec![
            ("OpenAI.Codex_26.1100.1.0_x64__pkg".into(), dir.0.join("store/codex_26.1100.1.0")),
            ("OpenAI.Codex_26.1201.5006.0_x64__pkg".into(), dir.0.join("store/codex_26.1201.5006.0")),
            ("OpenAI.Codex_99.0.0.0_x64__missing".into(), dir.0.join("store/codex_missing")),
        ];
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: Some(dir.0.join("nonexistent-node.exe")),
                local_app_data: Some(local_app.clone()),
                app_data: Some(app_data.clone()),
                appx_packages: &codex_packages,
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::standalone(codex_v2))
        );

        // 3. Store OpenAI.CodexPrimaryRuntime.* picks highest MSIX version.
        let _ = codex_rt_v1;
        let rt_packages = vec![
            ("OpenAI.CodexPrimaryRuntime.v26-1204-861-0_26.1204.861.0_x64__pkg".into(), dir.0.join("store/rt_26.1204.861.0")),
            ("OpenAI.CodexPrimaryRuntime.v26-1205-35-0_26.1205.35.0_x64__pkg".into(), dir.0.join("store/rt_26.1205.35.0")),
        ];
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: Some(local_app.clone()),
                app_data: Some(app_data.clone()),
                appx_packages: &rt_packages,
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::standalone(codex_rt_v2))
        );

        // 4. Claude dir with only claude.exe is ignored, while bundled node.exe (Store or AnthropicClaude) is picked.
        let claude_exe_only_pkg = vec![("Claude_18.0.0.0_x64__pkg".into(), dir.0.join("store/claude_18.0.0.0"))];
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: Some(dir.0.join("empty-local")),
                app_data: Some(app_data.clone()),
                appx_packages: &claude_exe_only_pkg,
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::electron(ag_exe.clone()))
        );
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: Some(local_app.clone()),
                app_data: Some(app_data.clone()),
                appx_packages: &claude_exe_only_pkg,
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::standalone(claude_app_node))
        );
        let claude_store_pkg = vec![("Claude_19.0.0.0_x64__pkg".into(), dir.0.join("store/claude_19.0.0.0"))];
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: Some(local_app.clone()),
                app_data: Some(app_data.clone()),
                appx_packages: &claude_store_pkg,
                antigravity_exe: Some(ag_exe.clone()),
                path_env: path_env.clone(),
            }),
            Some(NodeRuntime::standalone(claude_store_node))
        );

        // 5. Antigravity wins over system PATH when Codex & Claude have no node.exe.
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: None,
                app_data: None,
                appx_packages: &[],
                antigravity_exe: Some(ag_exe),
                path_env: path_env.clone(),
            })
            .map(|r| r.electron_as_node),
            Some(true)
        );

        // 6. System PATH fallback works when none of Codex/Claude/Antigravity has a usable runtime.
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: None,
                app_data: None,
                appx_packages: &[],
                antigravity_exe: None,
                path_env,
            }),
            Some(NodeRuntime::standalone(path_node))
        );

        // 7. Returns None when nothing exists.
        assert_eq!(
            resolve_node(NodeSearch {
                env_node: None,
                local_app_data: None,
                app_data: None,
                appx_packages: &[],
                antigravity_exe: None,
                path_env: None,
            }),
            None
        );
        Ok(())
    }

    #[test]
    fn node_runtime_command_configures_electron_run_as_node_flag() {
        let electron_cmd = NodeRuntime::electron(PathBuf::from(r"C:\Antigravity\Antigravity.exe")).command();
        assert_eq!(
            electron_cmd.get_envs().find(|(k, _)| *k == "ELECTRON_RUN_AS_NODE").and_then(|(_, v)| v),
            Some(std::ffi::OsStr::new("1"))
        );

        let standalone_cmd = NodeRuntime::standalone(PathBuf::from(r"C:\Codex\node.exe")).command();
        assert_eq!(
            standalone_cmd.get_envs().find(|(k, _)| *k == "ELECTRON_RUN_AS_NODE"),
            Some((std::ffi::OsStr::new("ELECTRON_RUN_AS_NODE"), None))
        );
    }

    #[test]
    fn detected_node_and_antigravity_runtime_execute_js() -> Result<()> {
        let rt = find_node().context("find_node did not find a runtime on this machine")?;
        let out = rt
            .command()
            .args(["-e", "process.stdout.write(process.versions.node)"])
            .creation_flags(0x08000000)
            .output()?;
        anyhow::ensure!(out.status.success(), "find_node runtime failed: {}", String::from_utf8_lossy(&out.stderr));
        let ver = String::from_utf8_lossy(&out.stdout);
        assert!(ver.trim().chars().next().is_some_and(|c| c.is_ascii_digit()), "unexpected version: {ver}");

        if let Some(ag) = crate::antigravity::executable() {
            let out = NodeRuntime::electron(ag)
                .command()
                .args(["--max-semi-space-size=2", "-e", "process.stdout.write(process.versions.node)"])
                .creation_flags(0x08000000)
                .output()?;
            anyhow::ensure!(out.status.success(), "Antigravity Electron runtime failed: {}", String::from_utf8_lossy(&out.stderr));
            let ag_ver = String::from_utf8_lossy(&out.stdout);
            assert!(ag_ver.trim().chars().next().is_some_and(|c| c.is_ascii_digit()), "unexpected Antigravity Node version: {ag_ver}");
        }
        Ok(())
    }
}
