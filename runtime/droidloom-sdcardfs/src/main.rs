//! Read-write host view of an Android cell's shared storage (`/sdcard`).
//!
//! Android writes `/storage/emulated/0` through a FUSE daemon running as the
//! MediaProvider UID, while `Android/data` and `Android/obb` are direct ext4
//! mounts owned by individual application UIDs. The host user cannot reach the
//! backing directory and cannot write files that Android will accept.
//!
//! This program exposes the backing tree through its own FUSE mount. It shows
//! every entry as owned by the host user and creates files with the ownership
//! rules Android expects: regular shared-storage files belong to the cell's
//! MediaProvider UID, and files below `Android/data/<package>` or
//! `Android/obb/<package>` belong to that package's UID. Host folders shared by
//! Droidloom (`Download`, `Pictures`, ...) stay host-owned and are exposed as
//! symlinks to the host directory, matching Android's overlaid view.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use droidloom_task_control::framework as framework_wire;
use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, Mode, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    ReplyXattr, Request, Session, SessionACL, SetAttr, TimeOrNow, WriteFlags,
};

const TTL: Duration = Duration::from_secs(1);
const ANDROID_ROOT: &str = "/storage/emulated/0";
const MAX_SCAN_BATCH: usize = 256;
const MAX_SCAN_PENDING: usize = 4096;
const SCAN_QUIET: Duration = Duration::from_millis(250);
const SCAN_MAX_DELAY: Duration = Duration::from_secs(2);
const SCAN_RETRY: Duration = Duration::from_secs(1);

struct ScanPending {
    paths: BTreeSet<String>,
    first: Option<Instant>,
    last: Instant,
}

/// Coalesces host-originated changes and asks Android's framework to scan each
/// path through `MediaProvider`. The FUSE layer bypasses MediaProvider's own
/// watcher, so without this gallery/media indexes never learn about new files.
struct ScanQueue {
    pending: Mutex<ScanPending>,
    wake: Condvar,
}

impl ScanQueue {
    fn start(host_uid: u32) -> Arc<Self> {
        let queue = Arc::new(Self {
            pending: Mutex::new(ScanPending {
                paths: BTreeSet::new(),
                first: None,
                last: Instant::now(),
            }),
            wake: Condvar::new(),
        });
        let worker = Arc::clone(&queue);
        let _ = thread::Builder::new()
            .name("sdcard-scan".into())
            .spawn(move || worker.run(host_uid));
        queue
    }

    fn queue(&self, rel: &Path) {
        let Some(path) = android_scan_path(rel) else {
            return;
        };
        let now = Instant::now();
        let mut pending = self.pending.lock().expect("scan queue poisoned");
        if pending.paths.len() >= MAX_SCAN_PENDING {
            return;
        }
        pending.paths.insert(path);
        pending.first.get_or_insert(now);
        pending.last = now;
        self.wake.notify_one();
    }

    fn run(self: Arc<Self>, host_uid: u32) {
        let mut init_pid = None;
        let mut last_log: Option<Instant> = None;
        loop {
            let batch = {
                let mut pending = self.pending.lock().expect("scan queue poisoned");
                loop {
                    if pending.paths.is_empty() {
                        pending = self.wake.wait(pending).expect("scan queue poisoned");
                        continue;
                    }
                    let now = Instant::now();
                    let first = pending.first.unwrap_or(now);
                    let due = (pending.last + SCAN_QUIET).min(first + SCAN_MAX_DELAY);
                    if now >= due {
                        break;
                    }
                    let (next, _) = self
                        .wake
                        .wait_timeout(pending, due.saturating_duration_since(now))
                        .expect("scan queue poisoned");
                    pending = next;
                }
                let mut batch = Vec::with_capacity(MAX_SCAN_BATCH);
                while batch.len() < MAX_SCAN_BATCH {
                    let Some(path) = pending.paths.pop_first() else {
                        break;
                    };
                    batch.push(path);
                }
                if pending.paths.is_empty() {
                    pending.first = None;
                } else {
                    let now = Instant::now();
                    pending.first = Some(now);
                    pending.last = now;
                }
                batch
            };
            loop {
                match send_scan_batch(&mut init_pid, host_uid, &batch) {
                    Ok(()) => break,
                    Err(error) => {
                        init_pid = None;
                        if last_log.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
                            eprintln!("droidloom-sdcardfs: media scan deferred: {error}");
                            last_log = Some(Instant::now());
                        }
                        thread::sleep(SCAN_RETRY);
                    }
                }
            }
        }
    }
}

fn android_scan_path(rel: &Path) -> Option<String> {
    let text = rel.to_str()?;
    if text.is_empty()
        || text.starts_with('/')
        || text.contains('\0')
        || text
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    let mut components = rel.components();
    if matches!(components.next(), Some(Component::Normal(part)) if part == "Android")
        && matches!(
            components.next(),
            Some(Component::Normal(part)) if part == "data" || part == "obb"
        )
    {
        return None;
    }
    let path = format!("{ANDROID_ROOT}/{text}");
    (path.len() <= 4096).then_some(path)
}

fn find_android_init(host_uid: u32) -> Option<u32> {
    let namespace = format!("droidloom-u{host_uid}");
    let output = std::process::Command::new("ip")
        .args(["netns", "pids", &namespace])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    for token in String::from_utf8_lossy(&output.stdout).split_whitespace() {
        let Ok(pid) = token.parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let is_init = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .and_then(|ids| ids.split_whitespace().last())
            == Some("1");
        if is_init {
            return Some(pid);
        }
    }
    None
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credential: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credential).cast(),
            &mut length,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credential.uid)
}

fn send_scan_batch(init_pid: &mut Option<u32>, host_uid: u32, paths: &[String]) -> io::Result<()> {
    let init = match *init_pid {
        Some(pid) if Path::new(&format!("/proc/{pid}")).exists() => pid,
        _ => {
            let pid = find_android_init(host_uid)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Android init not found"))?;
            *init_pid = Some(pid);
            pid
        }
    };
    let socket = format!("/proc/{init}/root/dev/socket/droidloom-framework/control");
    let metadata = fs::symlink_metadata(&socket)?;
    if !metadata.file_type().is_socket() || metadata.uid() != 1000 || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "framework endpoint has unsafe ownership or mode",
        ));
    }
    let mut stream = UnixStream::connect(&socket)?;
    if peer_uid(&stream)? != 1000 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "framework peer is not system UID",
        ));
    }
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let request = serde_json::json!({"user": 0, "paths": paths});
    let body = serde_json::to_vec(&request).map_err(io::Error::other)?;
    framework_wire::write(
        &mut stream,
        framework_wire::MEDIA_SCAN,
        &body,
        framework_wire::MAX_REQUEST,
    )?;
    let (reply, bytes) = framework_wire::read(&mut stream, framework_wire::MAX_RESPONSE)?;
    if reply == framework_wire::MEDIA_SCAN {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Android framework rejected the scan: {}",
                String::from_utf8_lossy(&bytes)
            ),
        ))
    }
}

#[derive(Parser, Debug)]
#[command(about = "Expose an Android cell's shared storage to the host user")]
struct Arguments {
    /// Android shared-storage backing directory (`.../data/media/0`).
    #[arg(long)]
    source: PathBuf,
    /// Mount point for the host view.
    #[arg(long)]
    mountpoint: PathBuf,
    /// Host UID that owns the mounted view and may access it.
    #[arg(long)]
    host_uid: u32,
    /// Host GID reported for mounted entries.
    #[arg(long)]
    host_gid: u32,
    /// Android packages.list used to find MediaProvider's UID.
    #[arg(long)]
    packages_list: Option<PathBuf>,
    /// Already-allowed MediaProvider UID, skipping packages.list lookup.
    #[arg(long)]
    media_uid: Option<u32>,
    /// Host-shared Android folder, `Name=/host/path` (repeatable).
    #[arg(long = "share", value_parser = parse_share)]
    shares: Vec<(OsString, PathBuf)>,
}

fn parse_share(value: &str) -> Result<(OsString, PathBuf), String> {
    let (name, path) = value
        .split_once('=')
        .ok_or_else(|| "expected Name=/absolute/path".to_owned())?;
    validate_name(OsStr::new(name)).map_err(|error| error.to_string())?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err("shared host path must be absolute".into());
    }
    Ok((OsString::from(name), path))
}

fn validate_name(name: &OsStr) -> io::Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(())
}

fn cstr(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

fn file_from_fd(fd: RawFd) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the kernel just returned an owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

fn open_dir_beneath(root: &File, rel: &Path) -> io::Result<File> {
    let dot = cstr(OsStr::new("."))?;
    let fd = unsafe {
        libc::openat(
            root.as_raw_fd(),
            dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    let mut current = file_from_fd(fd)?;
    for component in rel.components() {
        let Component::Normal(part) = component else {
            return Err(invalid());
        };
        let part = cstr(part)?;
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        current = file_from_fd(fd)?;
    }
    Ok(current)
}

fn split_parent(rel: &Path) -> io::Result<(PathBuf, OsString)> {
    let mut components = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => components.push(part.to_os_string()),
            _ => return Err(invalid()),
        }
    }
    let name = components.pop().ok_or_else(invalid)?;
    validate_name(&name)?;
    Ok((components.iter().collect(), name))
}

fn parent_and_name(rel: &Path) -> io::Result<(PathBuf, OsString)> {
    split_parent(rel)
}

fn stat_rel(root: &File, rel: &Path) -> io::Result<libc::stat> {
    if rel.as_os_str().is_empty() {
        return fstat_fd(root.as_raw_fd());
    }
    let (parent_rel, name) = parent_and_name(rel)?;
    let parent = open_dir_beneath(root, &parent_rel)?;
    let name = cstr(&name)?;
    let mut stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(stat)
    }
}

fn open_file_rel(root: &File, rel: &Path, flags: libc::c_int) -> io::Result<File> {
    let (parent_rel, name) = parent_and_name(rel)?;
    let parent = open_dir_beneath(root, &parent_rel)?;
    let name = cstr(&name)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    file_from_fd(fd)
}

fn readlink_rel(root: &File, rel: &Path) -> io::Result<OsString> {
    let (parent_rel, name) = parent_and_name(rel)?;
    let parent = open_dir_beneath(root, &parent_rel)?;
    let name = cstr(&name)?;
    let mut capacity = 256usize;
    loop {
        let mut buffer = vec![0u8; capacity];
        let len = unsafe {
            libc::readlinkat(
                parent.as_raw_fd(),
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = len as usize;
        if len < buffer.len() {
            buffer.truncate(len);
            return Ok(OsString::from_vec(buffer));
        }
        if capacity >= 64 * 1024 {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        capacity *= 2;
    }
}

fn read_dir_names(dir: &File) -> io::Result<Vec<OsString>> {
    let duplicate = unsafe { libc::dup(dir.as_raw_fd()) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        unsafe { libc::close(duplicate) };
        return Err(error);
    }
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from_vec(bytes.to_vec()));
    }
    unsafe { libc::closedir(stream) };
    Ok(names)
}

fn file_type(mode: libc::mode_t) -> FileType {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFLNK => FileType::Symlink,
        libc::S_IFIFO => FileType::NamedPipe,
        libc::S_IFCHR => FileType::CharDevice,
        libc::S_IFBLK => FileType::BlockDevice,
        libc::S_IFSOCK => FileType::Socket,
        _ => FileType::RegularFile,
    }
}

fn system_time(seconds: i64, nanos: i64) -> SystemTime {
    if seconds < 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::new(seconds as u64, nanos.clamp(0, 999_999_999) as u32)
    }
}

fn attr_from_stat(ino: u64, stat: &libc::stat, host_uid: u32, host_gid: u32) -> FileAttr {
    let kind = file_type(stat.st_mode);
    let perm = match kind {
        FileType::Directory => 0o700,
        FileType::Symlink => 0o777,
        _ => 0o600,
    };
    FileAttr {
        ino: INodeNo(ino),
        size: stat.st_size.max(0) as u64,
        blocks: stat.st_blocks.max(0) as u64,
        atime: system_time(stat.st_atime, stat.st_atime_nsec),
        mtime: system_time(stat.st_mtime, stat.st_mtime_nsec),
        ctime: system_time(stat.st_ctime, stat.st_ctime_nsec),
        crtime: UNIX_EPOCH,
        kind,
        perm,
        nlink: stat.st_nlink.max(1) as u32,
        uid: host_uid,
        gid: host_gid,
        rdev: stat.st_rdev as u32,
        blksize: if stat.st_blksize > 0 {
            stat.st_blksize as u32
        } else {
            4096
        },
        flags: 0,
    }
}

fn shared_attr(ino: u64, target: &Path, host_uid: u32, host_gid: u32) -> FileAttr {
    FileAttr {
        ino: INodeNo(ino),
        size: target.as_os_str().as_bytes().len() as u64,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: FileType::Symlink,
        perm: 0o777,
        nlink: 1,
        uid: host_uid,
        gid: host_gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn media_provider_uid(contents: &str) -> Option<u32> {
    let mut found = None;
    for line in contents.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(package) = fields.next() else {
            continue;
        };
        if !matches!(
            package,
            "com.android.providers.media.module" | "com.android.providers.media"
        ) {
            continue;
        }
        if let Some(uid) = fields.next().and_then(|value| value.parse::<u32>().ok()) {
            found = Some(uid);
            if package == "com.android.providers.media.module" {
                break;
            }
        }
    }
    found
}

fn owner_policy(parent: &libc::stat, media_uid: u32, is_directory: bool) -> (u32, u32, u16) {
    let parent_uid = parent.st_uid;
    let uid = if (10_000..20_000).contains(&parent_uid) && parent_uid != media_uid {
        parent_uid
    } else {
        media_uid
    };
    let mut mode = if is_directory { 0o770 } else { 0o660 };
    if is_directory && parent.st_mode & 0o2000 != 0 {
        mode |= 0o2000;
    }
    (uid, parent.st_gid, mode)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NodeKind {
    Root,
    Backing(PathBuf),
    Shared(PathBuf),
}

struct Share {
    name: OsString,
    target: PathBuf,
    ino: u64,
}

struct State {
    next_ino: u64,
    nodes: HashMap<u64, NodeKind>,
    by_stat: HashMap<(u64, u64), u64>,
}

impl State {
    fn new(shares: &[Share]) -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(1, NodeKind::Root);
        for share in shares {
            nodes.insert(share.ino, NodeKind::Shared(share.target.clone()));
        }
        Self {
            next_ino: shares.iter().map(|share| share.ino).max().unwrap_or(1) + 1,
            nodes,
            by_stat: HashMap::new(),
        }
    }

    fn ensure_backing(&mut self, rel: &Path, stat: &libc::stat) -> u64 {
        let key = (stat.st_dev, stat.st_ino);
        if let Some(&ino) = self.by_stat.get(&key) {
            if let Some(NodeKind::Backing(path)) = self.nodes.get_mut(&ino) {
                *path = rel.to_path_buf();
            }
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.nodes.insert(ino, NodeKind::Backing(rel.to_path_buf()));
        self.by_stat.insert(key, ino);
        ino
    }

    fn remove_subtree(&mut self, rel: &Path) {
        let prefix = rel.to_path_buf();
        let mut removed = Vec::new();
        for (&ino, node) in &self.nodes {
            if let NodeKind::Backing(path) = node {
                if path == &prefix || path.starts_with(&prefix) {
                    removed.push(ino);
                }
            }
        }
        for ino in removed {
            self.nodes.remove(&ino);
            self.by_stat.retain(|_, value| *value != ino);
        }
    }

    fn rename_prefix(&mut self, old: &Path, new: &Path, replace: bool) {
        if replace {
            self.remove_subtree(new);
        }
        let old = old.to_path_buf();
        let new = new.to_path_buf();
        for node in self.nodes.values_mut() {
            if let NodeKind::Backing(path) = node {
                if path == &old {
                    *path = new.clone();
                } else if let Ok(rest) = path.strip_prefix(&old) {
                    *path = new.join(rest);
                }
            }
        }
    }
}

struct OpenFile {
    file: File,
    rel: PathBuf,
    dirty: AtomicBool,
}

struct SdcardFs {
    root: File,
    host_uid: u32,
    host_gid: u32,
    media_uid: u32,
    shares: Vec<Share>,
    share_by_name: HashMap<OsString, usize>,
    state: Mutex<State>,
    handles: Mutex<HashMap<u64, Arc<OpenFile>>>,
    scans: Arc<ScanQueue>,
    next_handle: Mutex<u64>,
}

impl SdcardFs {
    fn node_kind(&self, ino: INodeNo) -> io::Result<NodeKind> {
        self.state
            .lock()
            .expect("state poisoned")
            .nodes
            .get(&ino.0)
            .cloned()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn ensure_node(&self, rel: &Path, stat: &libc::stat) -> u64 {
        self.state
            .lock()
            .expect("state poisoned")
            .ensure_backing(rel, stat)
    }

    fn shared_node(&self, name: &OsStr) -> Option<u64> {
        self.share_by_name
            .get(name)
            .and_then(|index| self.shares.get(*index))
            .map(|share| share.ino)
    }

    fn attr_for(&self, ino: INodeNo, kind: &NodeKind) -> io::Result<FileAttr> {
        match kind {
            NodeKind::Root => {
                let stat = fstat_fd(self.root.as_raw_fd())?;
                Ok(attr_from_stat(ino.0, &stat, self.host_uid, self.host_gid))
            }
            NodeKind::Backing(rel) => {
                let stat = stat_rel(&self.root, rel)?;
                Ok(attr_from_stat(ino.0, &stat, self.host_uid, self.host_gid))
            }
            NodeKind::Shared(target) => {
                Ok(shared_attr(ino.0, target, self.host_uid, self.host_gid))
            }
        }
    }

    fn parent_rel(rel: &Path) -> PathBuf {
        let mut components: Vec<_> = rel
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_os_string()),
                _ => None,
            })
            .collect();
        components.pop();
        components.iter().collect()
    }

    fn parent_ino(&self, rel: &Path) -> u64 {
        let parent = Self::parent_rel(rel);
        if parent.as_os_str().is_empty() {
            return 1;
        }
        let Ok(stat) = stat_rel(&self.root, &parent) else {
            return 1;
        };
        self.ensure_node(&parent, &stat)
    }

    fn create_owner(
        &self,
        parent_rel: &Path,
        parent: &libc::stat,
        is_directory: bool,
    ) -> (u32, u32, u16) {
        if let Some((uid, gid)) = self.package_owner(parent_rel) {
            let mut mode = if is_directory { 0o770 } else { 0o660 };
            if is_directory && parent.st_mode & 0o2000 != 0 {
                mode |= 0o2000;
            }
            return (uid, gid, mode);
        }
        owner_policy(parent, self.media_uid, is_directory)
    }

    fn package_owner(&self, parent_rel: &Path) -> Option<(u32, u32)> {
        let components: Vec<&OsStr> = parent_rel
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part),
                _ => None,
            })
            .collect();
        if components.len() < 3
            || components[0] != "Android"
            || !matches!(components[1].as_bytes(), b"data" | b"obb")
        {
            return None;
        }
        let package_rel: PathBuf = components[..3].iter().collect();
        let directory = open_dir_beneath(&self.root, &package_rel).ok()?;
        let metadata = directory.metadata().ok()?;
        use std::os::unix::fs::MetadataExt;
        Some((metadata.uid(), metadata.gid()))
    }

    fn apply_new_owner(file: &File, uid: u32, gid: u32, mode: u16) -> io::Result<()> {
        if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn alloc_handle(&self, file: File, rel: PathBuf, dirty: bool) -> FileHandle {
        let mut next = self.next_handle.lock().expect("handles poisoned");
        *next = next.wrapping_add(1);
        let id = *next;
        self.handles.lock().expect("handles poisoned").insert(
            id,
            Arc::new(OpenFile {
                file,
                rel,
                dirty: AtomicBool::new(dirty),
            }),
        );
        FileHandle(id)
    }

    fn handle(&self, fh: FileHandle) -> io::Result<Arc<OpenFile>> {
        self.handles
            .lock()
            .expect("handles poisoned")
            .get(&fh.0)
            .cloned()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))
    }

    fn list_backing(
        &self,
        dir_rel: &Path,
        skip_shares: bool,
    ) -> io::Result<Vec<(u64, FileType, OsString)>> {
        let directory = open_dir_beneath(&self.root, dir_rel)?;
        let mut result = Vec::new();
        for name in read_dir_names(&directory)? {
            if skip_shares && self.share_by_name.contains_key(&name) {
                continue;
            }
            let child_rel = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir_rel.join(&name)
            };
            let name_c = cstr(&name)?;
            let mut stat = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::fstatat(
                    directory.as_raw_fd(),
                    name_c.as_ptr(),
                    &mut stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                continue;
            }
            let ino = self.ensure_node(&child_rel, &stat);
            result.push((ino, file_type(stat.st_mode), name));
        }
        Ok(result)
    }

    fn create_file(
        &self,
        parent_rel: &Path,
        parent: &File,
        name: &OsStr,
        flags: libc::c_int,
    ) -> io::Result<(File, PathBuf)> {
        validate_name(name)?;
        let parent_stat = fstat_fd(parent.as_raw_fd())?;
        let (uid, gid, mode) = self.create_owner(parent_rel, &parent_stat, false);
        let c_name = cstr(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                flags | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        let file = file_from_fd(fd)?;
        Self::apply_new_owner(&file, uid, gid, mode)?;
        let rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            parent_rel.join(name)
        };
        Ok((file, rel))
    }

    fn check_parent_dir(&self, ino: INodeNo) -> io::Result<(PathBuf, File)> {
        match self.node_kind(ino)? {
            NodeKind::Root => Ok((PathBuf::new(), open_dir_beneath(&self.root, Path::new(""))?)),
            NodeKind::Backing(rel) => {
                let directory = open_dir_beneath(&self.root, &rel)?;
                Ok((rel, directory))
            }
            NodeKind::Shared(_) => Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
        }
    }
}

impl Filesystem for SdcardFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if let Err(error) = validate_name(name) {
            reply.error(Errno::from(error));
            return;
        }
        let parent_kind = match self.node_kind(parent) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let rel = match parent_kind {
            NodeKind::Root => {
                if let Some(ino) = self.shared_node(name) {
                    let share = &self.shares[*self.share_by_name.get(name).expect("share index")];
                    let attr = shared_attr(ino, &share.target, self.host_uid, self.host_gid);
                    reply.entry(&TTL, &attr, Generation(0));
                    return;
                }
                PathBuf::from(name)
            }
            NodeKind::Backing(parent_rel) => {
                if parent_rel.as_os_str().is_empty() {
                    PathBuf::from(name)
                } else {
                    parent_rel.join(name)
                }
            }
            NodeKind::Shared(_) => {
                reply.error(Errno::from_i32(libc::ENOTDIR));
                return;
            }
        };
        let stat = match stat_rel(&self.root, &rel) {
            Ok(stat) => stat,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let ino = self.ensure_node(&rel, &stat);
        let attr = attr_from_stat(ino, &stat, self.host_uid, self.host_gid);
        reply.entry(&TTL, &attr, Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        if let Some(fh) = fh {
            if let Ok(handle) = self.handle(fh) {
                match fstat_fd(handle.file.as_raw_fd()) {
                    Ok(stat) => {
                        reply.attr(
                            &TTL,
                            &attr_from_stat(ino.0, &stat, self.host_uid, self.host_gid),
                        );
                        return;
                    }
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                }
            }
        }
        let kind = match self.node_kind(ino) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        match self.attr_for(ino, &kind) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let kind = match self.node_kind(ino) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        if let NodeKind::Shared(_) = kind {
            match self.attr_for(ino, &kind) {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(error) => reply.error(Errno::from(error)),
            }
            return;
        }
        if let NodeKind::Backing(rel) = &kind {
            if let Some(size) = changes.size {
                let truncate = if let Some(fh) = fh {
                    self.handle(fh).and_then(|open| open.file.set_len(size))
                } else {
                    open_file_rel(&self.root, rel, libc::O_WRONLY)
                        .and_then(|file| file.set_len(size))
                };
                if let Err(error) = truncate {
                    reply.error(Errno::from(error));
                    return;
                }
                self.scans.queue(rel);
            }
            if changes.atime.is_some() || changes.mtime.is_some() {
                let (parent_rel, name) = match parent_and_name(rel) {
                    Ok(parts) => parts,
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                };
                let parent = match open_dir_beneath(&self.root, &parent_rel) {
                    Ok(parent) => parent,
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                };
                let name = match cstr(&name) {
                    Ok(name) => name,
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                };
                let atime = timespec(changes.atime);
                let mtime = timespec(changes.mtime);
                let times = [atime, mtime];
                let rc = unsafe {
                    libc::utimensat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        times.as_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if rc != 0 {
                    reply.error(Errno::from(io::Error::last_os_error()));
                    return;
                }
            }
        }
        match self.attr_for(ino, &kind) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let kind = match self.node_kind(ino) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        match kind {
            NodeKind::Shared(target) => reply.data(target.as_os_str().as_bytes()),
            NodeKind::Backing(rel) => match readlink_rel(&self.root, &rel) {
                Ok(target) => reply.data(target.as_bytes()),
                Err(error) => reply.error(Errno::from(error)),
            },
            NodeKind::Root => reply.error(Errno::from_i32(libc::EINVAL)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        _mode: Mode,
        _umask: Mode,
        _rdev: u32,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if kind != FileType::RegularFile {
            reply.error(Errno::from_i32(libc::EPERM));
            return;
        }
        let (parent_rel, parent_dir) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        match self.create_file(&parent_rel, &parent_dir, name, libc::O_RDWR) {
            Ok((file, rel)) => {
                self.scans.queue(&rel);
                match fstat_fd(file.as_raw_fd()) {
                    Ok(stat) => {
                        let ino = self.ensure_node(&rel, &stat);
                        let attr = attr_from_stat(ino, &stat, self.host_uid, self.host_gid);
                        reply.entry(&TTL, &attr, Generation(0));
                    }
                    Err(error) => reply.error(Errno::from(error)),
                }
            }
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: Mode,
        _umask: Mode,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if let Err(error) = validate_name(name) {
            reply.error(Errno::from(error));
            return;
        }
        let (parent_rel, parent_dir) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let parent_stat = match fstat_fd(parent_dir.as_raw_fd()) {
            Ok(stat) => stat,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let (uid, gid, mode) = self.create_owner(&parent_rel, &parent_stat, true);
        let name_c = match cstr(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let rc = unsafe {
            libc::mkdirat(
                parent_dir.as_raw_fd(),
                name_c.as_ptr(),
                mode as libc::mode_t,
            )
        };
        if rc != 0 {
            reply.error(Errno::from(io::Error::last_os_error()));
            return;
        }
        let rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            parent_rel.join(name)
        };
        let directory = match open_dir_beneath(&self.root, &rel) {
            Ok(directory) => directory,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        if let Err(error) = Self::apply_new_owner(&directory, uid, gid, mode) {
            reply.error(Errno::from(error));
            return;
        }
        self.scans.queue(&rel);
        match fstat_fd(directory.as_raw_fd()) {
            Ok(stat) => {
                let ino = self.ensure_node(&rel, &stat);
                let attr = attr_from_stat(ino, &stat, self.host_uid, self.host_gid);
                reply.entry(&TTL, &attr, Generation(0));
            }
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(parent, name, 0, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(parent, name, libc::AT_REMOVEDIR, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if let Err(error) = validate_name(link_name) {
            reply.error(Errno::from(error));
            return;
        }
        let (parent_rel, parent_dir) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let parent_stat = match fstat_fd(parent_dir.as_raw_fd()) {
            Ok(stat) => stat,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let (uid, gid, _) = self.create_owner(&parent_rel, &parent_stat, false);
        let name_c = match cstr(link_name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let target_c = match cstr(target.as_os_str()) {
            Ok(target) => target,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let rc =
            unsafe { libc::symlinkat(target_c.as_ptr(), parent_dir.as_raw_fd(), name_c.as_ptr()) };
        if rc != 0 {
            reply.error(Errno::from(io::Error::last_os_error()));
            return;
        }
        let rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(link_name)
        } else {
            parent_rel.join(link_name)
        };
        let _ = unsafe {
            libc::fchownat(
                parent_dir.as_raw_fd(),
                name_c.as_ptr(),
                uid,
                gid,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        self.scans.queue(&rel);
        match stat_rel(&self.root, &rel) {
            Ok(stat) => {
                let ino = self.ensure_node(&rel, &stat);
                let attr = attr_from_stat(ino, &stat, self.host_uid, self.host_gid);
                reply.entry(&TTL, &attr, Generation(0));
            }
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if let Err(error) = validate_name(name).and_then(|()| validate_name(newname)) {
            reply.error(Errno::from(error));
            return;
        }
        if !flags.is_empty() && flags != RenameFlags::RENAME_NOREPLACE {
            reply.error(Errno::from_i32(libc::EINVAL));
            return;
        }
        let (old_parent_rel, old_parent) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let (new_parent_rel, new_parent) = match self.check_parent_dir(newparent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        if self.shared_node(name).is_some() && old_parent_rel.as_os_str().is_empty() {
            reply.error(Errno::from_i32(libc::EPERM));
            return;
        }
        if self.shared_node(newname).is_some() && new_parent_rel.as_os_str().is_empty() {
            reply.error(Errno::from_i32(libc::EPERM));
            return;
        }
        let old_rel = if old_parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            old_parent_rel.join(name)
        };
        let new_rel = if new_parent_rel.as_os_str().is_empty() {
            PathBuf::from(newname)
        } else {
            new_parent_rel.join(newname)
        };
        let old_name = match cstr(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let new_name = match cstr(newname) {
            Ok(name) => name,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let rc = unsafe {
            libc::renameat2(
                old_parent.as_raw_fd(),
                old_name.as_ptr(),
                new_parent.as_raw_fd(),
                new_name.as_ptr(),
                flags.bits() as libc::c_uint,
            )
        };
        if rc != 0 {
            reply.error(Errno::from(io::Error::last_os_error()));
            return;
        }
        self.state
            .lock()
            .expect("state poisoned")
            .rename_prefix(&old_rel, &new_rel, true);
        self.scans.queue(&old_rel);
        self.scans.queue(&new_rel);
        reply.ok();
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::from_i32(libc::EPERM));
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let kind = match self.node_kind(ino) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let NodeKind::Backing(rel) = kind else {
            reply.error(Errno::from_i32(libc::EISDIR));
            return;
        };
        let allowed = flags.0 & !(libc::O_CREAT | libc::O_EXCL | libc::O_DIRECT | libc::O_PATH);
        match open_file_rel(&self.root, &rel, allowed) {
            Ok(file) => match fstat_fd(file.as_raw_fd()) {
                Ok(stat) if file_type(stat.st_mode) == FileType::RegularFile => {
                    let fh = self.alloc_handle(file, rel, false);
                    reply.opened(fh, FopenFlags::empty());
                }
                Ok(_) => reply.error(Errno::from_i32(libc::EISDIR)),
                Err(error) => reply.error(Errno::from(error)),
            },
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let file = match self.handle(fh) {
            Ok(file) => file,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let size = size.min(16 * 1024 * 1024) as usize;
        let mut buffer = vec![0u8; size];
        match file.file.read_at(&mut buffer, offset) {
            Ok(read) => reply.data(&buffer[..read]),
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let file = match self.handle(fh) {
            Ok(file) => file,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        match file.file.write_at(data, offset) {
            Ok(written) => {
                file.dirty.store(true, Ordering::Release);
                reply.written(written as u32);
            }
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(open) = self.handles.lock().expect("handles poisoned").remove(&fh.0) {
            if open.dirty.load(Ordering::Acquire) {
                self.scans.queue(&open.rel);
            }
        }
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.handle(fh) {
            Ok(open) => match open.file.sync_all() {
                Ok(()) => {
                    if open.dirty.swap(false, Ordering::AcqRel) {
                        self.scans.queue(&open.rel);
                    }
                    reply.ok();
                }
                Err(error) => reply.error(Errno::from(error)),
            },
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.node_kind(ino) {
            Ok(NodeKind::Root) => reply.opened(FileHandle(0), FopenFlags::empty()),
            Ok(NodeKind::Backing(rel)) => match stat_rel(&self.root, &rel) {
                Ok(stat) if file_type(stat.st_mode) == FileType::Directory => {
                    reply.opened(FileHandle(0), FopenFlags::empty());
                }
                Ok(_) => reply.error(Errno::from_i32(libc::ENOTDIR)),
                Err(error) => reply.error(Errno::from(error)),
            },
            Ok(NodeKind::Shared(_)) => reply.error(Errno::from_i32(libc::ENOTDIR)),
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        let kind = match self.node_kind(ino) {
            Ok(kind) => kind,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let mut entries: Vec<(u64, FileType, OsString)> = Vec::new();
        match &kind {
            NodeKind::Root => {
                entries.push((1, FileType::Directory, OsString::from(".")));
                entries.push((1, FileType::Directory, OsString::from("..")));
                match self.list_backing(Path::new(""), true) {
                    Ok(children) => entries.extend(children),
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                }
                for share in &self.shares {
                    entries.push((share.ino, FileType::Symlink, share.name.clone()));
                }
            }
            NodeKind::Backing(rel) => {
                let stat = match stat_rel(&self.root, rel) {
                    Ok(stat) => stat,
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                };
                if file_type(stat.st_mode) != FileType::Directory {
                    reply.error(Errno::from_i32(libc::ENOTDIR));
                    return;
                }
                entries.push((ino.0, FileType::Directory, OsString::from(".")));
                entries.push((
                    self.parent_ino(rel),
                    FileType::Directory,
                    OsString::from(".."),
                ));
                match self.list_backing(rel, false) {
                    Ok(children) => entries.extend(children),
                    Err(error) => {
                        reply.error(Errno::from(error));
                        return;
                    }
                }
            }
            NodeKind::Shared(_) => {
                reply.error(Errno::from_i32(libc::ENOTDIR));
                return;
            }
        }
        let mut reply = reply;
        for (index, (child_ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*child_ino), (index + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let mut stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatvfs(self.root.as_raw_fd(), &mut stat) } != 0 {
            reply.error(Errno::from(io::Error::last_os_error()));
            return;
        }
        reply.statfs(
            stat.f_blocks,
            stat.f_bfree,
            stat.f_bavail,
            stat.f_files,
            stat.f_ffree,
            stat.f_bsize as u32,
            255,
            stat.f_frsize as u32,
        );
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: Mode,
        _umask: Mode,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let (parent_rel, parent_dir) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let access = flags.0 & (libc::O_ACCMODE | libc::O_APPEND | libc::O_SYNC);
        let open_flags = if access & libc::O_ACCMODE == libc::O_RDONLY {
            libc::O_RDWR | (access & !libc::O_ACCMODE)
        } else {
            access
        };
        match self.create_file(&parent_rel, &parent_dir, name, open_flags) {
            Ok((file, rel)) => match fstat_fd(file.as_raw_fd()) {
                Ok(stat) => {
                    let ino = self.ensure_node(&rel, &stat);
                    let attr = attr_from_stat(ino, &stat, self.host_uid, self.host_gid);
                    let fh = self.alloc_handle(file, rel, true);
                    reply.created(&TTL, &attr, Generation(0), fh, FopenFlags::empty());
                }
                Err(error) => reply.error(Errno::from(error)),
            },
            Err(error) => reply.error(Errno::from(error)),
        }
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::from_i32(libc::ENOTSUP));
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::from_i32(libc::ENOTSUP));
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::from_i32(libc::ENOTSUP));
    }
}

impl SdcardFs {
    fn remove_entry(&self, parent: INodeNo, name: &OsStr, flags: libc::c_int, reply: ReplyEmpty) {
        if let Err(error) = validate_name(name) {
            reply.error(Errno::from(error));
            return;
        }
        let (parent_rel, parent_dir) = match self.check_parent_dir(parent) {
            Ok(value) => value,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        if parent_rel.as_os_str().is_empty() && self.shared_node(name).is_some() {
            reply.error(Errno::from_i32(libc::EPERM));
            return;
        }
        let name_c = match cstr(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(Errno::from(error));
                return;
            }
        };
        let rc = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), name_c.as_ptr(), flags) };
        if rc != 0 {
            reply.error(Errno::from(io::Error::last_os_error()));
            return;
        }
        let rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            parent_rel.join(name)
        };
        self.state
            .lock()
            .expect("state poisoned")
            .remove_subtree(&rel);
        self.scans.queue(&rel);
        reply.ok();
    }
}

fn timespec(value: Option<TimeOrNow>) -> libc::timespec {
    match value {
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        Some(TimeOrNow::Now) => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
        Some(TimeOrNow::SpecificTime(time)) => match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => libc::timespec {
                tv_sec: duration.as_secs() as libc::time_t,
                tv_nsec: duration.subsec_nanos() as libc::c_long,
            },
            Err(error) => {
                let duration = error.duration();
                libc::timespec {
                    tv_sec: -(duration.as_secs() as libc::time_t),
                    tv_nsec: -(duration.subsec_nanos() as libc::c_long),
                }
            }
        },
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);

extern "C" fn signal_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Arguments::parse();
    let media_uid = match args.media_uid {
        Some(uid) => uid,
        None => {
            let path = args
                .packages_list
                .as_ref()
                .ok_or("either --media-uid or --packages-list is required")?;
            let contents = fs::read_to_string(path)?;
            media_provider_uid(&contents).ok_or("MediaProvider UID not found in packages.list")?
        }
    };
    let source = args.source.canonicalize()?;
    if !source.is_dir() {
        return Err("source is not a directory".into());
    }
    let root = File::open(&source)?;
    fs::create_dir_all(&args.mountpoint)?;
    if !args.mountpoint.is_dir() {
        return Err("mount point is not a directory".into());
    }

    let mut shares = Vec::new();
    let mut share_by_name = HashMap::new();
    let mut next_share_ino = 2u64;
    for (name, target) in args.shares {
        if share_by_name.contains_key(&name) {
            return Err(format!("duplicate shared folder: {}", name.to_string_lossy()).into());
        }
        let ino = next_share_ino;
        next_share_ino += 1;
        share_by_name.insert(name.clone(), shares.len());
        shares.push(Share { name, target, ino });
    }
    let state = State::new(&shares);
    let scans = ScanQueue::start(args.host_uid);
    let fs = SdcardFs {
        root,
        host_uid: args.host_uid,
        host_gid: args.host_gid,
        media_uid,
        shares,
        share_by_name,
        state: Mutex::new(state),
        handles: Mutex::new(HashMap::new()),
        scans,
        next_handle: Mutex::new(0),
    };

    // Android's storage layout uses setgid directories; keep created entries
    // deterministic instead of inheriting the daemon's umask.
    unsafe { libc::umask(0) };

    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("droidloom-sdcard".into()),
        MountOption::Subtype("droidloom-sdcard".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
    ];
    config.acl = if unsafe { libc::geteuid() } == 0 {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    config.n_threads = Some(4);

    unsafe {
        libc::signal(
            libc::SIGTERM,
            signal_stop as *const () as libc::sighandler_t,
        );
        libc::signal(libc::SIGINT, signal_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, signal_stop as *const () as libc::sighandler_t);
    }

    let mut session = Session::new(fs, &args.mountpoint, &config)?;
    let mut unmounter = session.unmount_callable();
    thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
        }
        while !DONE.load(Ordering::SeqCst) {
            let _ = unmounter.unmount();
            thread::sleep(Duration::from_millis(100));
        }
    });
    let result = session.run();
    DONE.store(true, Ordering::SeqCst);
    result?;
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("droidloom-sdcardfs: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_share_arguments() {
        let (name, path) = parse_share("Download=/home/user/下载").unwrap();
        assert_eq!(name, "Download");
        assert_eq!(path, PathBuf::from("/home/user/下载"));
        assert!(parse_share("bad/name=/tmp").is_err());
        assert!(parse_share("Name=relative").is_err());
    }

    #[test]
    fn finds_media_provider_uid() {
        let list = "com.tencent.mm 10107 0 /data/user/0/com.tencent.mm\n\
                    com.android.providers.media.module 10082 0 /data/user/0/com.android.providers.media.module\n";
        assert_eq!(media_provider_uid(list), Some(10082));
        assert_eq!(media_provider_uid("com.tencent.mm 10107 0\n"), None);
    }

    #[test]
    fn maps_host_media_paths_into_android_shared_storage() {
        assert_eq!(
            android_scan_path(Path::new("DCIM/Camera/photo.png")).as_deref(),
            Some("/storage/emulated/0/DCIM/Camera/photo.png")
        );
        assert_eq!(
            android_scan_path(Path::new("Pictures/holiday.jpg")).as_deref(),
            Some("/storage/emulated/0/Pictures/holiday.jpg")
        );
        assert_eq!(
            android_scan_path(Path::new("Android/data/com.tencent.mm/a.png")),
            None
        );
        assert_eq!(
            android_scan_path(Path::new("Android/obb/com.tencent.mm/a.png")),
            None
        );
        assert_eq!(android_scan_path(Path::new("")), None);
        assert_eq!(android_scan_path(Path::new("../escape.png")), None);
    }

    #[test]
    fn chooses_android_owner_policy() {
        let mut parent: libc::stat = unsafe { std::mem::zeroed() };
        parent.st_uid = 1023;
        parent.st_gid = 1023;
        assert_eq!(owner_policy(&parent, 10082, false), (10082, 1023, 0o660));

        parent.st_uid = 10114;
        parent.st_gid = 1078;
        assert_eq!(owner_policy(&parent, 10082, false), (10114, 1078, 0o660));

        parent.st_mode = 0o2700;
        assert_eq!(owner_policy(&parent, 10082, true), (10114, 1078, 0o2770));
    }

    #[test]
    fn updates_renamed_and_removed_subtrees() {
        let mut state = State::new(&[]);
        let mut directory: libc::stat = unsafe { std::mem::zeroed() };
        directory.st_dev = 1;
        directory.st_ino = 10;
        let directory_ino = state.ensure_backing(Path::new("Android/data/app"), &directory);
        let mut file: libc::stat = unsafe { std::mem::zeroed() };
        file.st_dev = 1;
        file.st_ino = 11;
        let file_ino = state.ensure_backing(Path::new("Android/data/app/file.txt"), &file);

        state.rename_prefix(
            Path::new("Android/data/app"),
            Path::new("Android/data/moved"),
            true,
        );
        assert_eq!(
            state.nodes.get(&directory_ino),
            Some(&NodeKind::Backing(PathBuf::from("Android/data/moved")))
        );
        assert_eq!(
            state.nodes.get(&file_ino),
            Some(&NodeKind::Backing(PathBuf::from(
                "Android/data/moved/file.txt"
            )))
        );
        assert_eq!(state.by_stat.len(), 2);

        state.remove_subtree(Path::new("Android/data/moved"));
        assert!(state.nodes.get(&directory_ino).is_none());
        assert!(state.nodes.get(&file_ino).is_none());
        assert!(state.by_stat.is_empty());
    }
}
