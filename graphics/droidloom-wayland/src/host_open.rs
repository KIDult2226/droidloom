//! Opens files shared from Android with the host's MIME associations.
//!
//! The Android "Host application" chooser entry spools the selected document
//! into the shared Download folder as a data file plus a small JSON marker.
//! A host inotify watcher copies the document to a private runtime file and
//! sends its path to the Wayland loop, which mints an activation token from
//! the recent click and asks xdg-desktop-portal (falling back to xdg-open) to
//! open it with the host's xdg-mime/desktop handlers.

use futures_lite::future;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env,
    ffi::CString,
    fs, io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::PermissionsExt,
            net::UnixDatagram,
        },
    },
    path::{Component, Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use zbus::{
    Connection,
    zvariant::{Fd, OwnedObjectPath, Value},
};

const MARKER_PREFIX: &str = "droidloom-host-open-";
const MAX_MARKER_BYTES: u64 = 64 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub path: String,
    pub name: String,
    pub mime: String,
}

pub struct HostOpen {
    received: UnixDatagram,
    /// Keeps the paired datagram endpoint alive when no watcher is running.
    _send: UnixDatagram,
}

impl HostOpen {
    pub fn start() -> io::Result<Self> {
        let (received, send) = UnixDatagram::pair()?;
        received.set_nonblocking(true)?;
        let Some(download) = shared_download_dir() else {
            eprintln!("Droidloom host-open: shared Download directory unavailable");
            return Ok(Self {
                received,
                _send: send,
            });
        };
        let runtime = runtime_root();
        let watch_send = send.try_clone()?;
        std::thread::Builder::new()
            .name("droidloom-host-open".into())
            .spawn(move || {
                droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
                watch_download_dir(download, runtime, watch_send);
            })?;
        Ok(Self {
            received,
            _send: send,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.received.as_raw_fd()
    }

    pub fn next(&self) -> Option<Request> {
        let mut buffer = [0_u8; MAX_REQUEST_BYTES];
        let length = self.received.recv(&mut buffer).ok()?;
        serde_json::from_slice(buffer.get(..length)?).ok()
    }
}

#[derive(Deserialize)]
struct Marker {
    version: u32,
    file: String,
    name: String,
    #[serde(default)]
    mime: String,
}

fn watch_download_dir(download: PathBuf, runtime: PathBuf, send: UnixDatagram) {
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        eprintln!(
            "Droidloom host-open: inotify_init1 failed: {}",
            io::Error::last_os_error()
        );
        return;
    }
    let Ok(path) = CString::new(download.as_os_str().as_bytes()) else {
        unsafe { libc::close(fd) };
        return;
    };
    let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;
    let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
    if watch < 0 {
        eprintln!(
            "Droidloom host-open: cannot watch {}: {}",
            download.display(),
            io::Error::last_os_error()
        );
        unsafe { libc::close(fd) };
        return;
    }
    scan_directory(&download, &runtime, &send);
    let mut buffer = [0_u8; 4096];
    loop {
        let count = unsafe {
            libc::read(
                fd,
                buffer.as_mut_ptr().cast::<libc::c_void>(),
                buffer.len(),
            )
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("Droidloom host-open: watch read failed: {error}");
            break;
        }
        if count == 0 {
            break;
        }
        scan_directory(&download, &runtime, &send);
    }
    unsafe { libc::close(fd) };
}

fn scan_directory(download: &Path, runtime: &Path, send: &UnixDatagram) {
    let Ok(entries) = fs::read_dir(download) else {
        return;
    };
    let mut markers: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok().map(|name| (name, entry)))
        .filter(|(name, _)| name.starts_with(MARKER_PREFIX) && name.ends_with(".json"))
        .map(|(name, entry)| {
            let _ = name;
            entry.path()
        })
        .collect();
    markers.sort();
    for marker in markers {
        match process_marker(download, runtime, &marker) {
            Ok(Some(request)) => {
                if let Ok(bytes) = serde_json::to_vec(&request) {
                    let _ = send.send(&bytes);
                }
            }
            Ok(None) => {}
            Err(error) => {
                // A marker may be observed before the Android writer finishes;
                // a later close-write event retries malformed/partial files.
                eprintln!(
                    "Droidloom host-open: deferred {}: {error}",
                    marker.display()
                );
            }
        }
    }
}

fn process_marker(download: &Path, runtime: &Path, marker: &Path) -> Result<Option<Request>, String> {
    let metadata = fs::symlink_metadata(marker).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_MARKER_BYTES || !metadata.file_type().is_file() {
        return Err("invalid marker file".into());
    }
    let bytes = fs::read(marker).map_err(|error| error.to_string())?;
    let marker_data: Marker = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if marker_data.version != 1
        || marker_data.name.is_empty()
        || marker_data.name.len() > 1024
        || marker_data.mime.len() > 256
        || !plain_component(&marker_data.file)
        || !marker_data.file.starts_with(MARKER_PREFIX)
    {
        return Err("unsupported marker".into());
    }
    let source = download.join(&marker_data.file);
    let metadata = fs::symlink_metadata(&source).map_err(|error| error.to_string())?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err("invalid spooled file".into());
    }

    let marker_name = marker
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let id: String = marker_name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(64)
        .collect();
    let unique = format!(
        "{}-{}",
        if id.is_empty() { "file" } else { &id },
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    );
    let open_root = runtime.join("open-with");
    fs::create_dir_all(&open_root).map_err(|error| error.to_string())?;
    let _ = fs::set_permissions(&open_root, fs::Permissions::from_mode(0o700));
    let directory = open_root.join(unique);
    fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    let name = sanitize_name(&marker_data.name, &marker_data.mime);
    let destination = directory.join(&name);
    if let Err(error) = fs::copy(&source, &destination) {
        let _ = fs::remove_dir_all(&directory);
        return Err(error.to_string());
    }
    let _ = fs::set_permissions(&destination, fs::Permissions::from_mode(0o600));
    let _ = fs::remove_file(marker);
    let _ = fs::remove_file(&source);
    Ok(Some(Request {
        path: destination.to_string_lossy().into_owned(),
        name,
        mime: marker_data.mime,
    }))
}

fn plain_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn sanitize_name(raw: &str, mime: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|character| {
            if character == '/' || character == '\\' || character == '\0' || character.is_control()
            {
                '_'
            } else {
                character
            }
        })
        .collect();
    let trimmed = clean.trim().trim_start_matches('.');
    let mut name = String::new();
    let mut bytes = 0_usize;
    for character in trimmed.chars() {
        let length = character.len_utf8();
        if bytes + length > 180 {
            break;
        }
        name.push(character);
        bytes += length;
    }
    if name.is_empty() || name == "." || name == ".." {
        name = "shared-file".into();
    }
    if !name.contains('.') {
        if let Some(extension) = mime_extension(mime) {
            name.push_str(extension);
        }
    }
    name
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    Some(match mime.as_str() {
        "text/plain" => ".txt",
        "text/csv" => ".csv",
        "text/html" => ".html",
        "application/json" => ".json",
        "application/pdf" => ".pdf",
        "application/rtf" => ".rtf",
        "application/zip" => ".zip",
        "application/msword" => ".doc",
        "application/vnd.ms-excel" => ".xls",
        "application/vnd.ms-powerpoint" => ".ppt",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => return None,
    })
}

fn shared_download_dir() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from).filter(|path| path.is_absolute())?;
    let configured = env::var_os("XDG_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| user_dirs_download(&home));
    let directory = configured.unwrap_or_else(|| home.join("Downloads"));
    directory.is_dir().then_some(directory)
}

fn user_dirs_download(home: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(home.join(".config/user-dirs.dirs")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let expanded = if let Some(rest) = value.strip_prefix("$HOME") {
            home.join(rest.trim_start_matches('/'))
        } else if value.starts_with('/') {
            PathBuf::from(value)
        } else {
            return None;
        };
        if !expanded.is_absolute() {
            return None;
        }
        let mut path = PathBuf::from("/");
        for component in expanded.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(part) => path.push(part),
                _ => return None,
            }
        }
        if path.parent().is_some() {
            return Some(path);
        }
    }
    None
}

fn runtime_root() -> PathBuf {
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if runtime.is_absolute() {
            return runtime;
        }
    }
    env::temp_dir()
}

pub fn open(request: Request, token: Option<String>) {
    let spawned = std::thread::Builder::new()
        .name("droidloom-host-open-launch".into())
        .spawn(move || {
            droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
            if let Err(error) = future::block_on(open_portal(&request.path, token.as_deref())) {
                eprintln!(
                    "Droidloom could not open {} via the host portal: {error}; trying xdg-open",
                    request.name
                );
                let mut command = Command::new("xdg-open");
                command.arg(&request.path);
                if let Some(token) = token.as_deref() {
                    command.env("XDG_ACTIVATION_TOKEN", token);
                }
                if let Err(error) = command.status() {
                    eprintln!("Droidloom could not open {} with xdg-open: {error}", request.name);
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("Droidloom could not open host file: {error}");
    }
}

async fn open_portal(path: &str, token: Option<&str>) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|error| error.to_string())?;
    let owned: std::os::fd::OwnedFd = file.into();
    let fd = Fd::from(owned);
    let bus = Connection::session().await.map_err(|error| error.to_string())?;
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("ask", Value::from(true));
    options.insert("writable", Value::from(false));
    if let Some(token) = token {
        options.insert("activation_token", Value::from(token));
    }
    let _: OwnedObjectPath = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.OpenURI"),
            "OpenFile",
            &("", fd, options),
        )
        .await
        .map_err(|error| error.to_string())?
        .body()
        .deserialize()
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_dirs_resolves_localized_download() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("user-dirs.dirs"),
            "XDG_DESKTOP_DIR=\"$HOME/桌面\"\nXDG_DOWNLOAD_DIR=\"$HOME/下载\"\n",
        )
        .unwrap();
        assert_eq!(
            user_dirs_download(home.path()),
            Some(home.path().join("下载"))
        );
    }

    #[test]
    fn sanitize_name_removes_separators_and_adds_mime_extension() {
        assert_eq!(
            sanitize_name("../../etc/passwd", "text/plain"),
            "_.._etc_passwd"
        );
        assert_eq!(sanitize_name("..", "text/plain"), "shared-file.txt");
        assert_eq!(
            sanitize_name("报告", "application/pdf"),
            "报告.pdf"
        );
    }

    #[test]
    fn marker_spools_file_to_runtime_and_removes_download_copies() {
        let download = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let data_name = "droidloom-host-open-abc.pptx";
        let marker_name = "droidloom-host-open-abc.json";
        fs::write(download.path().join(data_name), b"slides").unwrap();
        fs::write(
            download.path().join(marker_name),
            r#"{"version":1,"file":"droidloom-host-open-abc.pptx","name":"季度汇报.pptx","mime":"application/vnd.openxmlformats-officedocument.presentationml.presentation"}"#,
        )
        .unwrap();
        let request = process_marker(
            download.path(),
            runtime.path(),
            &download.path().join(marker_name),
        )
        .unwrap()
        .unwrap();
        assert_eq!(request.name, "季度汇报.pptx");
        assert_eq!(fs::read(&request.path).unwrap(), b"slides");
        assert!(!download.path().join(data_name).exists());
        assert!(!download.path().join(marker_name).exists());
    }

    #[test]
    fn marker_rejects_path_traversal() {
        let download = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let marker = download.path().join("droidloom-host-open-bad.json");
        fs::write(
            &marker,
            r#"{"version":1,"file":"../secret","name":"x","mime":"text/plain"}"#,
        )
        .unwrap();
        assert!(process_marker(download.path(), runtime.path(), &marker).is_err());
    }

    #[test]
    fn mime_extension_matches_office_formats() {
        assert_eq!(
            mime_extension("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
            Some(".pptx")
        );
        assert_eq!(mime_extension("text/plain; charset=utf-8"), Some(".txt"));
        assert_eq!(mime_extension("application/octet-stream"), None);
    }
}
