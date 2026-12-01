//! Shared files: each portal user has a folder on this server. Every RDP
//! session shows it in Windows as a redirected drive (like Guacamole's
//! WORKDRIVE), and the page lists it, uploads into it and downloads from it.
//!
//! Paths from the browser are resolved beneath the user's folder one name at a
//! time; `..`, names Windows cannot use and symbolic links are refused. The
//! RDP side is served by IronRDP's own Unix drive backend, which also refuses
//! links and never leaves the folder.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Name Windows shows for the drive ("WORKDRIVE on rust-portal").
pub const DRIVE_NAME: &str = "WORKDRIVE";
/// RDPDR device id of the drive (any nonzero id).
pub const DRIVE_DEVICE_ID: u32 = 1;
/// Uploads in progress live here, under the drive root, so Windows never sees
/// half-written files. User folders cannot start with a dot, so no clash.
const UPLOADS: &str = ".uploads";
/// Unfinished uploads older than this are removed.
const STALE_UPLOAD: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug)]
pub enum FsError {
    BadPath,
    NotFound,
    Io(io::Error),
}

impl From<io::Error> for FsError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound { Self::NotFound } else { Self::Io(e) }
    }
}

/// The user's folder name: the username when it is a plain file name (as
/// Guacamole's /drive/${GUAC_USERNAME} was), otherwise one built from the id.
pub fn folder_name(username: &str, user_id: i64) -> String {
    let plain = !username.is_empty()
        && username.len() <= 64
        && !username.starts_with('.')
        && username.chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c));
    if plain { username.to_owned() } else { format!("#{user_id}") }
}

/// The user's folder, created if missing.
pub fn user_dir(root: &Path, username: &str, user_id: i64) -> io::Result<PathBuf> {
    let dir = root.join(folder_name(username, user_id));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// A file or folder name Windows can show and open.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
}

/// `rel` ("a/b", slashes at either end ignored) beneath `base`. Every name on
/// the way must exist and none may be a symbolic link.
pub fn resolve(base: &Path, rel: &str) -> Result<PathBuf, FsError> {
    let mut path = base.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        if !valid_name(part) {
            return Err(FsError::BadPath);
        }
        path.push(part);
        if std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
            return Err(FsError::BadPath);
        }
    }
    Ok(path)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub modified: i64,
}

/// Folders first, then files, each by name ignoring case. Links and special
/// files are left out.
pub fn list(dir: &Path) -> Result<Vec<Entry>, FsError> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(FsError::NotFound);
    }
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let Ok(meta) = item.metadata() else { continue };
        let kind = meta.file_type();
        if !(kind.is_dir() || kind.is_file()) {
            continue;
        }
        let Ok(name) = item.file_name().into_string() else { continue };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        entries.push(Entry { name, dir: kind.is_dir(), size: if kind.is_dir() { 0 } else { meta.len() }, modified });
    }
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries)
}

/// Where one upload collects its chunks until it is complete. `id` comes from
/// the browser: 16 to 64 hex digits.
pub fn upload_temp(root: &Path, folder: &str, id: &str) -> Result<PathBuf, FsError> {
    if !(16..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(FsError::BadPath);
    }
    let dir = root.join(UPLOADS);
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{folder}-{id}")))
}

/// Removes uploads nobody finished.
pub fn clean_stale_uploads(root: &Path) {
    let Ok(items) = std::fs::read_dir(root.join(UPLOADS)) else { return };
    let now = SystemTime::now();
    for item in items.flatten() {
        let old = item
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).unwrap_or_default() > STALE_UPLOAD);
        if old {
            let _ = std::fs::remove_file(item.path());
        }
    }
}

/// `attachment` header value that keeps any file name intact (RFC 6266/5987).
pub fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' { c } else { '_' })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(folder_name("biker", 1), "biker");
        assert_eq!(folder_name("../etc", 2), "#2");
        assert_eq!(folder_name(".hidden", 3), "#3");
        assert_eq!(folder_name("a b", 4), "#4");
        for bad in ["", ".", "..", "a/b", "a\\b", "x:", "end.", "end ", "nul\0"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name("Report 2026 (final).xlsx"));
        assert!(valid_name("ملف.txt"));
    }

    #[test]
    fn resolve_stays_inside() {
        let base = std::env::temp_dir().join(format!("rp-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/a.txt"), b"hi").unwrap();
        std::os::unix::fs::symlink("/etc", base.join("link")).unwrap();

        assert_eq!(resolve(&base, "").unwrap(), base);
        assert_eq!(resolve(&base, "/sub/a.txt").unwrap(), base.join("sub/a.txt"));
        assert!(matches!(resolve(&base, "sub/../../x"), Err(FsError::BadPath)));
        assert!(matches!(resolve(&base, "link"), Err(FsError::BadPath)));
        assert!(matches!(resolve(&base, "link/passwd"), Err(FsError::BadPath)));
        assert!(matches!(resolve(&base, "nope"), Err(FsError::NotFound)));

        let names: Vec<_> = list(&base).unwrap().into_iter().map(|e| (e.name, e.dir)).collect();
        assert_eq!(names, [("sub".to_owned(), true)], "the link is not listed");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn disposition() {
        assert_eq!(
            content_disposition("a \"b\".txt"),
            "attachment; filename=\"a _b_.txt\"; filename*=UTF-8''a%20%22b%22.txt"
        );
    }
}
