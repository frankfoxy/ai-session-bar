use super::*;
use std::{
    env,
    io::{Read, Seek, SeekFrom},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Storage::FileSystem::{MoveFileExW, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING},
        UI::Controls::Dialogs::*,
    },
};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub(super) fn choose(title: &str, zh: bool) -> Result<Option<(PathBuf, Format)>> {
    let mut buf = vec![0u16; 32768];
    let name: String = title
        .chars()
        .filter(|c| !c.is_control() && !r#"\/:*?"<>|"#.contains(*c))
        .take(88)
        .collect();
    let name = name.trim_matches([' ', '.']);
    let name = if name.is_empty() { "Antigravity" } else { name };
    // A period in a suggested title can be mistaken for an extension.
    let default = wide(&format!("{} - Antigravity", name.replace('.', "·")));
    buf[..default.len()].copy_from_slice(&default);
    let filters = wide(
        "PDF (*.pdf)\0*.pdf\0Markdown (*.md)\0*.md\0TXT (*.txt)\0*.txt\0HTML (*.html)\0*.html\0",
    );
    let caption = wide(if zh {
        "导出 Antigravity 会话 · 在保存类型中选择格式"
    } else {
        "Export Antigravity chat · Choose a file type"
    });
    let ext = wide("pdf");
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filters.as_ptr()),
        nFilterIndex: 1,
        lpstrTitle: PCWSTR(caption.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrDefExt: PCWSTR(ext.as_ptr()),
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_NOTESTFILECREATE
            | OFN_OVERWRITEPROMPT
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    if !unsafe { GetSaveFileNameW(&mut dialog) }.as_bool() {
        let error = unsafe { CommDlgExtendedError() }.0;
        ensure!(error == 0, "Save dialog error {error}");
        return Ok(None);
    }
    let path = PathBuf::from(String::from_utf16(
        &buf[..buf.iter().position(|&b| b == 0).unwrap_or(buf.len())],
    )?);
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let format = [Format::Pdf, Format::Markdown, Format::Text, Format::Html]
        .into_iter()
        .find(|f| f.extension() == ext)
        .context("Choose .pdf, .md, .txt or .html / 请选择支持的文件扩展名")?;
    Ok(Some((path, format)))
}

pub(super) fn check_links(path: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    };
    let f = fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }?;
    ensure!(info.nNumberOfLinks == 1, "Choose a new file / 请另选文件名");
    Ok(())
}

pub(super) fn publish(src: &Path, dst: &Path) -> Result<()> {
    let wide_path = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (a, b) = (wide_path(src), wide_path(dst));
    unsafe {
        MoveFileExW(
            PCWSTR(a.as_ptr()),
            PCWSTR(b.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED,
        )
    }?;
    Ok(())
}

pub(super) fn print(dir: &Path, source: &Path) -> Result<PathBuf> {
    let edge = ["ProgramFiles(x86)", "ProgramFiles"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|p| PathBuf::from(p).join("Microsoft/Edge/Application/msedge.exe"))
        .find(|p| p.is_file())
        .context("PDF requires Microsoft Edge / 导出 PDF 需要 Microsoft Edge")?;
    let target = dir.join("conversation.pdf");
    let url = source
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/")
        .replace('%', "%25")
        .replace('#', "%23")
        .replace(' ', "%20");
    let mut child = Command::new(edge)
        .args([
            "--headless",
            "--no-first-run",
            "--disable-gpu",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--no-default-browser-check",
            "--no-pdf-header-footer",
        ])
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .arg(format!("--print-to-pdf={}", target.display()))
        .arg(format!("file:///{url}"))
        .current_dir(dir)
        .env("TEMP", dir)
        .env("TMP", dir)
        .env("TMPDIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Edge PDF export failed");
            // Edge's Windows launcher can exit before the renderer writes any
            // bytes. Wait for a closed, complete file before publishing it.
            if complete_pdf(&target).unwrap_or(false) {
                std::thread::sleep(Duration::from_millis(400));
                return Ok(target);
            }
        }
        if start.elapsed() > Duration::from_secs(300) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("PDF timed out / PDF 导出超时");
        }
        std::thread::sleep(Duration::from_millis(180));
    }
}

fn complete_pdf(target: &Path) -> std::io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(target)?;
    let mut head = [0; 5];
    f.read_exact(&mut head)?;
    f.seek(SeekFrom::End(-32))?;
    let mut end = [0; 32];
    f.read_exact(&mut end)?;
    Ok(&head == b"%PDF-" && end.windows(5).any(|s| s == b"%%EOF"))
}
