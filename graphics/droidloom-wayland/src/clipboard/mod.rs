//! Clipboard synchronization and drag-and-drop bridging for ordinary Wayland
//! compositors and Android.
mod backend;
mod drag;
mod superdrag;
mod wire;
use backend::{Backend, Offer, OfferData, Source};
const BUILD_COMPATIBILITY: &str = "DROIDLOOM_CLIPBOARD_ABI=2;";
use crate::App;
use droidloom_denial_protocol::TaskObjectId;
use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::shm::slot::{Buffer as ShmBuffer, SlotPool};
use smithay_client_toolkit::shm::Shm;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
        unix::{
            fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
            net::{UnixDatagram, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use wayland_client::{
    Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{
        wl_data_device_manager, wl_data_offer, wl_data_source, wl_seat, wl_shm, wl_surface,
    },
};
use wire::{Blob, Clip, Description, MAX_BYTES, MAX_FILES, MAX_TEXT, Message, Received, Receiver};

const MARKER: &str = "application/x-droidloom-clipboard-";
const TEXT: &str = "text/plain;charset=utf-8";
const URI: &str = "text/uri-list";
const GNOME: &str = "x-special/gnome-copied-files";
#[derive(Clone)]
enum Outbound {
    Clip(Arc<Clip>),
    Sync(u64),
}
struct Mailbox {
    value: Mutex<(Option<Outbound>, bool)>,
    ready: Condvar,
}
impl Mailbox {
    fn new() -> Self {
        Self {
            value: Mutex::new((None, false)),
            ready: Condvar::new(),
        }
    }
    fn set(&self, v: Outbound) {
        self.value.lock().unwrap().0 = Some(v);
        self.ready.notify_one();
    }
    fn close(&self) {
        self.value.lock().unwrap().1 = true;
        self.ready.notify_all();
    }
}
enum Event {
    Native(u64, io::Result<Clip>),
    Dropped(TaskObjectId, io::Result<Clip>),
    Android(u64, Received),
    Disconnected(u64),
    DragClip(u64, io::Result<Clip>),
    DragCancel(u64, String),
    DragDisconnected(u64),
    SuperAnalyzed(String, io::Result<superdrag::Payload>),
}
struct DndOffer {
    offer: wl_data_offer::WlDataOffer,
    target: TaskObjectId,
    android_task: Option<u64>,
    selected: Vec<String>,
    /// Position in the target Android task, normalized to 0..1.
    position: (f64, f64),
    surface_size: Option<(u32, u32)>,
    /// The target belongs to Droidloom's own outgoing drag-and-drop source.
    internal: bool,
}

fn normalize_dnd_position(
    x: f64,
    y: f64,
    surface_size: Option<(u32, u32)>,
) -> (f64, f64) {
    match surface_size {
        Some((width, height)) if width > 0 && height > 0 => (
            (x / f64::from(width)).clamp(0.0, 1.0),
            (y / f64::from(height)).clamp(0.0, 1.0),
        ),
        _ => (x, y),
    }
}

pub(crate) struct PendingDrag {
    pub source_task: u64,
    pub source_object: Option<TaskObjectId>,
    pub clip: Clip,
    pub super_drag: bool,
}

struct OutgoingDrag {
    id: String,
    clip: Arc<Clip>,
    source: Option<wl_data_source::WlDataSource>,
    _icon: Option<DragIcon>,
    source_task: u64,
    source_object: Option<TaskObjectId>,
    internal_target: bool,
    target_task: Option<u64>,
    drop_sent: bool,
    wayland_finished: bool,
    super_drag: bool,
    shelf_notified: bool,
}

impl OutgoingDrag {
    fn is_super_source(&self, target: Option<TaskObjectId>, android_task: Option<u64>) -> bool {
        is_super_source_drop(
            self.super_drag,
            self.source_task,
            self.source_object,
            target,
            android_task,
        )
    }
}

fn is_super_source_drop(
    super_drag: bool,
    source_task: u64,
    source_object: Option<TaskObjectId>,
    target: Option<TaskObjectId>,
    android_task: Option<u64>,
) -> bool {
    super_drag
        && (target.is_some() && source_object == target
            || android_task.is_some_and(|task| task == source_task))
}

const TRANSFER_SHELF_TIMEOUT: Duration = Duration::from_millis(500);

/// Keep the Dux transfer shelf in external-drag standby while a drag source
/// owned by the presenter is active. `dms` IPC is synchronous and completes
/// in a few milliseconds; the bound keeps a wedged IPC from blocking Wayland.
fn transfer_shelf_drag(active: bool) -> bool {
    let action = if active { "dragBegin" } else { "dragEnd" };
    let dms = if Path::new("/usr/bin/dms").is_file() {
        "/usr/bin/dms"
    } else {
        "dms"
    };
    let mut child = match Command::new(dms)
        .args(["ipc", "call", "transferShelf", action])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("Droidloom transfer shelf: {action} launch failed: {error}");
            return false;
        }
    };
    let deadline = Instant::now() + TRANSFER_SHELF_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return true;
                }
                eprintln!("Droidloom transfer shelf: {action} exited with {status}");
                return false;
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("Droidloom transfer shelf: {action} timed out");
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(error) => {
                eprintln!("Droidloom transfer shelf: {action} wait failed: {error}");
                return false;
            }
        }
    }
}

struct DragIcon {
    surface: wl_surface::WlSurface,
    _buffer: ShmBuffer,
    _pool: SlotPool,
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

fn selected_mimes(mimes: &[String]) -> Vec<String> {
    let mut selected = Vec::new();
    if let Some(m) = [
        TEXT,
        "text/plain;charset=UTF-8",
        "UTF8_STRING",
        "text/plain",
    ]
    .into_iter()
    .find(|m| mimes.iter().any(|v| v == m))
    {
        selected.push(m.to_string());
    }
    if mimes.iter().any(|m| m == "text/html") {
        selected.push("text/html".into());
    }
    if mimes.iter().any(|m| m == URI) {
        selected.push(URI.into());
    } else if mimes.iter().any(|m| m == GNOME) {
        selected.push(GNOME.into());
    } else if let Some(m) = mimes
        .iter()
        .find(|m| m.as_str() == "image/png")
        .or_else(|| mimes.iter().find(|m| m.starts_with("image/")))
    {
        selected.push(m.clone());
    }
    selected
}
#[derive(Clone)]
struct Events {
    tx: SyncSender<Event>,
    wake: Arc<UnixDatagram>,
}
impl Events {
    fn send(&self, e: Event) {
        if self.tx.send(e).is_ok() {
            let _ = self.wake.send(&[1]);
        }
    }
}
struct Peer {
    socket: UnixStream,
    mailbox: Arc<Mailbox>,
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.mailbox.close();
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

pub(super) struct Clipboard {
    backend: Backend,
    ready: bool,
    listener: UnixListener,
    socket_path: PathBuf,
    directory: Arc<tempfile::TempDir>,
    wake: UnixDatagram,
    events: Events,
    rx: mpsc::Receiver<Event>,
    peer: Option<Peer>,
    connection: u64,
    revision: u64,
    session: String,
    generation: Arc<AtomicU64>,
    workers: Arc<AtomicUsize>,
    offer: Option<Offer>,
    source: Option<Source>,
    current: Option<Arc<Clip>>,
    publish_pending: bool,
    focused: bool,
    serial: Option<u32>,
    awaiting: Option<String>,
    pending_since: Option<Instant>,
    dnd: Option<DndOffer>,
    dnd_sequence: u64,
    paste_after_import: Option<(String, TaskObjectId, Option<(f64, f64)>)>,
    late_paste_import: Option<(String, TaskObjectId, Option<(f64, f64)>)>,
    paste_ready: Option<(TaskObjectId, Option<(f64, f64)>)>,
    drag: drag::DragBridge,
    drag_serial: Option<u32>,
    pending_drag: Option<PendingDrag>,
    outgoing: Option<OutgoingDrag>,
    retired_drags: VecDeque<(Instant, Arc<Clip>)>,
    super_candidates: HashMap<String, superdrag::Payload>,
    focus_request: Option<TaskObjectId>,
}
impl Clipboard {
    #[cfg(test)]
    pub fn test_text(&self) -> Option<&str> {
        self.current
            .as_ref()
            .and_then(|c| c.description.text.as_deref())
    }
    #[cfg(test)]
    pub fn test_publish(&mut self, text: &str) {
        self.current = Some(Arc::new(Clip {
            description: Description {
                id: "test-export".into(),
                text: Some(text.into()),
                ..Default::default()
            },
            files: vec![],
        }));
        self.publish_pending = true;
        self.focused = true;
        self.serial = Some(42);
        self.ready = true;
    }

    pub fn new(path: PathBuf, globals: &GlobalList, qh: &QueueHandle<App>) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(wire::invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        eprintln!("{BUILD_COMPATIBILITY}");
        let listener = UnixListener::bind(&path)?;
        // Private host parent and system-only guest mount provide path access;
        // system_server delegates connected FDs after authenticating SystemUI.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        listener.set_nonblocking(true)?;
        let directory = Arc::new(
            tempfile::Builder::new()
                .prefix("clipboard-")
                .tempdir_in(path.parent().unwrap())?,
        );
        let (wake, notify) = UnixDatagram::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (tx, rx) = mpsc::sync_channel(32);
        let session = fs::read_to_string("/proc/sys/kernel/random/uuid")?
            .trim()
            .replace('-', "");
        let events = Events {
            tx,
            wake: Arc::new(notify),
        };
        let drag = drag::DragBridge::new(path.with_file_name("drag.sock"))?;
        Ok(Self {
            backend: Backend::new(globals, qh),
            ready: true,
            listener,
            socket_path: path,
            directory,
            wake,
            events,
            rx,
            peer: None,
            connection: 0,
            revision: 0,
            session,
            generation: Arc::new(AtomicU64::new(0)),
            workers: Arc::new(AtomicUsize::new(0)),
            offer: None,
            source: None,
            current: None,
            publish_pending: false,
            focused: false,
            serial: None,
            awaiting: None,
            pending_since: None,
            dnd: None,
            dnd_sequence: 0,
            paste_after_import: None,
            late_paste_import: None,
            paste_ready: None,
            drag,
            drag_serial: None,
            pending_drag: None,
            outgoing: None,
            retired_drags: VecDeque::new(),
            super_candidates: HashMap::new(),
            focus_request: None,
        })
    }
    pub fn request_super_capture(&self, id: &str, task: u64, nx: f64, ny: f64) -> bool {
        self.drag.send(Message::SuperCapture {
            id: id.to_string(),
            task,
            nx,
            ny,
        })
    }
    pub fn take_super_clip(&mut self, token: &str, id: String) -> Option<wire::Clip> {
        self.super_candidates.remove(token)?.into_clip(id)
    }
    pub fn discard_super_candidate(&mut self, token: &str) {
        self.super_candidates.remove(token);
    }
    pub fn seat(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<App>) {
        self.backend.seat(seat, qh);
    }
    pub fn focus(&mut self, focused: bool) {
        self.ready = true;
        self.focused = focused;
        if !focused {
            self.serial = None;
        }
    }
    pub fn serial(&mut self, serial: u32) {
        self.ready = true;
        self.serial = Some(serial);
    }
    pub fn drag_serial(&mut self, serial: u32) {
        self.ready = true;
        self.drag_serial = Some(serial);
    }
    pub fn clear_drag_serial(&mut self) {
        self.drag_serial = None;
    }
    pub fn take_pending_drag(&mut self) -> Option<PendingDrag> {
        self.pending_drag.take()
    }
    pub fn blocked(&self) -> bool {
        self.pending_since
            .is_some_and(|s| s.elapsed() < Duration::from_secs(10))
            && self.peer.is_some()
    }
    pub fn unblock_deadline(&self) -> Option<Instant> {
        self.peer.as_ref()?;
        self.pending_since
            .map(|since| since + Duration::from_secs(10))
    }
    pub fn fds(&self) -> Vec<(RawFd, i16)> {
        let (drag_fd, drag_events) = self.drag.fd();
        vec![
            (self.listener.as_raw_fd(), libc::POLLIN),
            (self.wake.as_raw_fd(), libc::POLLIN),
            (drag_fd, drag_events),
        ]
    }
    fn id(&self) -> String {
        format!("{}-{}", self.session, self.revision)
    }
    fn outbound(&self, command: Outbound) {
        if let Some(p) = &self.peer {
            p.mailbox.set(command);
        }
    }
    fn import(&mut self, clip: Clip) {
        let clip = Arc::new(clip);
        self.awaiting = Some(clip.description.id.clone());
        self.pending_since = Some(Instant::now());
        self.current = Some(clip.clone());
        self.outbound(Outbound::Clip(clip));
    }
    pub fn selection_core(&mut self, offer: Option<Offer>) {
        if self.backend.core_selection() {
            self.selection(offer);
        } else if let Some(offer) = offer {
            offer.destroy();
        }
    }
    pub fn dnd_enter(
        &mut self,
        target: Option<TaskObjectId>,
        android_task: Option<u64>,
        serial: u32,
        offer: Option<wl_data_offer::WlDataOffer>,
        raw_x: f64,
        raw_y: f64,
        surface_size: Option<(u32, u32)>,
    ) {
        self.dnd_leave();
        let Some(offer) = offer else {
            return;
        };
        let (x, y) = normalize_dnd_position(raw_x, raw_y, surface_size);
        let mimes = offer
            .data::<OfferData>()
            .map(|data| {
                data.0
                    .lock()
                    .map(|mimes| mimes.clone())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if let Some(outgoing) = self.outgoing.as_ref() {
            // A super-drag that never leaves its source window is a canceled
            // gesture, not a drop back into the originating app. Rejecting the
            // offer here also prevents the app from receiving a synthetic drop
            // or paste that looks like a second send.
            if outgoing.is_super_source(target, android_task) {
                offer.accept(serial, None);
                offer.destroy();
                return;
            }
            let (Some(target), Some(task)) = (target, android_task) else {
                offer.accept(serial, None);
                offer.destroy();
                return;
            };
            let selected = if mimes.is_empty() {
                drag_mimes(&outgoing.clip)
            } else {
                selected_mimes(&mimes)
            };
            let Some(primary) = selected.first() else {
                offer.accept(serial, None);
                offer.destroy();
                return;
            };
            offer.accept(serial, Some(primary.clone()));
            if offer.version() >= 3 {
                let _ = offer.set_actions(
                    wl_data_device_manager::DndAction::Copy,
                    wl_data_device_manager::DndAction::Copy,
                );
            }
            let id = outgoing.id.clone();
            let super_drag = outgoing.super_drag;
            if let Some(outgoing) = self.outgoing.as_mut() {
                outgoing.internal_target = true;
                outgoing.target_task = Some(task);
            }
            self.focus_request = Some(target);
            self.dnd = Some(DndOffer {
                offer,
                target,
                android_task: Some(task),
                selected,
                position: (x, y),
                surface_size,
                internal: true,
            });
            if !super_drag {
                self.send_drag(Message::TargetHover { id, task, x, y });
            }
            return;
        }
        let Some(target) = target else {
            offer.accept(serial, None);
            offer.destroy();
            return;
        };
        let selected = selected_mimes(&mimes);
        let Some(primary) = selected.first() else {
            offer.accept(serial, None);
            offer.destroy();
            return;
        };
        offer.accept(serial, Some(primary.clone()));
        if offer.version() >= 3 {
            let _ = offer.set_actions(
                wl_data_device_manager::DndAction::Copy,
                wl_data_device_manager::DndAction::Copy,
            );
        }
        self.focus_request = Some(target);
        self.dnd = Some(DndOffer {
            offer,
            target,
            android_task,
            selected,
            position: (x, y),
            surface_size,
            internal: false,
        });
    }
    pub fn dnd_leave(&mut self) {
        if let Some(dnd) = self.dnd.take() {
            if dnd.internal {
                let outgoing = self
                    .outgoing
                    .as_ref()
                    .filter(|out| out.internal_target)
                    .map(|out| (out.id.clone(), out.super_drag));
                if let Some((id, super_drag)) = outgoing
                    && !super_drag
                {
                    self.send_drag(Message::TargetLeave { id });
                }
                if let Some(out) = self.outgoing.as_mut() {
                    out.internal_target = false;
                    out.target_task = None;
                }
            }
            dnd.offer.destroy();
        }
    }
    pub fn dnd_motion(&mut self, raw_x: f64, raw_y: f64) {
        let Some(dnd) = self.dnd.as_mut() else {
            return;
        };
        let (x, y) = normalize_dnd_position(raw_x, raw_y, dnd.surface_size);
        dnd.position = (x, y);
        let internal = dnd.internal;
        let task = dnd.android_task;
        if !internal {
            return;
        }
        let Some(task) = task else {
            return;
        };
        let Some((id, super_drag)) = self
            .outgoing
            .as_ref()
            .filter(|out| out.internal_target)
            .map(|out| (out.id.clone(), out.super_drag))
        else {
            return;
        };
        if !super_drag {
            self.send_drag(Message::TargetHover { id, task, x, y });
        }
    }
    pub fn dnd_drop(&mut self) {
        let Some(dnd) = self.dnd.take() else {
            return;
        };
        if dnd.internal {
            let outgoing = self
                .outgoing
                .as_ref()
                .map(|out| (out.id.clone(), out.super_drag, (*out.clip).clone()));
            let Some((id, super_drag, mut clip)) = outgoing else {
                let _ = dnd.offer.finish();
                dnd.offer.destroy();
                return;
            };
            if super_drag {
                let same_source = self
                    .outgoing
                    .as_ref()
                    .is_some_and(|out| out.is_super_source(Some(dnd.target), dnd.android_task));
                if !same_source && let Some(task) = dnd.android_task {
                    eprintln!(
                        "Droidloom super drop: task={task} position={:?} size={:?}",
                        dnd.position, dnd.surface_size
                    );
                    let target = dnd.target;
                    clip.description.drag_task =
                        if clip.description.blobs.is_empty() { None } else { Some(task) };
                    clip.description.drag_x = Some(dnd.position.0);
                    clip.description.drag_y = Some(dnd.position.1);
                    let clip_id = clip.description.id.clone();
                    let position = Some((dnd.position.0, dnd.position.1));
                    if clip.description.drag_task.is_some() {
                        self.paste_after_import = None;
                        self.late_paste_import = Some((clip_id, target, position));
                    } else {
                        self.paste_after_import = Some((clip_id, target, position));
                        self.late_paste_import = None;
                    }
                    self.paste_ready = None;
                    self.import(clip);
                }
            } else if let Some(task) = dnd.android_task {
                self.send_drag(Message::TargetDrop {
                    id,
                    task,
                    x: dnd.position.0,
                    y: dnd.position.1,
                });
            }
            if let Some(out) = self.outgoing.as_mut() {
                out.drop_sent = true;
                out.internal_target = false;
                out.target_task = None;
            }
            let _ = dnd.offer.finish();
            dnd.offer.destroy();
            return;
        }
        let mut pipes = Vec::new();
        for mime in &dnd.selected {
            match pipe() {
                Ok((read, write)) => {
                    let _ = dnd.offer.receive(mime.clone(), write.as_fd());
                    pipes.push((mime.clone(), read));
                }
                Err(_) => {
                    dnd.offer.destroy();
                    return;
                }
            }
        }
        if self.workers.fetch_add(1, Ordering::AcqRel) >= 8 {
            self.workers.fetch_sub(1, Ordering::AcqRel);
            dnd.offer.destroy();
            return;
        }
        self.dnd_sequence += 1;
        let desc = Description {
            id: format!("{}-dnd-{}", self.session, self.dnd_sequence),
            base: self.revision,
            drag_x: Some(dnd.position.0),
            drag_y: Some(dnd.position.1),
            ..Default::default()
        };
        let events = self.events.clone();
        let directory = self.directory.clone();
        let generation = self.generation.clone();
        let workers = self.workers.clone();
        let rev = self.revision;
        let target = dnd.target;
        let android_task = dnd.android_task;
        let offer = dnd.offer;
        spawn_background("dl-clip-drop", move || {
            let result = read_native(desc, pipes, &directory, &generation, rev).map(|mut clip| {
                // Only file/image drops use the native Android DragEvent path;
                // text drops keep the clipboard + Ctrl+V path.
                if !clip.description.blobs.is_empty() {
                    clip.description.drag_task = android_task;
                }
                clip
            });
            let _ = offer.finish();
            offer.destroy();
            workers.fetch_sub(1, Ordering::AcqRel);
            events.send(Event::Dropped(target, result));
        });
    }
    pub fn reject_drag(&self, id: &str) {
        self.send_drag(Message::DragResult {
            id: id.to_string(),
            accepted: false,
        });
    }
    fn send_drag(&self, message: Message) -> bool {
        self.drag.send(message)
    }
    pub fn start_drag_source(
        &mut self,
        pending: PendingDrag,
        origin: &wl_surface::WlSurface,
        qh: &QueueHandle<App>,
        compositor: &CompositorState,
        shm: &Shm,
    ) -> bool {
        let id = pending.clip.description.id.clone();
        if self.outgoing.is_some() {
            eprintln!("Droidloom drag-and-drop: rejecting {id}: another source is active");
            self.reject_drag(&id);
            return false;
        }
        let Some(serial) = self.drag_serial.take() else {
            eprintln!("Droidloom drag-and-drop: rejecting {id}: no input serial");
            self.reject_drag(&id);
            return false;
        };
        let super_drag = pending.super_drag;
        let source_task = pending.source_task;
        let source_object = pending.source_object;
        let clip = Arc::new(pending.clip);
        let icon = drag_icon(compositor, shm, clip.description.preview.as_deref(), qh);
        // The shelf must know about an external drag before start_drag so its
        // edge peek and input mask are ready for the first pointer entry.
        let shelf_notified = transfer_shelf_drag(true);
        let source = self.backend.start_drag(
            id.clone(),
            clip.clone(),
            origin,
            icon.as_ref().map(|icon| &icon.surface),
            serial,
            qh,
        );
        let Some(source) = source else {
            if shelf_notified {
                transfer_shelf_drag(false);
            }
            eprintln!("Droidloom drag-and-drop: rejecting {id}: core data device unavailable");
            self.reject_drag(&id);
            return false;
        };
        self.outgoing = Some(OutgoingDrag {
            id,
            clip,
            source: Some(source),
            _icon: icon,
            source_task,
            source_object,
            internal_target: false,
            target_task: None,
            drop_sent: false,
            wayland_finished: false,
            super_drag,
            shelf_notified,
        });
        true
    }
    pub fn drag_source_finished(&mut self, id: &str, accepted: bool) -> bool {
        let Some(out) = self.outgoing.as_mut() else {
            return false;
        };
        if out.id != id {
            return false;
        }
        out.wayland_finished = true;
        if out.shelf_notified {
            out.shelf_notified = false;
            transfer_shelf_drag(false);
        }
        let internal = out.internal_target;
        let dropped = out.drop_sent;
        if !internal && !dropped {
            self.send_drag(Message::DragResult {
                id: id.to_string(),
                accepted,
            });
        }
        self.prune_outgoing();
        true
    }
    fn prune_outgoing(&mut self) {
        if self
            .outgoing
            .as_ref()
            .is_some_and(|out| out.wayland_finished)
            && let Some(mut out) = self.outgoing.take()
        {
            self.retired_drags
                .push_back((Instant::now(), out.clip.clone()));
            if let Some(source) = out.source.take() {
                source.destroy();
            }
        }
    }
    fn cancel_outgoing(&mut self) {
        if let Some(mut out) = self.outgoing.take() {
            if out.shelf_notified {
                out.shelf_notified = false;
                transfer_shelf_drag(false);
            }
            self.retired_drags
                .push_back((Instant::now(), out.clip.clone()));
            if let Some(source) = out.source.take() {
                source.destroy();
            }
        }
        if let Some(dnd) = self.dnd.take() {
            dnd.offer.destroy();
        }
    }
    pub fn selection(&mut self, offer: Option<Offer>) {
        self.ready = true;
        if let Some(old) = self.offer.take() {
            old.destroy();
        }
        let mimes = offer.as_ref().map(Offer::mimes).unwrap_or_default();
        if self
            .current
            .as_ref()
            .is_some_and(|c| mimes.contains(&format!("{MARKER}{}", c.description.id)))
        {
            self.offer = offer;
            return;
        }
        // A compositor echo of our explicit clear must not generate a new clear.
        if offer.is_none() && self.current.as_ref().is_some_and(|c| c.description.empty()) {
            return;
        }
        self.revision += 1;
        self.generation.store(self.revision, Ordering::Release);
        self.publish_pending = false;
        self.awaiting = None;
        self.paste_after_import = None;
        self.late_paste_import = None;
        self.paste_ready = None;
        self.pending_since = Some(Instant::now());
        self.outbound(Outbound::Sync(self.revision));
        let desc = Description {
            id: self.id(),
            base: self.revision,
            ..Default::default()
        };
        let Some(offer) = offer else {
            self.import(Clip {
                description: desc,
                files: vec![],
            });
            return;
        };
        let selected = selected_mimes(&mimes);
        if selected.is_empty() {
            self.offer = Some(offer);
            self.import(Clip {
                description: desc,
                files: vec![],
            });
            return;
        }
        if self.workers.fetch_add(1, Ordering::AcqRel) >= 8 {
            self.workers.fetch_sub(1, Ordering::AcqRel);
            self.offer = Some(offer);
            self.pending_since = None;
            return;
        }
        let mut pipes = Vec::new();
        for mime in selected {
            match pipe() {
                Ok((read, write)) => {
                    offer.receive(&mime, write.as_fd());
                    pipes.push((mime, read));
                }
                Err(_) => {
                    self.workers.fetch_sub(1, Ordering::AcqRel);
                    self.pending_since = None;
                    self.offer = Some(offer);
                    return;
                }
            }
        }
        self.offer = Some(offer);
        let events = self.events.clone();
        let directory = self.directory.clone();
        let generation = self.generation.clone();
        let workers = self.workers.clone();
        let rev = self.revision;
        spawn_background("dl-clip-native", move || {
            let result = read_native(desc, pipes, &directory, &generation, rev);
            workers.fetch_sub(1, Ordering::AcqRel);
            events.send(Event::Native(rev, result));
        });
    }
    pub fn take_paste_target(&mut self) -> Option<(TaskObjectId, Option<(f64, f64)>)> {
        self.paste_ready.take()
    }
    pub fn take_focus_request(&mut self) -> Option<TaskObjectId> {
        self.focus_request.take()
    }
    pub fn notify_ready(&mut self, descriptors: &[libc::pollfd]) {
        let fds = self.fds();
        if descriptors
            .iter()
            .any(|p| p.revents != 0 && fds.iter().any(|(fd, _)| *fd == p.fd))
        {
            self.ready = true;
        }
    }
    pub fn pump(&mut self, qh: &QueueHandle<App>) {
        if !self.ready {
            return;
        }
        self.ready = false;
        while self
            .retired_drags
            .front()
            .is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(60))
        {
            self.retired_drags.pop_front();
        }
        self.drag.pump(&self.events, &self.directory);
        while let Ok((socket, _)) = self.listener.accept() {
            if !framework_peer(&socket).unwrap_or(false) {
                continue;
            }
            self.peer = None;
            self.connection += 1;
            let connection = self.connection;
            let mailbox = Arc::new(Mailbox::new());
            let Ok(mut input) = socket.try_clone() else {
                continue;
            };
            let Ok(mut output) = socket.try_clone() else {
                continue;
            };
            let events = self.events.clone();
            let dir = self.directory.clone();
            let close = socket.try_clone().unwrap();
            spawn_background("dl-clip-read", move || {
                let mut reader = Receiver::new(dir.path().into());
                let mut hello = false;
                loop {
                    match reader.read(&mut input) {
                        Ok(Some(Received::Message(Message::Hello { abi: wire::ABI })))
                            if !hello =>
                        {
                            hello = true
                        }
                        Ok(Some(event)) if hello => events.send(Event::Android(connection, event)),
                        Ok(None) if hello => {}
                        _ => break,
                    }
                }
                let _ = close.shutdown(std::net::Shutdown::Both);
                events.send(Event::Disconnected(connection));
            });
            let pending = mailbox.clone();
            let close = socket.try_clone().unwrap();
            spawn_background("dl-clip-write", move || {
                let mut result =
                    wire::send_message(&mut output, &Message::Hello { abi: wire::ABI });
                while result.is_ok() {
                    let mut state = pending.value.lock().unwrap();
                    while state.0.is_none() && !state.1 {
                        state = pending.ready.wait(state).unwrap();
                    }
                    if state.1 {
                        break;
                    }
                    let next = state.0.take().unwrap();
                    drop(state);
                    result = match next {
                        Outbound::Clip(c) => wire::send_clip(&mut output, &c),
                        Outbound::Sync(revision) => {
                            wire::send_message(&mut output, &Message::Sync { revision })
                        }
                    };
                }
                let _ = close.shutdown(std::net::Shutdown::Both);
            });
            self.peer = Some(Peer { socket, mailbox });
            if let Some(c) = &self.current {
                self.outbound(Outbound::Clip(c.clone()));
            } else {
                self.outbound(Outbound::Sync(self.revision));
            }
            eprintln!("Droidloom clipboard: Android connected");
        }
        let mut bytes = [0; 128];
        while self.wake.recv(&mut bytes).is_ok() {}
        for _ in 0..64 {
            let Ok(event) = self.rx.try_recv() else {
                break;
            };
            match event {
                Event::Native(rev, Ok(clip)) if rev == self.revision => self.import(clip),
                Event::Native(rev, Err(_)) if rev == self.revision => {
                    self.pending_since = None;
                    eprintln!("Droidloom clipboard: source transfer failed or exceeded limits");
                }
                Event::Dropped(target, Ok(clip)) => {
                    // File/image drops carry their Android task id and are
                    // delivered as a native DragEvent by ClipboardBridge; image
                    // drops that the target never reads may request a deferred
                    // Ctrl+V, while plain text drops paste after the ack.
                    let id = clip.description.id.clone();
                    let position = clip.description.drag_x.zip(clip.description.drag_y);
                    if clip.description.drag_task.is_some() {
                        self.paste_after_import = None;
                        self.late_paste_import = Some((id, target, position));
                    } else {
                        self.paste_after_import = Some((id, target, position));
                        self.late_paste_import = None;
                    }
                    self.paste_ready = None;
                    self.import(clip);
                }
                Event::Dropped(_, Err(_)) => {
                    eprintln!("Droidloom drag-and-drop: transfer failed or exceeded limits");
                }
                Event::Android(connection, Received::Clip(mut clip))
                    if connection == self.connection =>
                {
                    if clip.description.base != self.revision {
                        self.outbound(Outbound::Sync(self.revision));
                        continue;
                    }
                    self.revision += 1;
                    self.generation.store(self.revision, Ordering::Release);
                    clip.description.base = self.revision;
                    self.awaiting = None;
                    self.paste_after_import = None;
                    self.late_paste_import = None;
                    self.paste_ready = None;
                    self.pending_since = None;
                    self.current = Some(Arc::new(clip));
                    self.publish_pending = true;
                    self.outbound(Outbound::Sync(self.revision));
                }
                Event::Android(connection, Received::Message(Message::Ack { id }))
                    if connection == self.connection =>
                {
                    if self.awaiting.as_ref() == Some(&id) {
                        self.awaiting = None;
                        self.pending_since = None;
                        if let Some((pending, target, position)) = self.paste_after_import.take()
                            && pending == id
                        {
                            self.paste_ready = Some((target, position));
                        }
                    }
                }
                Event::Android(connection, Received::Message(Message::PasteAfterDrop { id }))
                    if connection == self.connection =>
                {
                    if self
                        .late_paste_import
                        .as_ref()
                        .is_some_and(|(pending, _, _)| pending == &id)
                        && let Some((_, target, position)) = self.late_paste_import.take()
                    {
                        self.paste_ready = Some((target, position));
                    }
                }
                Event::Disconnected(connection) if connection == self.connection => {
                    self.peer = None;
                    self.awaiting = None;
                    self.paste_after_import = None;
                    self.late_paste_import = None;
                    self.paste_ready = None;
                    self.pending_since = None;
                    eprintln!("Droidloom clipboard: Android disconnected");
                }
                Event::SuperAnalyzed(token, Ok(payload)) => {
                    if self.super_candidates.len() >= 8 {
                        self.super_candidates.clear();
                    }
                    self.super_candidates.insert(token, payload);
                }
                Event::SuperAnalyzed(_, Err(error)) => {
                    eprintln!("Droidloom super drag: screenshot analysis failed: {error}");
                }
                Event::DragClip(connection, Ok(clip))
                    if connection == self.drag.connection()
                        && clip.description.id.starts_with("super-shot-") =>
                {
                    let token = clip.description.id["super-shot-".len()..].to_string();
                    if token.is_empty() || clip.files.is_empty() || clip.files.len() > 2 {
                        continue;
                    }
                    let metadata = clip.description.text.clone().unwrap_or_default();
                    let parsed = serde_json::from_str::<serde_json::Value>(&metadata).ok();
                    let nx = parsed
                        .as_ref()
                        .and_then(|value| value.get("nx"))
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.5);
                    let ny = parsed
                        .as_ref()
                        .and_then(|value| value.get("ny"))
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.5);
                    let hint = parsed.as_ref().and_then(|value| {
                        let kind = value
                            .get("hint")
                            .and_then(|item| item.as_str())
                            .unwrap_or("")
                            .to_string();
                        let text = value
                            .get("hintText")
                            .and_then(|item| item.as_str())
                            .map(str::to_owned);
                        let exact_text = value
                            .get("exactText")
                            .and_then(|item| item.as_str())
                            .map(str::to_owned);
                        let bounds = value.get("hintBounds").and_then(|item| item.as_array()).and_then(
                            |items| {
                                let values: Vec<f64> = items
                                    .iter()
                                    .filter_map(|entry| entry.as_f64())
                                    .collect();
                                (values.len() == 4)
                                    .then(|| (values[0], values[1], values[2], values[3]))
                            },
                        );
                        if kind.is_empty() && exact_text.is_none() {
                            return None;
                        }
                        Some(superdrag::Hint {
                            kind,
                            text,
                            exact_text,
                            bounds,
                        })
                    });
                    let exact_image = parsed.as_ref().is_some_and(|value| {
                        value.get("exactImage").and_then(|item| item.as_bool()).unwrap_or(false)
                    });
                    let mut exact_payload = None;
                    if exact_image && clip.files.len() >= 2 {
                        let name = parsed
                            .as_ref()
                            .and_then(|value| value.get("exactName"))
                            .and_then(|item| item.as_str())
                            .unwrap_or("super-image.png")
                            .to_owned();
                        let mime = parsed
                            .as_ref()
                            .and_then(|value| value.get("exactMime"))
                            .and_then(|item| item.as_str())
                            .unwrap_or("image/png")
                            .to_owned();
                        let preview = parsed
                            .as_ref()
                            .and_then(|value| value.get("exactPreview"))
                            .and_then(|item| item.as_str())
                            .map(str::to_owned);
                        if let Some(payload) = superdrag::exact_image(
                            clip.files[1].clone(),
                            name,
                            mime,
                            preview,
                        ) {
                            exact_payload = Some(payload);
                        } else {
                            eprintln!("Droidloom super drag: exact image invalid, using screenshot");
                        }
                    }
                    if let Some(payload) = exact_payload {
                        let events = self.events.clone();
                        events.send(Event::SuperAnalyzed(token, Ok(payload)));
                        continue;
                    }
                    let screenshot = clip.files[0].clone();
                    let directory = self.directory.path().to_path_buf();
                    let events = self.events.clone();
                    spawn_background("dl-super-analyze", move || {
                        let result = superdrag::analyze(&screenshot, nx, ny, &directory, hint);
                        events.send(Event::SuperAnalyzed(token, result));
                    });
                }
                Event::DragClip(connection, Ok(clip))
                    if connection == self.drag.connection() =>
                {
                    let id = clip.description.id.clone();
                    let Some(source_task) = clip.description.source_task else {
                        self.reject_drag(&id);
                        continue;
                    };
                    if self.outgoing.is_some() {
                        self.reject_drag(&id);
                        continue;
                    }
                    if let Some(old) = self.pending_drag.replace(PendingDrag {
                        source_task,
                        source_object: None,
                        clip,
                        super_drag: false,
                    }) {
                        self.reject_drag(&old.clip.description.id);
                    }
                }
                Event::DragClip(connection, Err(_))
                    if connection == self.drag.connection() =>
                {
                    eprintln!("Droidloom drag-and-drop: Android drag transfer failed");
                }
                Event::DragCancel(connection, id)
                    if connection == self.drag.connection() =>
                {
                    if self
                        .pending_drag
                        .as_ref()
                        .is_some_and(|pending| pending.clip.description.id == id)
                    {
                        self.pending_drag = None;
                    }
                    if self
                        .outgoing
                        .as_ref()
                        .is_some_and(|outgoing| outgoing.id == id)
                    {
                        self.cancel_outgoing();
                    }
                }
                Event::DragDisconnected(connection)
                    if connection == self.drag.connection() =>
                {
                    self.drag.disconnect(connection);
                    self.pending_drag = None;
                    self.cancel_outgoing();
                    self.super_candidates.clear();
                    eprintln!("Droidloom drag-and-drop: Android drag channel disconnected");
                }
                _ => {}
            }
        }
        if self.publish_pending
            && (self.backend.background() || (self.focused && self.serial.is_some()))
        {
            if let Some(c) = &self.current {
                let new = self.backend.publish(c.clone(), self.serial, qh);
                if let Some(old) = self.source.replace_opt(new) {
                    old.destroy();
                }
            }
            self.publish_pending = false;
        }
    }
    pub fn send_offer(&self, clip: Arc<Clip>, mime: String, fd: OwnedFd) {
        if self.workers.fetch_add(1, Ordering::AcqRel) >= 8 {
            self.workers.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let workers = self.workers.clone();
        spawn_background("dl-clip-offer", move || {
            let _ = write_offer(&clip, &mime, fd);
            workers.fetch_sub(1, Ordering::AcqRel);
        });
    }
}
// Option::replace with an optional incoming value.
trait ReplaceOption<T> {
    fn replace_opt(&mut self, value: Option<T>) -> Option<T>;
}
impl<T> ReplaceOption<T> for Option<T> {
    fn replace_opt(&mut self, value: Option<T>) -> Option<T> {
        std::mem::replace(self, value)
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        self.generation.store(u64::MAX, Ordering::Release);
        self.peer = None;
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn pipe() -> io::Result<(File, File)> {
    let mut fds = [-1; 2];
    // SAFETY: storage holds exactly the two output descriptors; both are owned below.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    use std::os::fd::FromRawFd;
    // SAFETY: successful pipe2 produced two fresh descriptors.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}
fn framework_peer(s: &UnixStream) -> io::Result<bool> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: !0,
        gid: !0,
    };
    let mut size = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: valid socket, writable credential storage, and matching length.
    if unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut size,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid == 1000)
}
/// Drains every pipe at once: a source writes the types in its own order and
/// blocks on a full pipe, so reading one type to its end before the next
/// stalled both sides (a browser froze copying an image, issue 109).
fn read_pipes(
    pipes: Vec<(String, File)>,
    directory: &tempfile::TempDir,
    generation: &AtomicU64,
    rev: u64,
) -> io::Result<Vec<(String, tempfile::NamedTempFile, u64)>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut reads = Vec::with_capacity(pipes.len());
    for (mime, input) in pipes {
        let temp = tempfile::NamedTempFile::new_in(directory.path())?;
        reads.push((mime, Some(input), temp, 0u64));
    }
    let mut buffer = [0; 65536];
    loop {
        if generation.load(Ordering::Acquire) != rev || Instant::now() > deadline {
            return Err(wire::invalid());
        }
        let mut polls: Vec<_> = reads
            .iter()
            .filter_map(|(_, input, _, _)| input.as_ref())
            .map(|input| libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        if polls.is_empty() {
            break;
        }
        // SAFETY: valid pollfds of the given count, no retained pointer.
        let ready = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, 100) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        for poll in polls.iter().filter(|p| p.revents != 0) {
            let (mime, input, temp, size) = reads
                .iter_mut()
                .find(|(_, input, _, _)| input.as_ref().is_some_and(|i| i.as_raw_fd() == poll.fd))
                .expect("polled pipe");
            let n = input.as_mut().expect("open pipe").read(&mut buffer)?;
            if n == 0 {
                *input = None;
                continue;
            }
            *size += n as u64;
            let limit = if mime.starts_with("image/") {
                MAX_BYTES
            } else {
                MAX_TEXT as u64
            };
            if *size > limit {
                return Err(wire::invalid());
            }
            temp.write_all(&buffer[..n])?;
        }
    }
    Ok(reads
        .into_iter()
        .map(|(mime, _, temp, size)| (mime, temp, size))
        .collect())
}
fn read_native(
    mut desc: Description,
    pipes: Vec<(String, File)>,
    directory: &tempfile::TempDir,
    generation: &AtomicU64,
    rev: u64,
) -> io::Result<Clip> {
    let mut files = vec![];
    let mut total = 0;
    for (mime, temp, size) in read_pipes(pipes, directory, generation, rev)? {
        if mime.starts_with("image/") {
            desc.blobs.push(Blob {
                mime: mime.clone(),
                name: format!("clipboard.{}", mime.strip_prefix("image/").unwrap_or("bin")),
                size,
            });
            files.push(Arc::new(temp));
            total += size;
        } else {
            let text = fs::read_to_string(temp.path())?;
            if mime == URI || mime == GNOME {
                let mut urls = vec![];
                for line in text
                    .lines()
                    .filter(|l| !l.is_empty() && !l.starts_with('#') && *l != "copy" && *l != "cut")
                {
                    if generation.load(Ordering::Acquire) != rev {
                        return Err(wire::invalid());
                    }
                    let url = url::Url::parse(line).map_err(|_| wire::invalid())?;
                    if url.scheme() != "file" {
                        urls.push(line);
                        continue;
                    }
                    let path = url.to_file_path().map_err(|_| wire::invalid())?;
                    let mut input = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&path)?;
                    let meta = input.metadata()?;
                    if !meta.is_file()
                        || meta.len() > MAX_BYTES - total
                        || desc.blobs.len() >= MAX_FILES
                    {
                        return Err(wire::invalid());
                    }
                    let name =
                        wire::safe_name(&path.file_name().unwrap_or_default().to_string_lossy());
                    let mut f = tempfile::Builder::new()
                        .prefix("clip-")
                        .suffix(&format!("-{name}"))
                        .tempfile_in(directory.path())?;
                    let count = io::copy(&mut (&mut input).take(MAX_BYTES - total + 1), &mut f)?;
                    total += count;
                    if total > MAX_BYTES {
                        return Err(wire::invalid());
                    }
                    let mime = match path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "png" => "image/png",
                        "jpg" | "jpeg" => "image/jpeg",
                        "gif" => "image/gif",
                        "webp" => "image/webp",
                        "txt" => "text/plain",
                        "pdf" => "application/pdf",
                        _ => "application/octet-stream",
                    };
                    desc.blobs.push(Blob {
                        mime: mime.into(),
                        name,
                        size: count,
                    });
                    files.push(Arc::new(f));
                }
                if desc.text.is_none() && !urls.is_empty() {
                    desc.text = Some(urls.join("\n"));
                }
            } else if mime == "text/html" {
                desc.html = Some(text);
            } else {
                desc.text = Some(text);
            }
        }
    }
    desc.validate()?;
    Ok(Clip {
        description: desc,
        files,
    })
}
pub fn mimes(c: &Clip) -> Vec<String> {
    let mut v = vec![format!("{MARKER}{}", c.description.id)];
    if c.description.text.is_some() {
        v.extend([TEXT.into(), "text/plain".into(), "UTF8_STRING".into()]);
    }
    if c.description.html.is_some() {
        v.push("text/html".into());
    }
    if !c.files.is_empty() {
        v.push(URI.into());
        v.push(GNOME.into());
        if c.files.len() == 1 && c.description.blobs[0].mime.starts_with("image/") {
            v.push(c.description.blobs[0].mime.clone());
        }
    }
    v
}
pub(super) fn drag_mimes(c: &Clip) -> Vec<String> {
    let mut v = Vec::new();
    if c.description.text.is_some() {
        v.extend([TEXT.into(), "text/plain".into(), "UTF8_STRING".into()]);
    }
    if c.description.html.is_some() {
        v.push("text/html".into());
    }
    if !c.files.is_empty() {
        v.push(URI.into());
        v.push(GNOME.into());
        if c.files.len() == 1 && c.description.blobs[0].mime.starts_with("image/") {
            v.push(c.description.blobs[0].mime.clone());
        }
    }
    v
}
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut accumulator = 0_u32;
    let mut bits = 0_u32;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    Some(out)
}
fn fallback_drag_icon() -> (u32, u32, Vec<u8>) {
    const SIZE: u32 = 72;
    let mut rgba = vec![0_u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance > center {
                continue;
            }
            let i = ((y * SIZE + x) * 4) as usize;
            let (r, g, b, a) = if distance > center - 3.0 {
                (255, 255, 255, 255)
            } else {
                (52, 120, 246, 255)
            };
            rgba[i..i + 4].copy_from_slice(&[r, g, b, a]);
        }
    }
    (SIZE, SIZE, rgba)
}
#[cfg(test)]
fn drag_icon(
    _compositor: &CompositorState,
    _shm: &Shm,
    _preview: Option<&str>,
    _qh: &QueueHandle<App>,
) -> Option<DragIcon> {
    None
}
#[cfg(not(test))]
fn drag_icon(
    compositor: &CompositorState,
    shm: &Shm,
    preview: Option<&str>,
    qh: &QueueHandle<App>,
) -> Option<DragIcon> {
    let decoded = preview
        .and_then(decode_base64)
        .and_then(|bytes| crate::icon_png::decode(&bytes));
    let (width, height, rgba) = match decoded {
        Some((width, height, rgba)) if width > 0 && height > 0 && width <= 256 && height <= 256 => {
            (width, height, rgba)
        }
        _ => fallback_drag_icon(),
    };
    let pixels = (width as usize).checked_mul(height as usize)?;
    if rgba.len() < pixels.checked_mul(4)? {
        return None;
    }
    let mut pool = match SlotPool::new(pixels.checked_mul(4)?, shm) {
        Ok(pool) => pool,
        Err(error) => {
            eprintln!("Droidloom drag icon: pool error {error:?}");
            return None;
        }
    };
    let (buffer, canvas) = match pool.create_buffer(
        width as i32,
        height as i32,
        (width as i32).checked_mul(4)?,
        wl_shm::Format::Argb8888,
    ) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("Droidloom drag icon: buffer error {error:?}");
            return None;
        }
    };
    for i in 0..pixels {
        let r = u32::from(rgba[i * 4]);
        let g = u32::from(rgba[i * 4 + 1]);
        let b = u32::from(rgba[i * 4 + 2]);
        let a = u32::from(rgba[i * 4 + 3]);
        canvas[i * 4] = ((b * a + 127) / 255) as u8;
        canvas[i * 4 + 1] = ((g * a + 127) / 255) as u8;
        canvas[i * 4 + 2] = ((r * a + 127) / 255) as u8;
        canvas[i * 4 + 3] = a as u8;
    }
    let surface = compositor.create_surface(qh);
    surface.attach(Some(buffer.wl_buffer()), 0, 0);
    surface.damage(0, 0, width as i32, height as i32);
    surface.commit();
    Some(DragIcon {
        surface,
        _buffer: buffer,
        _pool: pool,
    })
}
fn write_offer(c: &Clip, mime: &str, fd: OwnedFd) -> io::Result<()> {
    let mut out = File::from(fd);
    let flags = unsafe { libc::fcntl(out.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(out.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut input: Box<dyn Read> = if mime == "text/html" {
        Box::new(io::Cursor::new(
            c.description.html.clone().unwrap_or_default().into_bytes(),
        ))
    } else if mime == URI || mime == GNOME {
        let urls: Vec<_> = c
            .files
            .iter()
            .map(|f| url::Url::from_file_path(f.path()).unwrap().to_string())
            .collect();
        let text = if mime == GNOME {
            format!("copy\n{}\n", urls.join("\n"))
        } else {
            format!("{}\r\n", urls.join("\r\n"))
        };
        Box::new(io::Cursor::new(text.into_bytes()))
    } else if mime.starts_with(MARKER) {
        Box::new(io::Cursor::new(c.description.id.as_bytes().to_vec()))
    } else if mime.starts_with("image/")
        && c.files.len() == 1
        && c.description.blobs[0].mime == mime
    {
        Box::new(File::open(c.files[0].path())?)
    } else if [TEXT, "text/plain", "UTF8_STRING"].contains(&mime) {
        Box::new(io::Cursor::new(
            c.description.text.clone().unwrap_or_default().into_bytes(),
        ))
    } else {
        return Err(wire::invalid());
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        let mut pending = &buf[..n];
        while !pending.is_empty() {
            if Instant::now() > deadline {
                return Err(wire::invalid());
            }
            match out.write(pending) {
                Ok(0) => return Err(wire::invalid()),
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut p = libc::pollfd {
                        fd: out.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(&raw mut p, 1, 100);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input(dir: &tempfile::TempDir, bytes: &[u8]) -> File {
        let mut f = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        f.write_all(bytes).unwrap();
        f.reopen().unwrap()
    }
    #[test]
    fn native_text_html_and_file_urls_preserve_content_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a file #é.txt");
        fs::write(&path, b"file contents\0\xff").unwrap();
        let list = format!("{}\r\n", url::Url::from_file_path(&path).unwrap());
        let pipes = vec![
            (TEXT.into(), input(&dir, "héllo 世界\n".as_bytes())),
            ("text/html".into(), input(&dir, b"<b>hello</b>")),
            (URI.into(), input(&dir, list.as_bytes())),
        ];
        let desc = Description {
            id: "test-1".into(),
            base: 1,
            ..Default::default()
        };
        let clip = read_native(desc, pipes, &dir, &AtomicU64::new(1), 1).unwrap();
        assert_eq!(clip.description.text.as_deref(), Some("héllo 世界\n"));
        assert_eq!(clip.description.html.as_deref(), Some("<b>hello</b>"));
        assert_eq!(clip.description.blobs[0].name, "a file #é.txt");
        assert_eq!(
            fs::read(clip.files[0].path()).unwrap(),
            b"file contents\0\xff"
        );
    }
    #[test]
    fn a_source_writing_the_image_before_the_text_does_not_stall() {
        let dir = tempfile::tempdir().unwrap();
        let (text_read, mut text_write) = pipe().unwrap();
        let (image_read, mut image_write) = pipe().unwrap();
        // Larger than a pipe holds: the source blocks until it is read.
        let image = vec![7u8; 1 << 20];
        let expected = image.clone();
        let source = std::thread::spawn(move || {
            image_write.write_all(&image).unwrap();
            drop(image_write);
            text_write.write_all(b"caption").unwrap();
        });
        let pipes = vec![(TEXT.into(), text_read), ("image/png".into(), image_read)];
        let desc = Description {
            id: "test-1".into(),
            base: 1,
            ..Default::default()
        };
        let started = Instant::now();
        let clip = read_native(desc, pipes, &dir, &AtomicU64::new(1), 1).unwrap();
        source.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(clip.description.text.as_deref(), Some("caption"));
        assert_eq!(fs::read(clip.files[0].path()).unwrap(), expected);
    }
    #[test]
    fn superseded_transfer_and_special_files_never_publish() {
        let dir = tempfile::tempdir().unwrap();
        let desc = Description {
            id: "test-1".into(),
            base: 1,
            ..Default::default()
        };
        assert!(
            read_native(
                desc.clone(),
                vec![(TEXT.into(), input(&dir, b"old"))],
                &dir,
                &AtomicU64::new(2),
                1
            )
            .is_err()
        );
        assert!(
            read_native(
                desc,
                vec![(URI.into(), input(&dir, b"file:///dev/zero\r\n"))],
                &dir,
                &AtomicU64::new(1),
                1
            )
            .is_err()
        );
    }
    #[test]
    fn drag_payloads_choose_text_file_and_image_mimes_like_clipboard() {
        assert_eq!(
            selected_mimes(&[
                TEXT.into(),
                "text/plain".into(),
                "text/html".into(),
                URI.into(),
            ]),
            vec![TEXT.to_string(), "text/html".to_string(), URI.to_string()]
        );
        assert_eq!(
            selected_mimes(&[URI.into(), GNOME.into(), "image/png".into()]),
            vec![URI.to_string()]
        );
        assert_eq!(
            selected_mimes(&["image/jpeg".into(), "image/png".into()]),
            vec!["image/png".to_string()]
        );
        assert!(selected_mimes(&["application/octet-stream".into()]).is_empty());
    }

    #[test]
    fn super_drag_over_its_source_window_is_canceled() {
        let source = TaskObjectId(7);
        assert!(is_super_source_drop(
            true,
            42,
            Some(source),
            Some(source),
            Some(42)
        ));
        assert!(is_super_source_drop(true, 42, Some(source), None, Some(42)));
        assert!(!is_super_source_drop(
            true,
            42,
            Some(source),
            Some(TaskObjectId(8)),
            Some(43)
        ));
        assert!(!is_super_source_drop(
            false,
            42,
            None,
            Some(source),
            Some(42)
        ));
    }

    #[test]
    fn replacing_queued_clipboard_work_keeps_only_latest() {
        let mailbox = Mailbox::new();
        for i in 0..1000 {
            mailbox.set(Outbound::Sync(i));
        }
        let state = mailbox.value.lock().unwrap();
        assert!(matches!(state.0, Some(Outbound::Sync(999))));
    }
}

fn spawn_background<F>(name: &str, work: F) -> std::thread::JoinHandle<()>
where
    F: FnOnce() + Send + 'static,
{
    droidloom_cpu_placement::spawn(name, droidloom_cpu_placement::Role::Background, work)
        .expect("spawn clipboard worker")
}
