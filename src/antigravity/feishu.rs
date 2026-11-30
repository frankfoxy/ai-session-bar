use crate::{push::feishu_reply::{CodexReply, Outcome}, State, Stop};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::Ordering,
    thread,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const SIDECAR: &str = "codex-session-bar-feishu";
const SCRIPT: &str = include_str!("feishu_sidecar.cjs");
const KEY: &str = "CSB_ANTIGRAVITY_FEISHU_KEY";

fn config_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("USERPROFILE")?);
    home.is_absolute().then(|| home.join(".gemini/config"))
}

fn read_optional(path: &std::path::Path, limit: u64) -> Result<Vec<u8>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "Antigravity configuration exceeds the size limit");
    Ok(data)
}

fn key(value: &Value) -> Option<&str> {
    value["env"][KEY].as_str().filter(|s| {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn installed_key() -> Option<String> {
    let path = config_dir()?.join("sidecars").join(SIDECAR).join("sidecar.json");
    let value = serde_json::from_slice(&read_optional(&path, 12_000).ok()?).ok()?;
    Some(key(&value)?.into())
}

pub(crate) fn configured() -> bool {
    installed_key().is_some()
}

pub(crate) fn install() -> Result<()> {
    ensure!(super::executable().is_some(), "Antigravity Desktop is not installed");
    let node = crate::desktop::find_node().context("Node.js unavailable")?;
    let config_dir = config_dir().context("Antigravity configuration path unavailable")?;
    let path = config_dir.join("config.json");
    let original = read_optional(&path, 256 * 1024)?;
    let mut config: Value = if original.is_empty() { json!({}) } else { serde_json::from_slice(&original)? };
    let config_fields = config.as_object_mut().context("Invalid Antigravity configuration")?;
    let sidecars = config_fields.entry("sidecars").or_insert_with(|| json!({}))
        .as_object_mut().context("Invalid Antigravity sidecar settings")?;
    let settings = sidecars.entry(SIDECAR).or_insert_with(|| json!({}));
    settings.as_object_mut().context("Invalid Session Bar sidecar settings")?
        .insert("enabled".into(), true.into());

    let directory = config_dir.join("sidecars").join(SIDECAR);
    fs::create_dir_all(&directory)?;
    let manifest = directory.join("sidecar.json");
    let previous = read_optional(&manifest, 12_000)?;
    let shared_key: String = if previous.is_empty() {
        rand::random::<[u8; 32]>().iter().map(|b| format!("{b:02x}")).collect()
    } else {
        key(&serde_json::from_slice(&previous)?).context("Unknown Session Bar sidecar installation")?.into()
    };
    let script = directory.join("feishu_sidecar.cjs");
    let next_manifest = serde_json::to_vec_pretty(&json!({
        "display_name": "Session Bar Feishu replies",
        "description": "Delivers Feishu text replies to the original Antigravity Desktop conversation",
        "command": node,
        "args": [script, PathBuf::from("--serve")],
        "restart_policy": "on-failure",
        "env": { (KEY): shared_key }
    }))?;
    let next_config = serde_json::to_vec_pretty(&config)?;
    if read_optional(&script, 256 * 1024)? != SCRIPT.as_bytes() {
        fs::write(&script, SCRIPT)?;
    }
    if previous != next_manifest {
        fs::write(&manifest, next_manifest)?;
    }
    if original != next_config {
        ensure!(read_optional(&path, 256 * 1024)? == original, "Antigravity settings changed during installation");
        fs::write(path, next_config)?;
    }
    println!("Session Bar sidecar enabled in Antigravity Desktop");
    Ok(())
}

pub(crate) fn probe() -> Result<()> {
    let key = installed_key().context("Session Bar sidecar is not installed")?;
    let received = client(&json!({"key": key, "probe": true}), || true)?;
    ensure!(received == "ready", "Antigravity's desktop reply sidecar is not ready");
    println!("Antigravity desktop reply sidecar is ready");
    Ok(())
}

pub(crate) fn submit(state: &State, stop: &Stop, job: CodexReply) {
    let (state, stop) = (state.clone(), stop.clone());
    thread::spawn(move || {
        let enabled = || job.active() && !stop.load(Ordering::Relaxed)
            && state.lock().unwrap().antigravity_enabled;
        let outcome = if !enabled() {
            Outcome::BackgroundUnavailable
        } else {
            let request = installed_key().zip(super::id(&job.thread))
                .map(|(key, id)| json!({"key": key, "id": id, "text": job.text, "images": job.images.files()}));
            match request.and_then(|request| deliver(&request, enabled).ok()) {
                Some(outcome) => outcome,
                None => Outcome::AntigravitySidecarUnavailable,
            }
        };
        let _ = job.result.send(outcome);
    });
}

fn deliver(request: &Value, enabled: impl FnOnce() -> bool) -> Result<Outcome> {
    Ok(match client(request, enabled)?.as_str() {
        "sent" => Outcome::Sent,
        "busy" => Outcome::AntigravityActiveSession,
        "missing" => Outcome::AntigravityMissingSession,
        "image_bridge_old" => Outcome::AntigravityImageBridgeOld,
        "invalid_images" => Outcome::AntigravityInvalidImages,
        "unavailable" => Outcome::AntigravitySidecarUnavailable,
        "cancelled" => Outcome::Unavailable,
        _ => Outcome::Unconfirmed,
    })
}

fn client(request: &Value, enabled: impl FnOnce() -> bool) -> Result<String> {
    let node = crate::desktop::find_node().context("Node.js unavailable")?;
    let payload = serde_json::to_vec(request)?;
    let mut worker = Command::new(node)
        .args(["-e", SCRIPT])
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    let mut stdin = worker.stdin.take().context("Antigravity sidecar client has no input")?;
    let submitted = enabled() && stdin.write_all(&payload).is_ok();
    drop(stdin);
    let output = worker.wait_with_output()?;
    if !submitted { return Ok("cancelled".into()); }
    Ok(std::str::from_utf8(&output.stdout).unwrap_or_default().trim().into())
}
