use crate::{push::feishu_reply::{CodexReply, Outcome}, State, Stop};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::Ordering,
    thread,
    time::Duration,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const SIDECAR: &str = "codex-session-bar-feishu";
const SCRIPT: &str = include_str!("feishu_sidecar.cjs");
const KEY: &str = "CSB_ANTIGRAVITY_FEISHU_KEY";

fn config_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("USERPROFILE")?);
    home.is_absolute().then(|| home.join(".gemini").join("config"))
}

fn read_optional(path: &Path, limit: u64) -> Result<Vec<u8>> {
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

fn sidecar_manifest(script: &Path, shared_key: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&json!({
        "display_name": "Session Bar Feishu replies",
        "description": "Delivers Feishu replies to the original Antigravity Desktop conversation",
        "command": "node",
        "args": [script, "--serve"],
        "restart_policy": "on-failure",
        "env": { (KEY): shared_key }
    }))?)
}

pub(crate) fn configured() -> bool {
    installed_key().is_some()
}

pub(crate) fn install() -> Result<()> {
    ensure!(super::executable().is_some(), "Antigravity Desktop is not installed");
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
    let next_manifest = sidecar_manifest(&script, &shared_key)?;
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

fn repair_in(config_dir: &Path) -> Result<bool> {
    let directory = config_dir.join("sidecars").join(SIDECAR);
    let manifest = directory.join("sidecar.json");
    let previous = read_optional(&manifest, 12_000)?;
    if previous.is_empty() {
        return Ok(false);
    }
    let Ok(previous_value) = serde_json::from_slice::<Value>(&previous) else {
        return Ok(false);
    };
    let Some(shared_key) = key(&previous_value) else {
        return Ok(false);
    };
    let config_bytes = read_optional(&config_dir.join("config.json"), 256 * 1024)?;
    if config_bytes.is_empty() {
        return Ok(false);
    }
    let Ok(config) = serde_json::from_slice::<Value>(&config_bytes) else {
        return Ok(false);
    };
    if config["sidecars"][SIDECAR]["enabled"].as_bool() != Some(true) {
        return Ok(false);
    }
    let script = directory.join("feishu_sidecar.cjs");
    let next_manifest = sidecar_manifest(&script, shared_key)?;
    let mut changed = false;
    if read_optional(&script, 256 * 1024)? != SCRIPT.as_bytes() {
        fs::write(&script, SCRIPT)?;
        changed = true;
    }
    if previous != next_manifest {
        fs::write(&manifest, next_manifest)?;
        changed = true;
    }
    Ok(changed)
}

pub(crate) fn repair_if_installed() -> Result<bool> {
    let Some(config_dir) = config_dir() else {
        return Ok(false);
    };
    repair_in(&config_dir)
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
            let mut outcome = match request.as_ref().and_then(|request| deliver(request, enabled).ok()) {
                Some(outcome) => outcome,
                None => Outcome::AntigravitySidecarUnavailable,
            };
            if matches!(
                outcome,
                Outcome::AntigravitySidecarUnavailable | Outcome::AntigravityImageBridgeOld
            ) && enabled()
            {
                let repaired = repair_if_installed().unwrap_or(false);
                if matches!(outcome, Outcome::AntigravitySidecarUnavailable) || repaired {
                    thread::sleep(Duration::from_millis(if repaired { 2500 } else { 1500 }));
                    if enabled() {
                        if let Some(request) = request.as_ref() {
                            if let Ok(retried) = deliver(request, enabled) {
                                outcome = retried;
                            }
                        }
                    }
                }
            }
            outcome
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
    let mut worker = node
        .command()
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Result<Self> {
            let root = crate::guard::test_workspace().join("tmp");
            fs::create_dir_all(&root)?;
            let dir = root.join(format!("{prefix}-{:016x}", rand::random::<u64>()));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn repair_updates_stale_command_and_script_without_touching_disabled_or_missing() -> Result<()> {
        let temp = TempDir::new("feishu-sidecar-repair")?;
        let cfg_dir = temp.0.as_path();

        // Missing sidecar does nothing and creates nothing.
        assert!(!repair_in(cfg_dir)?);
        assert!(!cfg_dir.join("sidecars").exists());

        let sidecar_dir = cfg_dir.join("sidecars").join(SIDECAR);
        fs::create_dir_all(&sidecar_dir)?;
        let shared_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let stale_manifest = serde_json::to_vec_pretty(&json!({
            "command": r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1120.6357.0_x64__2p2nqsd0c76g0\app\resources\cua_node\bin\node.exe",
            "args": [sidecar_dir.join("feishu_sidecar.cjs"), "--serve"],
            "env": { (KEY): shared_key }
        }))?;
        let manifest_path = sidecar_dir.join("sidecar.json");
        let script_path = sidecar_dir.join("feishu_sidecar.cjs");
        fs::write(&manifest_path, &stale_manifest)?;
        fs::write(&script_path, b"// outdated script")?;

        // Disabled sidecar in config.json leaves files untouched.
        fs::write(
            cfg_dir.join("config.json"),
            serde_json::to_vec_pretty(&json!({ "sidecars": { (SIDECAR): { "enabled": false } } }))?,
        )?;
        assert!(!repair_in(cfg_dir)?);
        assert_eq!(fs::read(&manifest_path)?, stale_manifest);
        assert_eq!(fs::read(&script_path)?, b"// outdated script");

        // Enabled sidecar is repaired in place while preserving shared_key.
        fs::write(
            cfg_dir.join("config.json"),
            serde_json::to_vec_pretty(&json!({ "sidecars": { (SIDECAR): { "enabled": true } } }))?,
        )?;
        assert!(repair_in(cfg_dir)?);
        let repaired: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        assert_eq!(repaired["command"], "node");
        assert_eq!(repaired["env"][KEY], shared_key);
        assert_eq!(repaired["args"][1], "--serve");
        assert_eq!(fs::read(&script_path)?, SCRIPT.as_bytes());

        // Second pass is a no-op.
        assert!(!repair_in(cfg_dir)?);
        Ok(())
    }

    #[test]
    fn sidecar_pipe_supersede_and_dead_host_release() -> Result<()> {
        let node = crate::desktop::find_node().context("Node.js unavailable")?;
        let temp = TempDir::new("feishu-sidecar-pipe")?;
        let script_path = temp.0.join("feishu_sidecar.cjs");
        fs::write(&script_path, SCRIPT)?;
        let key: String = rand::random::<[u8; 32]>().iter().map(|b| format!("{b:02x}")).collect();

        let harness = r#"
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const http = require("node:http");
const fs = require("node:fs");

const [scriptPath, key] = process.argv.slice(2);

function startMockHost() {
    return new Promise((resolve, reject) => {
        const srv = http.createServer((req, res) => {
            req.resume();
            res.writeHead(404, { "Content-Type": "application/json" });
            res.end(JSON.stringify({ code: "not_found" }));
        });
        srv.on("error", reject);
        srv.listen(0, "127.0.0.1", () => resolve(srv));
    });
}

function runProbe() {
    return new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [scriptPath], {
            stdio: ["pipe", "pipe", "pipe"],
            windowsHide: true,
        });
        let out = "", err = "";
        child.stdout.on("data", (d) => { out += d; });
        child.stderr.on("data", (d) => { err += d; });
        child.on("error", reject);
        child.on("close", (code) => {
            if (code !== 0 && !out.trim()) reject(new Error(`probe exit ${code}: ${err}`));
            else resolve(out.trim());
        });
        child.stdin.end(JSON.stringify({ key, probe: true }));
    });
}

async function waitForProbe(expected, timeoutMs = 8000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
        const res = await runProbe();
        if (res === expected) return res;
        await new Promise((r) => setTimeout(r, 100));
    }
    throw new Error(`Timed out waiting for probe=${expected}`);
}

function spawnServer(port) {
    const child = spawn(process.execPath, [scriptPath, "--serve"], {
        env: {
            ...process.env,
            ANTIGRAVITY_LS_ADDRESS: `127.0.0.1:${port}`,
            ANTIGRAVITY_CSRF_TOKEN: "test-csrf-token",
            CSB_ANTIGRAVITY_FEISHU_KEY: key,
        },
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
    });
    const exitPromise = new Promise((resolve) => child.once("exit", (code, sig) => resolve({ code, sig })));
    return { child, exitPromise };
}

(async () => {
    const host1 = await startMockHost();
    const host2 = await startMockHost();
    let s1 = null, s2 = null;
    try {
        s1 = spawnServer(host1.address().port);
        assert.equal(await waitForProbe("ready"), "ready");

        s2 = spawnServer(host2.address().port);
        const s1Exit = await Promise.race([
            s1.exitPromise,
            new Promise((_, rej) => setTimeout(() => rej(new Error("s1 did not exit on supersede")), 8000)),
        ]);
        assert.equal(s1Exit.code, 0);
        assert.equal(await waitForProbe("ready"), "ready");

        await new Promise((r) => host2.close(r));
        assert.equal(await runProbe(), "unavailable");
        const s2Exit = await Promise.race([
            s2.exitPromise,
            new Promise((_, rej) => setTimeout(() => rej(new Error("s2 did not exit after dead host")), 8000)),
        ]);
        assert.equal(s2Exit.code, 1);
    } finally {
        try { s1?.child.kill(); } catch {}
        try { s2?.child.kill(); } catch {}
        try { host1.close(); } catch {}
        try { host2.close(); } catch {}
    }
})().catch((err) => {
    console.error(err);
    process.exit(1);
});
"#;
        let harness_path = temp.0.join("harness.cjs");
        fs::write(&harness_path, harness)?;

        let output = node
            .command()
            .arg(&harness_path)
            .arg(&script_path)
            .arg(&key)
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_PATH")
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()?;
        ensure!(
            output.status.success(),
            "Node pipe test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
