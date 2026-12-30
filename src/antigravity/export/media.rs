use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Media {
    pub brain: PathBuf,
    pub folder: String,
    pub files: Vec<(String, Vec<u8>)>,
    pub missing: usize,
    hashes: HashMap<[u8; 32], usize>,
}

fn kind(data: &[u8]) -> Option<&'static str> {
    match data {
        b if b.starts_with(b"\x89PNG\r\n\x1a\n") => Some("png"),
        b if b.starts_with(&[255, 216, 255]) => Some("jpeg"),
        b if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") => Some("gif"),
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") => Some("webp"),
        b if b.starts_with(b"BM") => Some("bmp"),
        b if b.get(4..12) == Some(b"ftypavif") => Some("avif"),
        _ => None,
    }
}
fn decode(raw: &str) -> Option<String> {
    let mut bytes = raw.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            b
        });
    }
    String::from_utf8(out).ok()
}
fn image_path(p: &Path) -> bool {
    p.extension().is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().to_str(),
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif")
        )
    })
}
impl Media {
    pub fn new(brain: PathBuf, inline: bool) -> Self {
        Self {
            brain,
            folder: if inline {
                String::new()
            } else {
                format!("images-{:016x}", rand::random::<u64>())
            },
            ..Self::default()
        }
    }
    pub fn add(&mut self, bytes: &[u8]) -> Option<usize> {
        let ext = kind(bytes)?;
        let hash = Sha256::digest(bytes).into();
        let index = self.files.len();
        Some(*self.hashes.entry(hash).or_insert_with(|| {
            self.files
                .push((format!("image-{:04}.{ext}", index + 1), bytes.to_owned()));
            index
        }))
    }
    // Only read this chat's media. Never fetch a URL or follow a pasted
    // absolute path to an unrelated local file or network share.
    pub fn local(&mut self, link: &str) -> Option<usize> {
        if link.starts_with("data:image/") {
            let (head, data) = link.split_once(',')?;
            return head
                .ends_with(";base64")
                .then(|| self.add(&STANDARD.decode(data).ok()?))?;
        }
        let raw = link.strip_prefix("file:///").unwrap_or(link);
        let name = decode(raw).unwrap_or_else(|| raw.to_owned());
        let path = Path::new(&name);
        if !image_path(path) || name.starts_with(['\\', '/']) || name.contains("://") {
            return None;
        }
        let base = self.brain.canonicalize().ok()?;
        let path = if path.is_absolute() {
            path.strip_prefix(&self.brain).ok()?
        } else {
            path
        };
        if path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            return None;
        }
        let file = base.join(path).canonicalize().ok()?;
        if !file.starts_with(&base) || !file.is_file() {
            return None;
        }
        self.add(&fs::read(file).ok()?)
    }
    pub fn markup(&mut self, image: Option<usize>, alt: &str) -> String {
        let alt = alt.replace(['[', ']', '\r', '\n', '\\'], " ");
        let Some(i) = image else {
            self.missing += 1;
            return format!("**[Image unavailable / 图片不可用 · {alt}]**");
        };
        let (filename, data) = &self.files[i];
        if self.folder.is_empty() {
            let ext = filename.rsplit_once('.').unwrap().1;
            format!(
                "![{alt}](data:image/{ext};base64,{})",
                STANDARD.encode(data)
            )
        } else {
            format!("![{alt}]({}/{filename})", self.folder)
        }
    }
    pub fn rewrite(&mut self, body: &str) -> String {
        let mut out = String::new();
        let mut last = 0;
        for (event, span) in parser(body).into_offset_iter() {
            if span.start < last {
                continue;
            }
            if let Event::Start(Tag::Image { dest_url, .. }) = event {
                out.push_str(&body[last..span.start]);
                let alt = body[span.clone()]
                    .strip_prefix("![")
                    .and_then(|s| s.split_once(']'))
                    .map_or("Image", |pair| pair.0);
                let img = self.local(&dest_url);
                out.push_str(&self.markup(img, alt));
                last = span.end;
            }
        }
        out.push_str(&body[last..]);
        out
    }
    pub fn unplaced(&mut self) -> Vec<String> {
        let mut paths = vec![];
        for dir in [self.brain.clone(), self.brain.join(".user_uploaded")] {
            if let Ok(entries) = fs::read_dir(dir) {
                paths.extend(
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| image_path(p)),
                );
            }
        }
        paths.sort();
        paths
            .into_iter()
            .filter_map(|path| {
                let old = self.files.len();
                let index = self.local(path.to_str()?);
                if index.is_some() && self.files.len() == old {
                    return None;
                }
                Some(self.markup(index, "Attachment"))
            })
            .collect()
    }
}
