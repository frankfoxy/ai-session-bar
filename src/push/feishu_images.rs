use crate::{data::Store, Paths};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf, Prefix},
};

const MAX_BYTES: u64 = 10 * 1024 * 1024;

pub(super) struct LocalImages {
    cwd: Option<PathBuf>,
    scopes: Vec<PathBuf>,
    runtime: Option<PathBuf>,
    visited: HashSet<PathBuf>,
}

pub(super) struct ImageFile {
    pub bytes: Vec<u8>,
    pub extension: &'static str,
    pub mime: &'static str,
}

impl LocalImages {
    pub fn new(paths: &Paths, chat: &str) -> Self {
        let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let cwd = if let Some(id) = crate::antigravity::id(chat) {
            crate::antigravity::reply_directory(id)
        } else if let Some(id) = crate::claude::id(chat) {
            crate::claude::reply_directory(id)
        } else {
            Store::new(paths).directory(chat).ok()
        };
        let cwd = cwd
            .as_deref()
            .and_then(local_target)
            .and_then(|path| directory(&path))
            .filter(|path| {
                path.parent().is_some()
                    && profile.as_deref().and_then(directory).as_ref() != Some(path)
            });
        let mut scopes = cwd.clone().into_iter().collect::<Vec<_>>();
        if super::feishu_reply::is_thread(chat) {
            scopes.extend(
                ["attachments", "generated_images"]
                    .into_iter()
                    .filter_map(|root| directory(&paths.home.join(root).join(chat))),
            );
        } else if let (Some(id), Some(profile)) = (crate::antigravity::id(chat), profile) {
            scopes.extend(directory(
                &profile.join(".gemini/antigravity/brain").join(id),
            ));
        }
        Self {
            cwd,
            scopes,
            runtime: directory(&paths.runtime),
            visited: HashSet::new(),
        }
    }

    fn path(&self, target: &str) -> Option<PathBuf> {
        let mut path = local_target(target)?;
        if path.is_relative() {
            path = self.cwd.as_ref()?.join(path);
        }
        let path = fs::canonicalize(path).ok()?;
        if !disk_path(&path) {
            return None;
        }
        let in_session = self.scopes.iter().any(|root| path.starts_with(root));
        let inbound = self
            .runtime
            .as_ref()
            .and_then(|root| path.strip_prefix(root).ok())
            .is_some_and(feishu_reply_image);
        (in_session || inbound).then_some(path)
    }

    pub fn read(&mut self, target: &str) -> Option<ImageFile> {
        let path = self.path(target)?;
        if self.visited.contains(&path) {
            return None;
        }
        let metadata = fs::metadata(&path).ok()?;
        if !metadata.is_file() || !(1..=MAX_BYTES).contains(&metadata.len()) {
            return None;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        fs::File::open(&path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let (extension, mime) = match image::guess_format(&bytes).ok()? {
            image::ImageFormat::Png => ("png", "image/png"),
            image::ImageFormat::Jpeg => ("jpg", "image/jpeg"),
            image::ImageFormat::WebP => ("webp", "image/webp"),
            image::ImageFormat::Gif => ("gif", "image/gif"),
            image::ImageFormat::Bmp => ("bmp", "image/bmp"),
            _ => return None,
        };
        self.visited.insert(path);
        Some(ImageFile {
            bytes,
            extension,
            mime,
        })
    }
}

fn directory(path: &Path) -> Option<PathBuf> {
    let path = fs::canonicalize(path).ok()?;
    (disk_path(&path) && path.is_dir()).then_some(path)
}

fn disk_path(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && path.is_absolute()
}

fn local_target(target: &str) -> Option<PathBuf> {
    let target = target
        .strip_prefix('<')
        .and_then(|path| path.strip_suffix('>'))
        .unwrap_or(target);
    let file_uri = target.starts_with("file:///");
    let target = target.strip_prefix("file:///").unwrap_or(target);
    let target = target.strip_prefix(r"\\?\").unwrap_or(target);
    let mut bytes = target.bytes();
    let mut decoded = Vec::with_capacity(target.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hex = |byte: u8| (byte as char).to_digit(16).map(|value| value as u8);
            if let (Some(hi), Some(lo)) = (
                bytes.clone().next().and_then(hex),
                bytes.clone().nth(1).and_then(hex),
            ) {
                decoded.push(hi * 16 + lo);
                bytes.nth(1);
                continue;
            }
        }
        decoded.push(byte);
    }
    let decoded = String::from_utf8(decoded).ok()?;
    if decoded.is_empty()
        || decoded
            .chars()
            .any(|ch| ch.is_control() || "<>\"|*?".contains(ch))
    {
        return None;
    }
    let path = PathBuf::from(decoded);
    if (!disk_path(&path) && (file_uri || path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))))
        || path.components().any(|piece| {
        matches!(piece, Component::Normal(name) if name.to_string_lossy().contains(':'))
    }) {
        return None;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_workspace_and_reply_images_without_escaping_their_roots() -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("feishu-image-scope-{:x}", rand::random::<u64>()));
        let project = root.join("project");
        let runtime = root.join("runtime");
        let received = runtime.join("feishu-images-1f87a574c465e14c");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&received)?;
        for file in [
            project.join("scope chart.jpg"),
            received.join("Feishu-image-1.jpg"),
            root.join("private.jpg"),
        ] {
            fs::write(file, [])?;
        }
        let cwd = directory(&project).unwrap();
        let files = LocalImages {
            cwd: Some(cwd.clone()),
            scopes: vec![cwd],
            runtime: directory(&runtime),
            visited: HashSet::new(),
        };
        assert_eq!(
            files.path("scope%20chart.jpg"),
            Some(project.join("scope chart.jpg").canonicalize()?)
        );
        assert_eq!(
            files.path(&format!(
                "<{}>",
                received.join("Feishu-image-1.jpg").display()
            )),
            Some(received.join("Feishu-image-1.jpg").canonicalize()?)
        );
        assert!(files.path("../private.jpg").is_none());
        assert!(local_target("//server/share/pic.png").is_none());
        assert!(local_target("file:///project/pic.png").is_none());
        assert!(local_target("scope.jpg:secret.jpg").is_none());
        Ok(())
    }
}

fn feishu_reply_image(relative: &Path) -> bool {
    let mut parts = relative.components();
    let Some(Component::Normal(folder)) = parts.next() else {
        return false;
    };
    let Some(Component::Normal(file)) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && folder
            .to_str()
            .and_then(|folder| folder.strip_prefix("feishu-images-"))
            .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && file
            .to_str()
            .is_some_and(|name| name.starts_with("Feishu-image-"))
}
