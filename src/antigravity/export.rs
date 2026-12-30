//! Local single-chat exports. All database reads, media and printing happen on demand.
mod history;
mod media;
mod render;
mod windows_export;
use anyhow::{ensure, Context, Result};
use media::Media;
use pulldown_cmark::{Event, Options, Parser, Tag};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Pdf,
    Markdown,
    Text,
    Html,
}
impl Format {
    fn extension(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Markdown => "md",
            Self::Text => "txt",
            Self::Html => "html",
        }
    }
}
fn parser(md: &str) -> Parser<'_> {
    Parser::new_ext(
        md,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    )
}
#[derive(Default)]
struct Message {
    user: bool,
    body: String,
    images: Vec<String>,
    time: String,
    model: String,
}
struct Chat {
    messages: Vec<Message>,
    media: Media,
    extra: Vec<String>,
    legacy: bool,
}
fn read(root: &Path, key: &str, inline: bool) -> Result<Chat> {
    let id = super::id(key).context("Invalid Antigravity ID")?;
    let mut media = Media::new(root.join("brain").join(id), inline);
    let (history, legacy) = history::load(root, id, &mut media)?;
    let mut messages = Vec::with_capacity(history.len());
    for mut msg in history.into_values() {
        msg.body = media.rewrite(&msg.body);
        messages.push(msg);
    }
    let extra = media.unplaced();
    // Inline documents already contain the encoded originals. Release binary
    // copies before rendering another representation of a long chat.
    if inline {
        for (_, data) in &mut media.files {
            *data = Vec::new();
        }
    }
    Ok(Chat {
        messages,
        media,
        extra,
        legacy,
    })
}
fn root() -> Result<PathBuf> {
    let index = super::database_path().context("Missing Antigravity directory")?;
    Ok(index.parent().unwrap().to_owned())
}
pub(crate) fn markdown(key: &str, title: &str) -> Result<String> {
    let chat = read(&root()?, key, true)?;
    Ok(render::document(
        title,
        &chat,
        Format::Markdown,
        crate::locale::chinese(),
    ))
}
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        for _ in 0..6 {
            if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
}
fn protect_source(root: &Path, path: &Path) -> Result<()> {
    let base = root.canonicalize()?;
    let parent = path
        .parent()
        .context("No destination folder")?
        .canonicalize()?;
    let inside = |p: &Path| {
        PathBuf::from(p.to_string_lossy().to_lowercase())
            .starts_with(base.to_string_lossy().to_lowercase())
    };
    let warning =
        "Choose a folder outside Antigravity data / 请选择 Antigravity 数据目录以外的位置";
    ensure!(!inside(&parent), warning);
    ensure!(
        path.file_name()
            .is_some_and(|v| !v.to_string_lossy().contains(':')),
        warning
    );
    if path.try_exists()? {
        ensure!(
            !inside(&path.canonicalize()?) && !path.is_symlink() && path.is_file(),
            warning
        );
        windows_export::check_links(path)?;
    }
    Ok(())
}
fn save(
    chat: &Chat,
    title: &str,
    format: Format,
    path: &Path,
    runtime: &Path,
    zh: bool,
) -> Result<()> {
    let parent = path.parent().context("No destination folder")?;
    ensure!(parent.is_dir() && path.is_absolute(), "Invalid destination");
    let root = chat
        .media
        .brain
        .parent()
        .and_then(Path::parent)
        .context("Unknown source directory")?;
    protect_source(root, path)?;
    let stage = runtime.join(format!("export-{:016x}", rand::random::<u64>()));
    protect_source(root, &stage)?;
    fs::create_dir(&stage)?;
    let scratch = Scratch(stage);
    let source = scratch.0.join("conversation.html");
    fs::write(&source, render::document(title, chat, format, zh))?;
    let file = if format == Format::Pdf {
        windows_export::print(&scratch.0, &source)?
    } else {
        source
    };
    // The export's own media directory is never shared with a previous save.
    let assets = parent.join(&chat.media.folder);
    let with_files = !chat.media.folder.is_empty() && !chat.media.files.is_empty();
    if with_files {
        fs::create_dir(&assets)?;
    }
    let result = (|| -> Result<()> {
        if with_files {
            for (name, bytes) in &chat.media.files {
                fs::File::create_new(assets.join(name))?.write_all(bytes)?;
            }
        }
        windows_export::publish(&file, path)
    })();
    if with_files && result.is_err() {
        for (name, _) in &chat.media.files {
            let _ = fs::remove_file(assets.join(name));
        }
        let _ = fs::remove_dir(assets);
    }
    result
}
pub(crate) fn choose_and_save(
    key: &str,
    title: &str,
    runtime: &Path,
    zh: bool,
) -> Result<Option<String>> {
    let Some((path, format)) = windows_export::choose(title, zh)? else {
        return Ok(None);
    };
    protect_source(&root()?, &path)?;
    let chat = read(&root()?, key, matches!(format, Format::Html | Format::Pdf))?;
    save(&chat, title, format, &path, runtime, zh)?;
    let n = chat.messages.len();
    let count = chat.media.files.len();
    let mut msg = if zh {
        format!("{n} 条消息 · {count} 张图片")
    } else {
        format!("{n} messages · {count} images")
    };
    if chat.media.missing > 0 {
        msg.push_str(&format!(
            " · {} {}",
            chat.media.missing,
            if zh {
                "处缺图"
            } else {
                "images unavailable"
            }
        ));
    }
    if chat.legacy {
        msg.push_str(if zh {
            " · 旧索引，可能不完整"
        } else {
            " · Legacy index, may be incomplete"
        });
    }
    Ok(Some(format!("{msg}\n{}", path.display())))
}
