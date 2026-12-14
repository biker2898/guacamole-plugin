//! Shared files: each portal user has a folder on this server. Every RDP
//! session shows it in Windows as a redirected drive (like Guacamole's
//! WORKDRIVE), and the page lists it, uploads into it and downloads from it.
//!
//! Paths from the browser are resolved beneath the user's folder one name at a
//! time; `..`, names Windows cannot use and symbolic links are refused. The
//! RDP side is served by IronRDP's own Unix drive backend, which also refuses
//! links and never leaves the folder.
//!
//! As in Guacamole, a file Windows writes into the drive's `Download` folder
//! is downloaded by the browser once Windows closes it ([`DriveBackend`]).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::Rdpdr;
use ironrdp_rdpdr::backend::RdpdrBackend;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest, FileInformationClass,
    PrinterIoRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_svc::SvcMessage;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::info;

use crate::rdp::RdpEvent;

/// Name Windows shows for the drive ("WORKDRIVE on rust-portal").
pub const DRIVE_NAME: &str = "WORKDRIVE";
/// RDPDR device id of the drive (any nonzero id).
pub const DRIVE_DEVICE_ID: u32 = 1;
/// Folder of the drive whose files download to the browser by themselves
/// (Guacamole's name for it).
pub const DOWNLOAD_FOLDER: &str = "Download";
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

/// The user's folder, created if missing, with its Download folder.
pub fn user_dir(root: &Path, username: &str, user_id: i64) -> io::Result<PathBuf> {
    let dir = root.join(folder_name(username, user_id));
    std::fs::create_dir_all(&dir)?;
    // The user may have removed it or put a file of that name there.
    let _ = std::fs::create_dir(dir.join(DOWNLOAD_FOLDER));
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

// ---------- the drive as Windows sees it ----------

/// A drive path from Windows ("\\Download\\a.txt") as the page writes it
/// ("Download/a.txt").
fn drive_path(windows: &str) -> String {
    windows.split('\\').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/")
}

/// The path is a file somewhere in the Download folder.
pub fn in_download(path: &str) -> bool {
    path.split_once('/').is_some_and(|(top, rest)| top.eq_ignore_ascii_case(DOWNLOAD_FOLDER) && !rest.is_empty())
}

/// Reads an RDPDR I/O completion: (completion id, status, rest of the body).
fn completion(msg: &SvcMessage) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = msg.encode_unframed_pdu().ok()?;
    // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_IOCOMPLETION, then DeviceId,
    // CompletionId and IoStatus ([MS-RDPEFS] 2.2.1.5).
    if bytes.len() < 16 || bytes[..4] != [0x72, 0x44, 0x43, 0x49] {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    Some((u32_at(8), u32_at(12), bytes[16..].to_vec()))
}

/// The file id a successful create completion gives out.
fn created_file_id(msgs: &[SvcMessage], completion_id: u32) -> Option<u32> {
    msgs.iter().find_map(|m| match completion(m) {
        // FileId (4 bytes) and Information (1 byte).
        Some((id, 0, body)) if id == completion_id && body.len() == 5 => {
            Some(u32::from_le_bytes(body[..4].try_into().unwrap()))
        }
        _ => None,
    })
}

/// The request with this completion id succeeded.
fn succeeded(msgs: &[SvcMessage], completion_id: u32) -> bool {
    msgs.iter().any(|m| matches!(completion(m), Some((id, 0, _)) if id == completion_id))
}

#[derive(Debug)]
struct OpenFile {
    /// Path in the drive, as the page writes it.
    path: String,
    written: bool,
}

/// The user's folder as a Windows drive: IronRDP's Unix backend, which does
/// the file work, plus Guacamole's Download folder. Every file Windows opens
/// is followed by its path; when one that was written to is closed inside
/// Download, the viewer is told to download it.
#[derive(Debug)]
pub struct DriveBackend {
    inner: NixRdpdrBackend,
    root: PathBuf,
    open: HashMap<u32, OpenFile>,
    events: mpsc::UnboundedSender<RdpEvent>,
}

impl_as_any!(DriveBackend);

impl DriveBackend {
    pub fn new(root: PathBuf, events: mpsc::UnboundedSender<RdpEvent>) -> Self {
        let inner = NixRdpdrBackend::new(root.to_string_lossy().into_owned());
        Self { inner, root, open: HashMap::new(), events }
    }

    fn closed(&mut self, file: OpenFile) {
        if !file.written || !in_download(&file.path) {
            return;
        }
        // Gone if Windows deleted it on close.
        let is_file = std::fs::symlink_metadata(self.root.join(&file.path)).is_ok_and(|m| m.is_file());
        if is_file {
            info!(path = %file.path, "file saved to Download, sending it to the browser");
            let _ = self.events.send(RdpEvent::Download(file.path));
        }
    }
}

impl RdpdrBackend for DriveBackend {
    fn supports_drive_security(&self) -> bool {
        self.inner.supports_drive_security()
    }

    fn reset(&mut self) -> PduResult<()> {
        // The server forgets its handles; the inner backend closes them.
        self.open.clear();
        self.inner.reset()
    }

    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.restore_drive(device_id)
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.add_drive(device_id)
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.inner.remove_drive(device_id)
    }

    fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        self.inner.handle_server_device_announce_response(pdu)
    }

    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_scard_call(req, call)
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => {
                let path = drive_path(&create.path);
                let completion_id = create.device_io_request.completion_id;
                let msgs = self.inner.handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(create))?;
                if let Some(file_id) = created_file_id(&msgs, completion_id) {
                    self.open.insert(file_id, OpenFile { path, written: false });
                }
                Ok(msgs)
            }
            ServerDriveIoRequest::DeviceWriteRequest(write) => {
                if let Some(file) = self.open.get_mut(&write.device_io_request.file_id) {
                    file.written = true;
                }
                self.inner.handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(write))
            }
            ServerDriveIoRequest::DeviceCloseRequest(close) => {
                let file_id = close.device_io_request.file_id;
                let msgs = self.inner.handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(close))?;
                if let Some(file) = self.open.remove(&file_id) {
                    self.closed(file);
                }
                Ok(msgs)
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(set) => {
                let (file_id, completion_id) = (set.device_io_request.file_id, set.device_io_request.completion_id);
                let renamed = match &set.set_buffer {
                    FileInformationClass::Rename(info) => Some(drive_path(&info.file_name)),
                    _ => None,
                };
                let msgs = self.inner.handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(set))?;
                if let Some(to) = renamed
                    && succeeded(&msgs, completion_id)
                    && let Some(file) = self.open.get_mut(&file_id)
                {
                    file.path = to;
                }
                Ok(msgs)
            }
            other => self.inner.handle_drive_io_request(other),
        }
    }

    fn handle_drive_device_control(&mut self, req: DecodedDeviceControlRequest<AnyIoCtlCode>) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_device_control(req)
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.inner.poll_deferred_messages()
    }

    fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_user_logged_on(rdpdr)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_printer_io_request(req)
    }

    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_port_io_request(req)
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.reject_printer_write(req)
    }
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
    fn download_paths() {
        assert_eq!(drive_path("\\Download\\a b.txt"), "Download/a b.txt");
        assert!(in_download("Download/a.txt"));
        assert!(in_download("download/sub/a.txt"));
        assert!(!in_download("Download"));
        assert!(!in_download("Downloads/a.txt"));
        assert!(!in_download("a.txt"));
    }

    #[test]
    fn written_download_files_are_sent() {
        use ironrdp_rdpdr::pdu::efs::{
            CreateDisposition, CreateOptions, DesiredAccess, DeviceCloseRequest, DeviceCreateRequest,
            DeviceWriteRequest, FileAttributes, MajorFunction, MinorFunction, SharedAccess,
        };
        let base = std::env::temp_dir().join(format!("rp-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join(DOWNLOAD_FOLDER)).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut drive = DriveBackend::new(base.clone(), tx);

        let header = |file_id, completion_id, major_function| DeviceIoRequest {
            device_id: DRIVE_DEVICE_ID,
            file_id,
            completion_id,
            major_function,
            minor_function: MinorFunction::from(0),
        };
        // Creates `path`, writes to it if `data` is given, closes it.
        let mut save = |path: &str, data: Option<&[u8]>| {
            let create = DeviceCreateRequest {
                device_io_request: header(0, 1, MajorFunction::Create),
                desired_access: DesiredAccess::GENERIC_ALL,
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::empty(),
                create_disposition: CreateDisposition::FILE_OVERWRITE_IF,
                create_options: CreateOptions::empty(),
                path: path.to_owned(),
            };
            let msgs = drive.handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(create)).unwrap();
            let file_id = created_file_id(&msgs, 1).expect("file created");
            if let Some(data) = data {
                let write = DeviceWriteRequest {
                    device_io_request: header(file_id, 2, MajorFunction::Write),
                    offset: 0,
                    write_data: data.to_vec(),
                };
                drive.handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(write)).unwrap();
            }
            let close = DeviceCloseRequest { device_io_request: header(file_id, 3, MajorFunction::Close) };
            drive.handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(close)).unwrap();
        };

        save("\\Download\\report.txt", Some(b"hi"));
        save("\\elsewhere.txt", Some(b"hi"));
        save("\\Download\\untouched.txt", None);
        drop(save);
        assert!(matches!(rx.try_recv(), Ok(RdpEvent::Download(p)) if p == "Download/report.txt"));
        assert!(rx.try_recv().is_err(), "only files written inside Download are sent");
        assert_eq!(std::fs::read(base.join("Download/report.txt")).unwrap(), b"hi");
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
