//! Host-authorized activation for Android's existing task windows.
use crate::{App, TaskObjectId};
use smithay_client_toolkit::shell::WaylandSurface;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};

pub(super) struct Activation {
    manager: Option<XdgActivationV1>,
    input: Option<(u32, WlSeat, WlSurface, Instant)>,
    tokens: Tokens,
    host_grants: HostGrants,
}

/// Matches Denial's activation token lifetime.
const HOST_GRANT_LIFETIME: Duration = Duration::from_secs(10);

/// Activation tokens the host shell handed over, by Android package. The
/// notification bridge stores one before it forwards a tap to Android, and the
/// launcher control client stores the compositor token from a desktop launch;
/// the task Android brings forward then spends it.
#[derive(Clone, Default)]
pub(crate) struct HostGrants(Arc<Mutex<BTreeMap<String, (String, Instant)>>>);

impl HostGrants {
    pub(crate) fn grant(&self, package: &str, token: String) {
        let mut grants = self.lock();
        grants.retain(|_, (_, at)| at.elapsed() <= HOST_GRANT_LIFETIME);
        grants.insert(package.to_owned(), (token, Instant::now()));
    }
    pub(crate) fn take(&self, package: &str) -> Option<String> {
        self.lock()
            .remove(package)
            .filter(|(_, at)| at.elapsed() <= HOST_GRANT_LIFETIME)
            .map(|(token, _)| token)
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (String, Instant)>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

const MAX_HOST_GRANT_BYTES: usize = 4096;
const MAX_ACTIVATION_TOKEN: usize = 1024;

/// Receives launcher activation grants from `droidloomctl`.
///
/// The desktop shell hands each launched process an `XDG_ACTIVATION_TOKEN`.
/// `droidloomctl` forwards it here because the host window is created by this
/// long-lived presenter process, not by the launched process.
pub(crate) struct HostGrantServer {
    path: PathBuf,
}

impl HostGrantServer {
    pub(crate) fn start(path: PathBuf, grants: HostGrants) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::other("host activation endpoint is not a socket")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new()
            .name("droidloom-host-grants".into())
            .spawn(move || {
                droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    let Some((package, token)) = read_host_grant(&mut stream) else {
                        continue;
                    };
                    grants.grant(&package, token);
                    let _ = stream.write_all(b"ok");
                }
            })?;
        Ok(Self { path })
    }
}

impl Drop for HostGrantServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn read_host_grant(stream: &mut UnixStream) -> Option<(String, String)> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 256];
    while bytes.len() <= MAX_HOST_GRANT_BYTES {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.iter().filter(|&&byte| byte == b'\n').count() >= 2 {
            break;
        }
    }
    if bytes.len() > MAX_HOST_GRANT_BYTES {
        return None;
    }
    parse_host_grant(&bytes)
}

fn parse_host_grant(bytes: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    let package = lines.next()?.trim_end_matches('\r');
    let token = lines.next()?.trim_end_matches('\r');
    if lines.any(|line| !line.trim().is_empty()) {
        return None;
    }
    let valid_package = !package.is_empty()
        && package.len() <= 255
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    let valid_token = !token.is_empty()
        && token.len() <= MAX_ACTIVATION_TOKEN
        && token.bytes().all(|byte| byte.is_ascii_graphic());
    (valid_package && valid_token).then(|| (package.to_owned(), token.to_owned()))
}

#[derive(Default)]
struct Tokens {
    mapped: BTreeSet<TaskObjectId>,
    pending: BTreeMap<TaskObjectId, String>,
    generation: u64,
    requesting: Option<TaskObjectId>,
}

impl Tokens {
    fn request(&mut self, object: TaskObjectId) -> Option<u64> {
        if self.requesting == Some(object) || self.pending.contains_key(&object) {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.requesting = Some(object);
        self.pending.clear();
        Some(self.generation)
    }
    fn complete(&mut self, object: TaskObjectId, generation: u64, token: String) -> Option<String> {
        if generation != self.generation || self.requesting != Some(object) {
            return None;
        }
        self.requesting = None;
        if self.mapped.contains(&object) {
            return Some(token);
        }
        self.pending.insert(object, token);
        None
    }
    fn mapped(&mut self, object: TaskObjectId) -> Option<String> {
        self.mapped.insert(object);
        self.pending.remove(&object)
    }
    fn remove(&mut self, object: TaskObjectId) {
        if self.requesting == Some(object) {
            self.requesting = None;
            self.generation = self.generation.wrapping_add(1);
        }
        self.mapped.remove(&object);
        self.pending.remove(&object);
    }
    fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }
}

impl Activation {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<App>,
        host_grants: HostGrants,
    ) -> Self {
        Self {
            manager: globals.bind(qh, 1..=1, ()).ok(),
            input: None,
            tokens: Tokens::default(),
            host_grants,
        }
    }
    pub(super) fn supported(&self) -> bool {
        self.manager.is_some()
    }
    pub(super) fn input(&mut self, serial: u32, seat: &WlSeat, surface: &WlSurface) {
        self.input = Some((serial, seat.clone(), surface.clone(), Instant::now()));
    }
    pub(super) fn grant_host(&self, package: &str, token: String) {
        self.host_grants.grant(package, token);
    }
    pub(super) fn request(
        &mut self,
        qh: &QueueHandle<App>,
        object: TaskObjectId,
        app_id: &str,
        surface: Option<&WlSurface>,
    ) {
        let Some(manager) = &self.manager else {
            return;
        };
        // The explicit launcher and observer may register the same task in
        // quick succession. Keep its valid token instead of spending the
        // source input serial twice and superseding it with a denied token.
        let Some(generation) = self.tokens.request(object) else {
            return;
        };
        // A notification tap in the host shell already proved the user asked
        // for this app. Android input never reached the host, so a token
        // minted here would carry no serial and be denied.
        if let Some(token) = self.host_grants.take(app_id) {
            if let Some(token) = self.tokens.complete(object, generation, token)
                && let Some(surface) = surface
            {
                manager.activate(token, surface);
            }
            eprintln!(
                "Droidloom used the host's activation grant: task object={} package={app_id}",
                object.0
            );
            return;
        }
        let token = manager.get_activation_token(qh, (object, generation));
        token.set_app_id(app_id.to_owned());
        self.sign(&token);
        // The compositor may deny this request, including requests without a
        // recent input serial. Never manufacture focus or replay Android input.
        token.commit();
        eprintln!(
            "Droidloom requested host activation: task object={} package={app_id}",
            object.0
        );
    }
    /// Opens `link` in the host's browser, with the right to come to the front
    /// that the click on the link gives.
    pub(super) fn open_link(&self, qh: &QueueHandle<App>, link: String) {
        let Some(manager) = &self.manager else {
            crate::links::open(link, None);
            return;
        };
        let token = manager.get_activation_token(qh, HostLink(link));
        self.sign(&token);
        token.commit();
    }
    /// Opens a file shared from Android with the host's desktop handlers.
    pub(super) fn open_file(&self, qh: &QueueHandle<App>, request: crate::host_open::Request) {
        let Some(manager) = &self.manager else {
            crate::host_open::open(request, None);
            return;
        };
        let token = manager.get_activation_token(qh, HostFile(request));
        self.sign(&token);
        token.commit();
    }
    pub(super) fn mapped(&mut self, object: TaskObjectId, surface: &WlSurface) {
        if let Some(token) = self.tokens.mapped(object)
            && let Some(manager) = &self.manager
        {
            manager.activate(token, surface);
        }
    }
    pub(super) fn remove(&mut self, object: TaskObjectId) {
        self.tokens.remove(object);
    }
    /// Ties a token to the user's last input, when it is recent.
    fn sign(&self, token: &XdgActivationTokenV1) {
        if let Some((serial, seat, surface, at)) = &self.input
            && at.elapsed() <= Duration::from_secs(5)
            && seat.is_alive()
            && surface.is_alive()
        {
            token.set_serial(*serial, seat);
            token.set_surface(surface);
        }
    }
    pub(super) fn clear(&mut self) {
        self.tokens.clear();
        self.input = None;
    }
}

/// A link waiting for its browser's activation token.
struct HostLink(String);

impl Dispatch<XdgActivationTokenV1, HostLink> for App {
    fn event(
        _state: &mut Self,
        proxy: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        link: &HostLink,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            proxy.destroy();
            crate::links::open(link.0.clone(), Some(token));
        }
    }
}

/// A host-shared file waiting for activation.
struct HostFile(crate::host_open::Request);

impl Dispatch<XdgActivationTokenV1, HostFile> for App {
    fn event(
        _state: &mut Self,
        proxy: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        file: &HostFile,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            proxy.destroy();
            crate::host_open::open(file.0.clone(), Some(token));
        }
    }
}

impl Dispatch<XdgActivationTokenV1, (TaskObjectId, u64)> for App {
    fn event(
        state: &mut Self,
        proxy: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        data: &(TaskObjectId, u64),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            proxy.destroy();
            let Some(task) = state.tasks.get(&data.0).filter(|t| t.accepts_present()) else {
                state.activation.tokens.remove(data.0);
                return;
            };
            let Some(window) = &task.window else {
                return;
            };
            if let Some(token) = state.activation.tokens.complete(data.0, data.1, token)
                && let Some(manager) = &state.activation.manager
            {
                manager.activate(token, window.wl_surface());
            }
        }
    }
}
wayland_client::delegate_noop!(App: ignore XdgActivationV1);

#[cfg(test)]
mod tests {
    use super::*;
    const A: TaskObjectId = TaskObjectId(1);
    const B: TaskObjectId = TaskObjectId(2);

    #[test]
    fn new_task_waits_for_its_first_commit_and_coalesces_duplicate_launchers() {
        let mut tokens = Tokens::default();
        let generation = tokens.request(A).unwrap();
        assert_eq!(tokens.request(A), None);
        assert_eq!(tokens.complete(A, generation, "grant".into()), None);
        assert_eq!(tokens.request(A), None);
        assert_eq!(tokens.mapped(A), Some("grant".into()));
        assert_eq!(tokens.mapped(A), None);
        let reopened = tokens.request(A).unwrap();
        assert_eq!(
            tokens.complete(A, reopened, "reopen".into()),
            Some("reopen".into())
        );
    }

    #[test]
    fn latest_destination_wins_over_late_token_replies() {
        let mut tokens = Tokens::default();
        tokens.mapped(A);
        tokens.mapped(B);
        let first = tokens.request(A).unwrap();
        let second = tokens.request(B).unwrap();
        assert_eq!(tokens.complete(A, first, "old".into()), None);
        assert_eq!(
            tokens.complete(B, second, "current".into()),
            Some("current".into())
        );
        assert_eq!(tokens.complete(B, second, "duplicate".into()), None);
    }

    #[test]
    fn host_grant_input_requires_a_package_and_a_bounded_token() {
        assert_eq!(
            parse_host_grant(b"com.example.app\nabc_123\n"),
            Some(("com.example.app".into(), "abc_123".into()))
        );
        assert!(parse_host_grant(b"com.example.app\n").is_none());
        assert!(parse_host_grant(b"com.example.app\nbad token\n").is_none());
        assert!(parse_host_grant(b"com.example.app\nline\nsecond\n").is_none());
        assert!(parse_host_grant(b"bad package\nabc\n").is_none());
        assert!(
            parse_host_grant(
                format!("com.example\n{}\n", "a".repeat(MAX_ACTIVATION_TOKEN + 1)).as_bytes()
            )
            .is_none()
        );
    }

    #[test]
    fn host_grant_socket_grants_a_launcher_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activation.sock");
        let grants = HostGrants::default();
        let _server = HostGrantServer::start(path.clone(), grants.clone()).unwrap();
        let mut stream = UnixStream::connect(&path).unwrap();
        stream
            .write_all(b"com.example.app\nlaunch-token\n")
            .unwrap();
        let mut reply = [0; 2];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ok");
        assert_eq!(
            grants.take("com.example.app").as_deref(),
            Some("launch-token")
        );
    }

    #[test]
    fn closing_and_reconnecting_invalidate_outstanding_and_unmapped_tokens() {
        let mut tokens = Tokens::default();
        let closed = tokens.request(A).unwrap();
        tokens.remove(A);
        assert_eq!(tokens.complete(A, closed, "closed".into()), None);
        let pending = tokens.request(B).unwrap();
        tokens.complete(B, pending, "not-mapped".into());
        tokens.remove(B);
        assert_eq!(tokens.mapped(B), None);
        let disconnected = tokens.request(A).unwrap();
        tokens.clear();
        assert_eq!(
            tokens.complete(A, disconnected, "disconnected".into()),
            None
        );
        assert!(tokens.request(A).is_some());
    }
}
