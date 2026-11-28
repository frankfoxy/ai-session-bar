//! Account quota snapshots from the running Antigravity Desktop language server.
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::c_void,
    io::Read,
    mem::{offset_of, size_of},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{atomic::Ordering, mpsc, Arc},
    thread,
    time::{Duration, Instant, SystemTime},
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
const CLI_REFRESH: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: usize = 128 * 1024;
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
    Cli,
}

impl Source {
    pub fn label(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::LocalApi, true) => "本地 API",
            (Self::LocalApi, false) => "Local API",
            (Self::Cli, _) => "Antigravity CLI",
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
struct CliReport {
    status: String,
    num_turns: u64,
    command: CliCommand,
}
#[derive(Deserialize)]
struct CliCommand {
    name: String,
    data: Summary,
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

fn parse_cli(data: &[u8]) -> Result<Vec<Group>> {
    let report: CliReport =
        serde_json::from_slice(data).context("Unknown Antigravity CLI quota response")?;
    ensure!(
        report.status == "SUCCESS" && report.num_turns == 0
            && matches!(report.command.name.as_str(), "usage" | "quota"),
        "Antigravity CLI did not return a read-only quota report"
    );
    quota_groups(report.command.data)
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

fn cli_executable() -> Option<PathBuf> {
    // Official default Windows install location, even when PATH is unchanged.
    let exe = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("agy/bin/agy.exe");
    (exe.is_absolute() && exe.is_file()).then_some(exe)
}

fn run_cli(exe: &Path, runtime: &Path, stop: &crate::Stop, args: &[&str]) -> Result<Vec<u8>> {
    ensure!(!stop.load(Ordering::Relaxed), "Quota read cancelled");
    let mut child = Command::new(exe)
        .args(args)
        .current_dir(runtime)
        .creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not start Antigravity CLI")?;
    let stdout = child.stdout.take().context("Antigravity CLI output is unavailable")?;
    let (send, result) = mpsc::sync_channel(1);
    if let Err(error) = thread::Builder::new().name("antigravity-cli-quota-output".into()).spawn(move || {
        let mut data = Vec::new();
        let read = stdout.take(RESPONSE_LIMIT as u64 + 1).read_to_end(&mut data);
        let _ = send.send(read.map(|_| data));
    }) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("Could not read Antigravity CLI output");
    }
    let deadline = Instant::now() + Duration::from_secs(25);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Antigravity CLI quota query cancelled or timed out");
        }
        thread::sleep(Duration::from_millis(100));
    };
    ensure!(status.success(), "Antigravity CLI quota query failed");
    let data = result.recv_timeout(Duration::from_secs(1))
        .context("Antigravity CLI quota output did not close")??;
    ensure!(data.len() <= RESPONSE_LIMIT, "Antigravity CLI quota response exceeded its limit");
    Ok(data)
}

type CliRevision = (PathBuf, u64, SystemTime);

fn read_cli(exe: &Path, runtime: &Path, stop: &crate::Stop, verified: &mut Option<CliRevision>) -> Result<Vec<Group>> {
    let metadata = exe.metadata()?;
    let revision = (exe.to_owned(), metadata.len(), metadata.modified()?);
    if verified.as_ref() != Some(&revision) {
        let version = run_cli(exe, runtime, stop, &["--version"])?;
        let parts = std::str::from_utf8(&version)?.trim().trim_start_matches('v').split('.')
            .map(str::parse::<u32>).collect::<std::result::Result<Vec<_>, _>>();
        // Older CLI builds did not reliably handle /usage without an agent turn.
        ensure!(
            parts.is_ok_and(|parts| matches!(parts.as_slice(), [major, minor, patch] if (*major, *minor, *patch) >= (1, 1, 11))),
            "Antigravity CLI 1.1.11 or later is required for read-only quotas"
        );
        *verified = Some(revision);
    }
    let data = run_cli(exe, runtime, stop, &["--print", "/usage", "--output-format", "json"])?;
    parse_cli(&data)
}

fn read_current(exe: &Path, runtime: &Path, stop: &crate::Stop, verified: &mut Option<CliRevision>) -> Result<(Source, Vec<Group>)> {
    match read(exe, stop) {
        Ok((_, groups)) => Ok((Source::LocalApi, groups)),
        Err(error) if error.to_string() == PRIVATE_BRIDGE => {
            let cli = cli_executable().ok_or(error)?;
            Ok((Source::Cli, read_cli(&cli, runtime, stop, verified)?))
        }
        Err(error) => Err(error),
    }
}

pub fn start(state: &crate::State, stop: &crate::Stop, runtime: &Path) -> Option<thread::JoinHandle<()>> {
    let exe = super::executable()?;
    let runtime = runtime.to_owned();
    let state = state.clone();
    let stop = stop.clone();
    thread::Builder::new()
        .name("antigravity-quota".into())
        .spawn(move || {
            let mut due = Instant::now();
            let mut previous_host = 0;
            let mut view = Arc::new(View::default());
            let mut verified_cli = None;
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
                    let interval = match read_current(&exe, &runtime, &stop, &mut verified_cli) {
                        Ok((source, groups)) => {
                            view = Arc::new(View {
                                groups,
                                checked_at: Some(crate::now()),
                                stale: false,
                                error: None,
                                source,
                            });
                            if source == Source::Cli { CLI_REFRESH } else { REFRESH }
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

    #[test]
    fn cli_report_preserves_both_windows_and_requires_a_read_only_response() {
        let data = br#"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.67,"reset_time":"2026-11-28T08:48:36Z"},
                {"name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0,"reset_time":"2026-11-22T14:48:36Z"}]},
            {"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":1}]}
        ]}}}"#;
        let view = View { groups: parse_cli(data).unwrap(), ..Default::default() };
        assert_eq!(view.gemini(Window::FiveHours).unwrap().remaining, Some(0.));
        assert_eq!(view.gemini(Window::Weekly).unwrap().remaining, Some(0.67));
        assert!(view.gemini(Window::Weekly).unwrap().reset.is_some());
        assert_eq!(view.groups.len(), 2);
        let mut model_result: serde_json::Value = serde_json::from_slice(data).unwrap();
        model_result["num_turns"] = 1.into();
        assert!(parse_cli(&serde_json::to_vec(&model_result).unwrap()).is_err());
    }

    #[test]
    #[ignore = "Reads actual quota from an already running, signed-in Antigravity Desktop"]
    fn desktop_quota_smoke() -> Result<()> {
        let (source, groups) = read_current(
            &super::super::executable().context("Antigravity is not installed")?,
            &crate::runtime::temporary_root(),
            &Arc::new(std::sync::atomic::AtomicBool::new(false)),
            &mut None,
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
