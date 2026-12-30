//! Account quota snapshots from the running Antigravity Desktop language server.
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::c_void,
    fs::File,
    io::Read,
    mem::{offset_of, size_of},
    path::{Path, PathBuf},
    ptr,
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        NetworkManagement::IpHelper::*,
        Networking::WinHttp::*,
        System::{Diagnostics::ToolHelp::*, Threading::*},
    },
};

const LOOPBACK: u32 = u32::from_ne_bytes([127, 0, 0, 1]);
const REFRESH: Duration = Duration::from_secs(60);
const CACHE_REFRESH: Duration = Duration::from_secs(15);
const CACHE_STALE_SECS: f64 = 600.;
const RESPONSE_LIMIT: usize = 128 * 1024;
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STORAGE_BYTES: u64 = 512 * 1024;
const PRIVATE_BRIDGE: &str = "Antigravity quota access requires desktop host authentication";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Window {
    FiveHours,
    Weekly,
    Other,
}
impl Window {
    pub fn from_api(value: &str) -> Self {
        match value {
            "5h" => Self::FiveHours,
            "weekly" => Self::Weekly,
            _ => Self::Other,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::FiveHours => "5h",
            Self::Weekly => "7d",
            Self::Other => "—",
        }
    }
    pub fn seconds(self) -> Option<f64> {
        match self {
            Self::FiveHours => Some(5. * 3600.),
            Self::Weekly => Some(7. * 86_400.),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Bucket {
    pub label: String,
    pub window: Window,
    pub remaining: Option<f64>,
    pub reset: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    pub buckets: Vec<Bucket>,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub groups: Vec<Group>,
    pub checked_at: Option<f64>,
    pub stale: bool,
    pub error: Option<String>,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    LocalApi,
    PowertoolsCache,
}

impl Source {
    pub fn label(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::LocalApi, true) => "本地 API",
            (Self::LocalApi, false) => "Local API",
            (Self::PowertoolsCache, true) => "Powertools 缓存",
            (Self::PowertoolsCache, false) => "Powertools cache",
        }
    }
}

impl View {
    pub fn requires_bridge_auth(&self) -> bool {
        self.error.as_deref() == Some(PRIVATE_BRIDGE)
    }

    pub fn gemini(&self, window: Window) -> Option<&Bucket> {
        self.groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case("Gemini Models"))?
            .buckets
            .iter()
            .find(|b| b.window == window)
    }
}

#[derive(Deserialize)]
struct Envelope {
    response: Summary,
}
#[derive(Deserialize)]
struct Summary {
    groups: Vec<ApiGroup>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiGroup {
    #[serde(alias = "name")]
    display_name: String,
    buckets: Vec<ApiBucket>,
}
#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct ApiBucket {
    #[serde(alias = "name")]
    display_name: String,
    window: String,
    #[serde(alias = "remaining_fraction")]
    remaining_fraction: Option<f64>,
    #[serde(alias = "reset_time")]
    reset_time: Option<String>,
    disabled: bool,
}

fn parse(data: &[u8]) -> Result<Vec<Group>> {
    let input: Envelope =
        serde_json::from_slice(data).context("Unknown Antigravity quota response")?;
    quota_groups(input.response)
}

fn quota_groups(summary: Summary) -> Result<Vec<Group>> {
    let groups = summary
        .groups
        .into_iter()
        .take(32)
        .filter_map(|group| {
            let name = group
                .display_name
                .trim()
                .chars()
                .take(90)
                .collect::<String>();
            let mut buckets: Vec<_> = group
                .buckets
                .into_iter()
                .take(16)
                .filter(|bucket| !bucket.disabled)
                .map(|bucket| Bucket {
                    label: bucket.display_name.chars().take(90).collect(),
                    window: Window::from_api(&bucket.window),
                    remaining: bucket
                        .remaining_fraction
                        .filter(|v| v.is_finite() && (0. ..=1.).contains(v)),
                    reset: bucket.reset_time.as_deref().and_then(|value| {
                        chrono::DateTime::parse_from_rfc3339(value)
                            .ok()
                            .map(|time| time.timestamp() as f64)
                    }),
                })
                .collect();
            buckets.sort_by_key(|bucket| match bucket.window {
                Window::FiveHours => 0,
                Window::Weekly => 1,
                Window::Other => 2,
            });
            (!name.is_empty() && !buckets.is_empty()).then_some(Group { name, buckets })
        })
        .collect::<Vec<_>>();
    ensure!(
        !groups.is_empty(),
        "Antigravity did not report model quotas"
    );
    Ok(groups)
}

struct KernelHandle(HANDLE);
impl Drop for KernelHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Server {
    pid: u32,
    token: String,
    hint: Option<u16>,
}

unsafe fn image_path(process: HANDLE) -> Result<PathBuf> {
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    QueryFullProcessImageNameW(
        process,
        PROCESS_NAME_FORMAT(0),
        PWSTR(buf.as_mut_ptr()),
        &mut size,
    )?;
    Ok(PathBuf::from(String::from_utf16_lossy(
        &buf[..size as usize],
    )))
}

fn flag<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
    arguments.iter().enumerate().find_map(|(i, value)| {
        if value == flag {
            arguments.get(i + 1).map(String::as_str)
        } else {
            value.strip_prefix(flag)?.strip_prefix('=')
        }
    })
}

unsafe fn discover(exe: &Path) -> Result<(Vec<Server>, HashSet<u32>, bool)> {
    let install = exe
        .parent()
        .context("Antigravity install directory unavailable")?;
    let resources =
        format!("{}\\", install.join("resources").to_string_lossy()).to_ascii_lowercase();
    let executable = exe.to_string_lossy();
    let snapshot = KernelHandle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut desktops = HashSet::new();
    let mut children = Vec::new();
    Process32FirstW(snapshot.0, &mut entry)?;
    loop {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        let pid = entry.th32ProcessID;
        if name.eq_ignore_ascii_case("Antigravity.exe") {
            if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let process = KernelHandle(process);
                if image_path(process.0)
                    .is_ok_and(|path| path.to_string_lossy().eq_ignore_ascii_case(&executable))
                {
                    desktops.insert(pid);
                }
            }
        } else if name.eq_ignore_ascii_case("language_server.exe") {
            children.push((pid, entry.th32ParentProcessID));
        }
        if Process32NextW(snapshot.0, &mut entry).is_err() {
            break;
        }
    }
    let mut servers = Vec::new();
    let mut private_bridge = false;
    for (pid, parent) in children {
        if !desktops.contains(&parent) {
            continue;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            continue;
        };
        let process = KernelHandle(process);
        if !image_path(process.0).is_ok_and(|path| {
            path.to_string_lossy()
                .to_ascii_lowercase()
                .starts_with(&resources)
        }) {
            continue;
        }
        let Ok(arguments) = crate::guard::process_arguments(process.0) else {
            continue;
        };
        private_bridge |= arguments.iter().any(|arg| arg == "--read_host_bridge_token_from_stdin")
            && flag(&arguments, "--host_bridge_url").is_some();
        let Some(token) = flag(&arguments, "--csrf_token").filter(|token| {
            (1..=512).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic())
        }) else {
            continue;
        };
        let hint = flag(&arguments, "--https_server_port")
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p != 0);
        servers.push(Server {
            pid,
            token: token.into(),
            hint,
        });
    }
    Ok((servers, desktops, private_bridge))
}

unsafe fn connections() -> Result<Vec<MIB_TCPROW_OWNER_PID>> {
    let mut size = 0u32;
    let _ = GetExtendedTcpTable(None, &mut size, false, 2, TCP_TABLE_OWNER_PID_ALL, 0);
    for _ in 0..3 {
        ensure!(
            (4..=4 * 1024 * 1024).contains(&size),
            "Invalid local socket table size"
        );
        let mut storage = vec![0u32; (size as usize).div_ceil(4)];
        let result = GetExtendedTcpTable(
            Some(storage.as_mut_ptr().cast()),
            &mut size,
            false,
            2,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
        if result == ERROR_INSUFFICIENT_BUFFER.0 {
            continue;
        }
        ensure!(result == 0, "Local socket table unavailable");
        let start = offset_of!(MIB_TCPTABLE_OWNER_PID, table);
        let count = storage[0] as usize;
        ensure!(
            count <= (storage.len() * 4 - start) / size_of::<MIB_TCPROW_OWNER_PID>(),
            "Invalid socket table entry count"
        );
        let first = storage
            .as_ptr()
            .cast::<u8>()
            .add(start)
            .cast::<MIB_TCPROW_OWNER_PID>();
        return Ok(std::slice::from_raw_parts(first, count).to_vec());
    }
    bail!("Local socket table changed during discovery")
}

fn ports(server: &Server, sockets: &[MIB_TCPROW_OWNER_PID], desktops: &HashSet<u32>) -> Vec<u16> {
    let mut eligible: Vec<_> = sockets
        .iter()
        .filter_map(|row| {
            if row.dwOwningPid != server.pid || row.dwLocalAddr != LOOPBACK {
                return None;
            }
            let listen = row.dwState == MIB_TCP_STATE_LISTEN.0 as u32;
            let connected =
                row.dwState == MIB_TCP_STATE_ESTAB.0 as u32 && row.dwRemoteAddr == LOOPBACK;
            if !listen && !connected {
                return None;
            }
            let port = u16::from_be(row.dwLocalPort as u16);
            let desktop_peer = connected
                && sockets.iter().any(|peer| {
                    desktops.contains(&peer.dwOwningPid)
                        && peer.dwLocalAddr == LOOPBACK
                        && peer.dwRemoteAddr == LOOPBACK
                        && peer.dwLocalPort == row.dwRemotePort
                        && peer.dwRemotePort == row.dwLocalPort
                });
            let rank = if Some(port) == server.hint {
                0
            } else if desktop_peer {
                1
            } else if listen {
                2
            } else {
                3
            };
            (port != 0).then_some((rank, port))
        })
        .collect();
    eligible.sort_unstable();
    let mut seen = HashSet::new();
    eligible
        .into_iter()
        .filter_map(|(_, port)| seen.insert(port).then_some(port))
        .take(8)
        .collect()
}

struct Http(*mut c_void);
impl Http {
    fn open(handle: *mut c_void) -> Result<Self> {
        ensure!(!handle.is_null(), "Local HTTPS initialization failed");
        Ok(Self(handle))
    }
}
impl Drop for Http {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

unsafe fn fetch(port: u16, token: &str) -> Result<Vec<Group>> {
    let session = Http::open(WinHttpOpen(
        w!("CodexSessionBar/Antigravity"),
        WINHTTP_ACCESS_TYPE_NO_PROXY,
        PCWSTR::null(),
        PCWSTR::null(),
        0,
    ))?;
    WinHttpSetTimeouts(session.0, 1000, 1100, 1500, 2600)?;
    let connection = Http::open(WinHttpConnect(session.0, w!("127.0.0.1"), port, 0))?;
    let request = Http::open(WinHttpOpenRequest(
        connection.0,
        w!("POST"),
        w!("/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary"),
        PCWSTR::null(),
        PCWSTR::null(),
        ptr::null(),
        WINHTTP_FLAG_SECURE,
    ))?;
    WinHttpSetOption(
        Some(request.0),
        WINHTTP_OPTION_REDIRECT_POLICY,
        Some(&WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes()),
    )?;
    // Only this PID-verified loopback endpoint uses Antigravity's self-signed certificate.
    let trust = SECURITY_FLAG_IGNORE_UNKNOWN_CA | SECURITY_FLAG_IGNORE_CERT_CN_INVALID;
    WinHttpSetOption(
        Some(request.0),
        WINHTTP_OPTION_SECURITY_FLAGS,
        Some(&trust.to_ne_bytes()),
    )?;
    let headers = format!("Content-Type: application/json\r\nConnect-Protocol-Version: 1\r\nX-Codeium-Csrf-Token: {token}\r\n")
        .encode_utf16().collect::<Vec<u16>>();
    let body = b"{}";
    WinHttpSendRequest(
        request.0,
        Some(&headers),
        Some(body.as_ptr().cast()),
        2,
        2,
        0,
    )?;
    WinHttpReceiveResponse(request.0, ptr::null_mut())?;
    let (mut status, mut length) = (0u32, 4u32);
    WinHttpQueryHeaders(
        request.0,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some((&mut status as *mut u32).cast()),
        &mut length,
        ptr::null_mut(),
    )?;
    ensure!(
        status == 200,
        "Antigravity quota API returned HTTP {status}"
    );
    let (mut data, mut chunk) = (Vec::new(), [0u8; 4096]);
    let began = Instant::now();
    loop {
        ensure!(
            began.elapsed() < Duration::from_secs(4),
            "Antigravity quota response timed out"
        );
        let mut amount = 0;
        WinHttpReadData(
            request.0,
            chunk.as_mut_ptr().cast(),
            chunk.len() as u32,
            &mut amount,
        )?;
        if amount == 0 {
            break;
        }
        ensure!(
            data.len() + amount as usize <= RESPONSE_LIMIT,
            "Antigravity quota response exceeded its limit"
        );
        data.extend_from_slice(&chunk[..amount as usize]);
    }
    parse(&data)
}

fn read(exe: &Path, stop: &crate::Stop) -> Result<(u32, Vec<Group>)> {
    unsafe {
        let (servers, desktops, private_bridge) = discover(exe)?;
        if servers.is_empty() && private_bridge {
            bail!("{PRIVATE_BRIDGE}");
        }
        ensure!(
            !servers.is_empty(),
            "Antigravity Desktop quota server is not ready"
        );
        let sockets = connections()?;
        let mut last_error = None;
        for server in servers {
            for port in ports(&server, &sockets, &desktops) {
                ensure!(!stop.load(Ordering::Relaxed), "Quota read cancelled");
                match fetch(port, &server.token) {
                    Ok(groups) => return Ok((server.pid, groups)),
                    Err(error) => last_error = Some(error),
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No Antigravity loopback quota endpoint")))
    }
}

struct CachedQuota {
    groups: Vec<Group>,
    observed_at: f64,
}

#[derive(Deserialize)]
struct PtTimelineEntry {
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtSnapshotEntry {
    email: Option<String>,
    observed_at: Option<f64>,
    #[serde(default)]
    groups: Vec<PtGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtAccountsFile {
    active_id: Option<String>,
    #[serde(default)]
    accounts: Vec<PtAccountEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtAccountEntry {
    id: String,
    email: Option<String>,
    source: Option<String>,
    quota_observed_at_ms: Option<f64>,
    synced_at_ms: Option<f64>,
    #[serde(default)]
    groups: Vec<PtGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtGroup {
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    buckets: Vec<PtBucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtBucket {
    #[serde(default)]
    bucket_id: String,
    #[serde(default)]
    window: String,
    remaining_fraction: Option<f64>,
    reset_time_ms: Option<f64>,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtSampleEntry {
    #[serde(default)]
    id: String,
    reset_time_ms: Option<f64>,
    last_at: Option<f64>,
    #[serde(default)]
    checkpoints: Vec<PtCheckpoint>,
    #[serde(default)]
    curve: Vec<PtCheckpoint>,
    pending_checkpoint: Option<PtCheckpoint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtCheckpoint {
    at_ms: Option<f64>,
    fraction: Option<f64>,
}

fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn active_email(app_storage_path: Option<&Path>, cache_dir: &Path) -> Option<String> {
    if let Some(storage_path) = app_storage_path {
        if let Some(raw) = read_bounded(storage_path, MAX_STORAGE_BYTES) {
            let clean = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(clean) {
                if let Some(email) = value
                    .get("agy.onboarding.lastLoginUsername")
                    .or_else(|| value.get("jetski.onboarding.lastLoginUsername"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(normalize_email)
                {
                    return Some(email);
                }
            }
        }
    }
    let data = read_bounded(&cache_dir.join("account-timeline.json"), MAX_CACHE_BYTES)?;
    let entries: Vec<PtTimelineEntry> = serde_json::from_slice(&data).ok()?;
    entries
        .into_iter()
        .rev()
        .find_map(|entry| entry.email.as_deref().and_then(normalize_email))
}

fn ms_to_secs(ms: f64) -> Option<f64> {
    (ms.is_finite() && ms > 0.0).then_some(ms / 1000.0)
}

fn pt_window(window: &str, bucket_id: &str) -> Window {
    let lower_id = bucket_id.to_ascii_lowercase();
    if window == "weekly" || lower_id.contains("weekly") {
        Window::Weekly
    } else if window == "5h" || lower_id.contains("5h") {
        Window::FiveHours
    } else {
        Window::Other
    }
}

fn sample_group_name(bucket_id: &str) -> String {
    let lower = bucket_id.to_ascii_lowercase();
    if lower.starts_with("gemini") {
        "Gemini Models".into()
    } else if lower.starts_with("3p") || lower.starts_with("claude") || lower.starts_with("gpt") {
        "Claude and GPT models".into()
    } else if lower.starts_with("argon") {
        "Gemini 4 Argon".into()
    } else {
        bucket_id.split('-').next().filter(|s| !s.is_empty()).unwrap_or(bucket_id).into()
    }
}

fn group_rank(name: &str) -> u8 {
    if name.eq_ignore_ascii_case("Gemini Models") {
        0
    } else if name.eq_ignore_ascii_case("Claude and GPT models") {
        1
    } else if name.eq_ignore_ascii_case("Gemini 4 Argon") {
        2
    } else {
        3
    }
}

fn sort_buckets(buckets: &mut [Bucket]) {
    buckets.sort_by_key(|bucket| match bucket.window {
        Window::FiveHours => 0,
        Window::Weekly => 1,
        Window::Other => 2,
    });
}

fn pt_convert_groups(pt_groups: Vec<PtGroup>) -> Option<Vec<Group>> {
    let groups: Vec<_> = pt_groups
        .into_iter()
        .take(32)
        .filter_map(|group| {
            let mut fallback_name = None;
            let mut buckets: Vec<_> = group
                .buckets
                .into_iter()
                .take(16)
                .filter(|bucket| !bucket.disabled)
                .filter_map(|bucket| {
                    let remaining = bucket
                        .remaining_fraction
                        .filter(|v| v.is_finite() && (0. ..=1.).contains(v))?;
                    if fallback_name.is_none() && !bucket.bucket_id.is_empty() {
                        fallback_name = Some(sample_group_name(&bucket.bucket_id));
                    }
                    Some(Bucket {
                        label: bucket.bucket_id.chars().take(90).collect(),
                        window: pt_window(&bucket.window, &bucket.bucket_id),
                        remaining: Some(remaining),
                        reset: bucket.reset_time_ms.and_then(ms_to_secs),
                    })
                })
                .collect();
            sort_buckets(&mut buckets);
            let trimmed = group.display_name.trim();
            let name: String = if trimmed.is_empty() {
                fallback_name.unwrap_or_default()
            } else {
                trimmed.chars().take(90).collect()
            };
            (!name.is_empty() && !buckets.is_empty()).then_some(Group { name, buckets })
        })
        .collect();
    (!groups.is_empty()).then_some(groups)
}

fn parse_powertools_snapshots(data: &[u8], active_email: Option<&str>) -> Option<CachedQuota> {
    let parsed: HashMap<String, PtSnapshotEntry> = serde_json::from_slice(data).ok()?;
    let mut matching = None::<(f64, Vec<Group>)>;
    let mut latest = None::<(f64, Vec<Group>)>;
    for (raw_key, entry) in parsed {
        let Some(email) = entry
            .email
            .as_deref()
            .and_then(normalize_email)
            .or_else(|| normalize_email(&raw_key))
        else {
            continue;
        };
        let Some(observed_at) = entry.observed_at.and_then(ms_to_secs) else {
            continue;
        };
        let Some(groups) = pt_convert_groups(entry.groups) else {
            continue;
        };
        if active_email == Some(email.as_str())
            && matching.as_ref().is_none_or(|(best, _)| observed_at > *best)
        {
            matching = Some((observed_at, groups.clone()));
        }
        if latest.as_ref().is_none_or(|(best, _)| observed_at > *best) {
            latest = Some((observed_at, groups));
        }
    }
    matching.or(latest).map(|(observed_at, groups)| CachedQuota { groups, observed_at })
}

fn parse_powertools_accounts(data: &[u8], active_email: Option<&str>) -> Option<CachedQuota> {
    let parsed: PtAccountsFile = serde_json::from_slice(data).ok()?;
    let active_id = parsed.active_id.as_deref().filter(|id| !id.is_empty());
    let mut by_id = None::<(f64, Vec<Group>)>;
    let mut by_email = None::<(f64, Vec<Group>)>;
    let mut latest = None::<(f64, Vec<Group>)>;
    for entry in parsed.accounts {
        if entry.source.as_deref() == Some("preview") || entry.id.starts_with("preview-") {
            continue;
        }
        let Some(observed_at) = entry
            .quota_observed_at_ms
            .or(entry.synced_at_ms)
            .and_then(ms_to_secs)
        else {
            continue;
        };
        let Some(groups) = pt_convert_groups(entry.groups) else {
            continue;
        };
        let email = entry.email.as_deref().and_then(normalize_email);
        if active_id == Some(entry.id.as_str())
            && by_id.as_ref().is_none_or(|(best, _)| observed_at > *best)
        {
            by_id = Some((observed_at, groups.clone()));
        }
        if active_email.is_some()
            && email.as_deref() == active_email
            && by_email.as_ref().is_none_or(|(best, _)| observed_at > *best)
        {
            by_email = Some((observed_at, groups.clone()));
        }
        if latest.as_ref().is_none_or(|(best, _)| observed_at > *best) {
            latest = Some((observed_at, groups));
        }
    }
    by_id
        .or(by_email)
        .or(latest)
        .map(|(observed_at, groups)| CachedQuota { groups, observed_at })
}

fn latest_sample_point(entry: &PtSampleEntry) -> Option<(f64, f64)> {
    entry
        .pending_checkpoint
        .iter()
        .chain(entry.checkpoints.iter().rev())
        .chain(entry.curve.iter().rev())
        .filter_map(|pt| {
            let at_ms = pt.at_ms.filter(|v| v.is_finite() && *v > 0.0)?;
            let frac = pt.fraction.filter(|v| v.is_finite() && (0. ..=1.).contains(v))?;
            Some((at_ms, frac))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
}

fn parse_powertools_samples(data: &[u8], active_email: Option<&str>) -> Option<CachedQuota> {
    let parsed: Vec<PtSampleEntry> = serde_json::from_slice(data).ok()?;
    struct ParsedSample {
        email: String,
        bucket_id: String,
        observed_ms: f64,
        reset_ms: f64,
        fraction: f64,
    }
    let mut rows = Vec::new();
    for entry in parsed {
        let Some((raw_email, raw_bucket)) = entry.id.split_once("::") else {
            continue;
        };
        let Some(email) = normalize_email(raw_email) else {
            continue;
        };
        let bucket_id = raw_bucket.trim();
        if bucket_id.is_empty() {
            continue;
        }
        let Some(reset_ms) = entry.reset_time_ms.filter(|v| v.is_finite() && *v > 0.0) else {
            continue;
        };
        let Some((pt_ms, fraction)) = latest_sample_point(&entry) else {
            continue;
        };
        let observed_ms = entry
            .last_at
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(pt_ms)
            .max(pt_ms);
        rows.push(ParsedSample {
            email,
            bucket_id: bucket_id.to_owned(),
            observed_ms,
            reset_ms,
            fraction,
        });
    }
    let sample_order = |a: &ParsedSample, b: &ParsedSample| {
        a.observed_ms
            .total_cmp(&b.observed_ms)
            .then_with(|| a.reset_ms.total_cmp(&b.reset_ms))
    };
    let target_email = if let Some(email) = active_email.filter(|e| rows.iter().any(|r| r.email == *e)) {
        email.to_owned()
    } else {
        rows.iter()
            .max_by(|a, b| sample_order(a, b))?
            .email
            .clone()
    };

    let mut latest_by_bucket: HashMap<String, ParsedSample> = HashMap::new();
    for row in rows {
        if row.email != target_email {
            continue;
        }
        match latest_by_bucket.get(&row.bucket_id) {
            Some(prev) if sample_order(prev, &row) != std::cmp::Ordering::Less => {}
            _ => {
                latest_by_bucket.insert(row.bucket_id.clone(), row);
            }
        }
    }
    if latest_by_bucket.is_empty() {
        return None;
    }

    let mut max_observed_ms = 0.0_f64;
    let mut grouped: HashMap<String, Vec<Bucket>> = HashMap::new();
    for (bucket_id, row) in latest_by_bucket {
        max_observed_ms = max_observed_ms.max(row.observed_ms);
        let group_name = sample_group_name(&bucket_id);
        grouped.entry(group_name).or_default().push(Bucket {
            label: bucket_id.chars().take(90).collect(),
            window: pt_window("", &bucket_id),
            remaining: Some(row.fraction),
            reset: ms_to_secs(row.reset_ms),
        });
    }
    let mut groups: Vec<_> = grouped
        .into_iter()
        .map(|(name, mut buckets)| {
            sort_buckets(&mut buckets);
            Group { name, buckets }
        })
        .collect();
    groups.sort_by(|a, b| group_rank(&a.name).cmp(&group_rank(&b.name)).then_with(|| a.name.cmp(&b.name)));
    let observed_at = ms_to_secs(max_observed_ms)?;
    Some(CachedQuota { groups, observed_at })
}

fn read_powertools_cache_from(cache_dir: &Path, app_storage_path: Option<&Path>) -> Option<CachedQuota> {
    let email = active_email(app_storage_path, cache_dir);
    let snapshots = read_bounded(&cache_dir.join("quota-snapshots.json"), MAX_CACHE_BYTES)
        .and_then(|d| parse_powertools_snapshots(&d, email.as_deref()));
    let accounts = read_bounded(&cache_dir.join("accounts.json"), MAX_CACHE_BYTES)
        .and_then(|d| parse_powertools_accounts(&d, email.as_deref()));
    let rich = match (snapshots, accounts) {
        (Some(a), Some(b)) => Some(if a.observed_at >= b.observed_at { a } else { b }),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let samples = read_bounded(&cache_dir.join("quota-samples.json"), MAX_CACHE_BYTES)
        .and_then(|d| parse_powertools_samples(&d, email.as_deref()));
    match (rich, samples) {
        (Some(r), Some(s)) if s.observed_at > r.observed_at + 60. => Some(s),
        (Some(r), _) => Some(r),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

fn read_powertools_cache() -> Option<CachedQuota> {
    let home = PathBuf::from(env::var_os("USERPROFILE")?);
    if !home.is_absolute() {
        return None;
    }
    let cache_dir = home.join(".gemini/antigravity/plugin_data/agy-powertools");
    let app_storage = env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("Antigravity/app_storage.json"));
    read_powertools_cache_from(&cache_dir, app_storage.as_deref())
}

fn read_current(exe: &Path, stop: &crate::Stop) -> Result<(Source, Vec<Group>, f64, bool)> {
    match read(exe, stop) {
        Ok((_, groups)) => Ok((Source::LocalApi, groups, crate::now(), false)),
        Err(error) if error.to_string() == PRIVATE_BRIDGE => {
            let Some(cached) = read_powertools_cache() else {
                return Err(error);
            };
            let now = crate::now();
            let stale = (now - cached.observed_at) > CACHE_STALE_SECS
                || cached.groups.iter().flat_map(|g| &g.buckets).any(|b| {
                    b.reset.is_some_and(|r| r > cached.observed_at && r <= now)
                        && b.remaining.is_some_and(|f| f < 1.0)
                });
            Ok((Source::PowertoolsCache, cached.groups, cached.observed_at, stale))
        }
        Err(error) => Err(error),
    }
}

pub fn start(state: &crate::State, stop: &crate::Stop) -> Option<thread::JoinHandle<()>> {
    let exe = super::executable()?;
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new()
        .name("antigravity-quota".into())
        .spawn(move || {
            let mut due = Instant::now();
            let mut previous_host = 0;
            let mut view = Arc::new(View::default());
            while !stop.load(Ordering::Relaxed) {
                let host = {
                    let shared = state.lock().unwrap();
                    if shared.antigravity_enabled {
                        shared.antigravity_desktop.hwnd
                    } else {
                        0
                    }
                };
                if host != previous_host && (host == 0 || previous_host == 0) {
                    view = Arc::new(View::default());
                    state.lock().unwrap().antigravity_quota = view.clone();
                    due = Instant::now();
                }
                previous_host = host;
                if host != 0 && Instant::now() >= due {
                    let interval = match read_current(&exe, &stop) {
                        Ok((source, groups, checked_at, stale)) => {
                            view = Arc::new(View {
                                groups,
                                checked_at: Some(checked_at),
                                stale,
                                error: None,
                                source,
                            });
                            if source == Source::PowertoolsCache {
                                CACHE_REFRESH
                            } else {
                                REFRESH
                            }
                        }
                        Err(error) => {
                            let retain = !view.groups.is_empty()
                                && view.checked_at.is_some_and(|time| crate::now() - time <= 600.);
                            let mut failed = if retain { (*view).clone() } else { View::default() };
                            failed.stale = retain;
                            failed.error = Some(error.to_string());
                            view = Arc::new(failed);
                            Duration::from_secs(30)
                        }
                    };
                    let mut shared = state.lock().unwrap();
                    if shared.antigravity_enabled && shared.antigravity_desktop.hwnd != 0 {
                        shared.antigravity_quota = view.clone();
                    }
                    due = Instant::now() + interval;
                }
                thread::sleep(Duration::from_millis(400));
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn groups_keep_gemini_and_argon_separate_and_preserve_zero() {
        let data = br#"{"response":{"groups":[
            {"displayName":"Gemini Models","buckets":[
                {"window":"weekly","remainingFraction":0.21},
                {"window":"5h","remainingFraction":0,"resetTime":"2026-11-20T18:13:47Z"}]},
            {"displayName":"Gemini 4 Argon","buckets":[{"window":"weekly","remainingFraction":0.55}]}
        ]}}"#;
        let view = View {
            groups: parse(data).unwrap(),
            ..Default::default()
        };
        assert_eq!(view.gemini(Window::FiveHours).unwrap().remaining, Some(0.));
        assert_eq!(view.gemini(Window::Weekly).unwrap().remaining, Some(0.21));
        assert_eq!(view.groups[1].buckets.len(), 1);
    }

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(prefix: &str) -> Result<Self> {
            let root = crate::guard::test_workspace().join("tmp");
            std::fs::create_dir_all(&root)?;
            let dir = root.join(format!("{prefix}-{:016x}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn powertools_snapshots_selects_active_account_and_parses_groups() -> Result<()> {
        let dir = TestDir::new("pt-snapshots")?;
        let cache = dir.0.join("cache");
        std::fs::create_dir_all(&cache)?;
        let app_storage = dir.0.join("app_storage.json");
        let mut bom_json = b"\xEF\xBB\xBF".to_vec();
        bom_json.extend_from_slice(br#"{"agy.onboarding.lastLoginUsername":"Active.User@example.com"}"#);
        std::fs::write(&app_storage, bom_json)?;

        let snapshots = br#"{
            "other@example.com": {
                "email": "other@example.com",
                "observedAt": 1797000900000,
                "groups": [{"displayName": "Gemini Models", "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.25, "resetTimeMs": 1797010000000}]}]
            },
            "active.user@example.com": {
                "email": "active.user@example.com",
                "observedAt": 1797000500000,
                "groups": [{"displayName": "Gemini Models", "buckets": [
                    {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.67, "resetTimeMs": 1797500000000},
                    {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.88, "resetTimeMs": 1797018000000}
                ]}]
            }
        }"#;
        std::fs::write(cache.join("quota-snapshots.json"), snapshots)?;

        let cached = read_powertools_cache_from(&cache, Some(&app_storage)).context("missing snapshot")?;
        assert!((cached.observed_at - 1_797_000_500.0).abs() < 0.001);
        let view = View { groups: cached.groups, ..Default::default() };
        assert_eq!(view.gemini(Window::FiveHours).unwrap().remaining, Some(0.88));
        assert_eq!(view.gemini(Window::Weekly).unwrap().remaining, Some(0.67));
        assert_eq!(view.gemini(Window::Weekly).unwrap().reset, Some(1_797_500_000.0));
        Ok(())
    }

    #[test]
    fn powertools_accounts_json_selects_active_id_and_skips_preview() -> Result<()> {
        let dir = TestDir::new("pt-accounts")?;
        let cache = dir.0.join("cache");
        std::fs::create_dir_all(&cache)?;
        let accounts = br#"{
            "activeId": "acc-2",
            "accounts": [
                {"id": "preview-1", "email": "preview@example.com", "source": "preview", "quotaObservedAtMs": 1797000999000, "groups": [{"displayName": "Gemini Models", "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.1}]}]},
                {"id": "acc-1", "email": "first@example.com", "quotaObservedAtMs": 1797000800000, "groups": [{"displayName": "Gemini Models", "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.2}]}]},
                {"id": "acc-2", "email": "second@example.com", "syncedAtMs": 1797000600000, "groups": [{"displayName": "Gemini Models", "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.91, "resetTimeMs": 1797018000000}]}]}
            ]
        }"#;
        std::fs::write(cache.join("accounts.json"), accounts)?;
        let cached = read_powertools_cache_from(&cache, None).context("missing account cache")?;
        assert!((cached.observed_at - 1_797_000_600.0).abs() < 0.001);
        let view = View { groups: cached.groups, ..Default::default() };
        assert_eq!(view.gemini(Window::FiveHours).unwrap().remaining, Some(0.91));
        Ok(())
    }

    #[test]
    fn powertools_samples_deduplicates_cycles_and_maps_groups() -> Result<()> {
        let dir = TestDir::new("pt-samples")?;
        let cache = dir.0.join("cache");
        std::fs::create_dir_all(&cache)?;
        std::fs::write(cache.join("account-timeline.json"), br#"[{"email":"user@example.com","sinceMs":0}]"#)?;
        let samples = br#"[
            {"id": "user@example.com::gemini-5h", "resetTimeMs": 1796282432000, "lastAt": 1796277216840, "checkpoints": [{"atMs": 1796277172501, "fraction": 0.98}], "pendingCheckpoint": {"atMs": 1796277188706, "fraction": 0.95}},
            {"id": "user@example.com::gemini-5h", "resetTimeMs": 1796724565000, "lastAt": 1796715760489, "checkpoints": [{"atMs": 1796715730546, "fraction": 0.87}], "pendingCheckpoint": {"atMs": 1796715760489, "fraction": 0.84}},
            {"id": "user@example.com::gemini-weekly", "resetTimeMs": 1797134279000, "lastAt": 1796715700000, "checkpoints": [{"atMs": 1796715600000, "fraction": 0.70}]},
            {"id": "user@example.com::3p-weekly", "resetTimeMs": 1797063217000, "lastAt": 1796715500000, "curve": [{"atMs": 1796715500000, "fraction": 0.93}]},
            {"id": "user@example.com::argon-weekly", "resetTimeMs": 1797063217000, "lastAt": 1796715400000, "checkpoints": [{"atMs": 1796715400000, "fraction": 0.55}]}
        ]"#;
        std::fs::write(cache.join("quota-samples.json"), samples)?;

        let cached = read_powertools_cache_from(&cache, None).context("missing samples")?;
        let view = View { groups: cached.groups, ..Default::default() };
        assert_eq!(view.groups.len(), 3);
        assert_eq!(view.groups[0].name, "Gemini Models");
        assert_eq!(view.groups[1].name, "Claude and GPT models");
        assert_eq!(view.groups[2].name, "Gemini 4 Argon");
        assert_eq!(view.gemini(Window::FiveHours).unwrap().remaining, Some(0.84));
        assert_eq!(view.gemini(Window::Weekly).unwrap().remaining, Some(0.70));
        assert_eq!(view.groups[2].buckets[0].remaining, Some(0.55));
        Ok(())
    }

    #[test]
    fn powertools_cache_prefers_rich_snapshot_unless_samples_newer_and_ignores_corrupt() -> Result<()> {
        let dir = TestDir::new("pt-precedence")?;
        let cache = dir.0.join("cache");
        std::fs::create_dir_all(&cache)?;
        assert!(read_powertools_cache_from(&cache, None).is_none());

        std::fs::write(cache.join("quota-snapshots.json"), br#"{"broken"#)?;
        std::fs::write(cache.join("quota-samples.json"), br#"[{"id":"a@b::gemini-5h","resetTimeMs":1797018000000,"lastAt":1797000500000,"checkpoints":[{"atMs":1797000500000,"fraction":0.5}]}]"#)?;
        let from_samples = read_powertools_cache_from(&cache, None).context("expected samples fallback")?;
        assert_eq!(from_samples.groups[0].buckets[0].remaining, Some(0.5));

        std::fs::write(cache.join("quota-snapshots.json"), br#"{"a@b":{"email":"a@b","observedAt":1797000480000,"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.6}]}]}}"#)?;
        let rich_preferred = read_powertools_cache_from(&cache, None).context("expected rich within 60s")?;
        assert_eq!(rich_preferred.groups[0].buckets[0].remaining, Some(0.6));

        std::fs::write(cache.join("quota-snapshots.json"), br#"{"a@b":{"email":"a@b","observedAt":1797000400000,"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.6}]}]}}"#)?;
        let newer_samples = read_powertools_cache_from(&cache, None).context("expected newer samples >60s")?;
        assert_eq!(newer_samples.groups[0].buckets[0].remaining, Some(0.5));
        Ok(())
    }

    #[test]
    #[ignore = "Reads actual quota from an already running, signed-in Antigravity Desktop"]
    fn desktop_quota_smoke() -> Result<()> {
        let (source, groups, _, _) = read_current(
            &super::super::executable().context("Antigravity is not installed")?,
            &Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )?;
        let view = View {
            groups,
            ..Default::default()
        };
        ensure!(
            [Window::FiveHours, Window::Weekly].into_iter().all(|window|
                view.gemini(window).is_some_and(|bucket| bucket.remaining.is_some() && bucket.reset.is_some())),
            "Gemini windows unavailable"
        );
        println!(
            "Verified Antigravity quota via {}: {} groups, Gemini 5h and 7d with resets",
            source.label(false), view.groups.len()
        );
        Ok(())
    }
}
