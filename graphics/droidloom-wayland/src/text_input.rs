//! Headless Android IME sessions mapped to ordinary Wayland text-input-v3.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};

use super::keyboard_layout::Hint;
use super::{App, TaskObjectId};

const MAX_RECORD: usize = 16_384;
/// Wayland fractional scales are in 120ths; matches the presenter's window
/// configuration.
const SCALE_DENOMINATOR: u32 = 120;

mod panel;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Editor {
    session: u64,
    #[serde(default)]
    show_request: u64,
    task: u64,
    active: bool,
    input_type: u32,
    #[serde(default)]
    ime_options: u32,
    #[serde(default)]
    action_id: i32,
    #[serde(default)]
    surrounding: Option<String>,
    #[serde(default)]
    cursor: i32,
    #[serde(default)]
    anchor: i32,
}

impl Editor {
    fn needs_enable(&self, previous: Option<&Self>) -> bool {
        previous.is_none_or(|old| old.task != self.task || old.session != self.session)
    }

    fn same_lifecycle(&self, other: &Self) -> bool {
        self.session == other.session
            && self.show_request == other.show_request
            && self.task == other.task
            && self.active == other.active
            && self.input_type == other.input_type
            && self.ime_options == other.ime_options
            && self.action_id == other.action_id
    }
}

/// A geometry update from the authenticated Android IME. Coordinates are in
/// the Android task display (buffer) pixels: outward-rounded integers with
/// exclusive right/bottom edges. Both rectangles absent is an explicit clear.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct EditorGeometry {
    session: u64,
    task: u64,
    show_request: u64,
    field: Option<[i64; 4]>,
    caret: Option<[i64; 4]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GeometryEnvelope {
    editor_geometry_v1: EditorGeometry,
}

enum EditorRecord {
    Editor(Editor),
    Geometry(EditorGeometry),
}

/// The currently focused, mapped Android content surface a cursor rectangle
/// may describe. The App builds this only from the entered+focused surface,
/// the validated active editor, an acknowledged current configure, and the
/// surface's content area (never its CSD title bar).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GeometryTarget {
    pub(super) session: u64,
    pub(super) task: u64,
    pub(super) show_request: u64,
    pub(super) logical: (u32, u32),
    pub(super) buffer: (u32, u32),
    pub(super) scale_120: u32,
    pub(super) transform: u8,
    pub(super) configure_serial: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MappingSnapshot {
    logical: (u32, u32),
    buffer: (u32, u32),
    scale_120: u32,
    transform: u8,
    configure_serial: u32,
}

impl GeometryTarget {
    fn mapping(self) -> MappingSnapshot {
        MappingSnapshot {
            logical: self.logical,
            buffer: self.buffer,
            scale_120: self.scale_120,
            transform: self.transform,
            configure_serial: self.configure_serial,
        }
    }

    /// The buffer pixels and the surface content logical size must be the
    /// exact pair the presenter configured for this scale.
    fn is_consistent(self) -> bool {
        self.scale_120 != 0
            && self.logical.0 != 0
            && self.logical.1 != 0
            && self.buffer.0 != 0
            && self.buffer.1 != 0
            && self.configure_serial != 0
            && scaled_dimension(self.logical.0, self.scale_120) == Some(self.buffer.0)
            && scaled_dimension(self.logical.1, self.scale_120) == Some(self.buffer.1)
    }
}

fn scaled_dimension(logical: u32, scale_120: u32) -> Option<u32> {
    if scale_120 == 0 {
        return None;
    }
    let scaled = (u64::from(logical) * u64::from(scale_120)
        + u64::from(SCALE_DENOMINATOR / 2))
        / u64::from(SCALE_DENOMINATOR);
    Some(u32::try_from(scaled).ok()?.max(1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SurfaceRect {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: i32,
    pub(super) height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorUpdate {
    Set(SurfaceRect),
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelRect {
    left: u64,
    top: u64,
    right: u64,
    bottom: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppliedGeometry {
    session: u64,
    task: u64,
    show_request: u64,
    mapping: MappingSnapshot,
    rect: SurfaceRect,
}

#[derive(Default)]
struct GeometryState {
    pending: Option<EditorGeometry>,
    applied: Option<AppliedGeometry>,
}

impl GeometryState {
    fn queue(&mut self, geometry: EditorGeometry) {
        self.pending = Some(geometry);
    }

    fn reset_wayland(&mut self) {
        self.applied = None;
    }

    fn reset_all(&mut self) {
        self.applied = None;
        self.pending = None;
    }

    fn reconcile(&mut self, target: Option<GeometryTarget>) -> Option<CursorUpdate> {
        let record = self.pending.take();
        let target = target.filter(|target| target.is_consistent());
        let mut update = None;
        if let (Some(record), Some(target)) = (record.as_ref(), target.as_ref()) {
            if record.session == target.session
                && record.task == target.task
                && record.show_request == target.show_request
            {
                match resolve_geometry(record, *target) {
                    Some(rect) => {
                        let desired = AppliedGeometry {
                            session: target.session,
                            task: target.task,
                            show_request: target.show_request,
                            mapping: target.mapping(),
                            rect,
                        };
                        if self.applied.as_ref() != Some(&desired) {
                            self.applied = Some(desired);
                            update = Some(CursorUpdate::Set(rect));
                        }
                    }
                    None => {
                        if self.applied.take().is_some() {
                            update = Some(CursorUpdate::Clear);
                        }
                    }
                }
            }
            // A record for another editor/session/show request is stale and
            // cannot replace or clear the current editor's geometry.
        }
        if let Some(applied) = self.applied.as_ref() {
            let current = target.is_some_and(|target| {
                applied.session == target.session
                    && applied.task == target.task
                    && applied.show_request == target.show_request
                    && applied.mapping == target.mapping()
            });
            if !current {
                self.applied = None;
                update = Some(CursorUpdate::Clear);
            }
        }
        update
    }
}

fn valid_pixel_rect(
    [left, top, right, bottom]: [i64; 4],
    buffer: (u32, u32),
    allow_zero_width: bool,
) -> Option<PixelRect> {
    let left = u64::try_from(left).ok()?;
    let top = u64::try_from(top).ok()?;
    let right = u64::try_from(right).ok()?;
    let bottom = u64::try_from(bottom).ok()?;
    if right > u64::from(buffer.0) || bottom > u64::from(buffer.1) {
        return None;
    }
    if bottom <= top {
        return None;
    }
    if allow_zero_width {
        if right < left {
            return None;
        }
    } else if right <= left {
        return None;
    }
    Some(PixelRect {
        left,
        top,
        right,
        bottom,
    })
}

/// Android browser/WebView page containers can report the whole editable
/// page as the field. A field covering more than half the task display is not
/// a measured input box; prefer its caret when one is measured.
fn field_is_giant(field: PixelRect, buffer: (u32, u32)) -> bool {
    let area = u128::from(field.right - field.left) * u128::from(field.bottom - field.top);
    let task = u128::from(buffer.0) * u128::from(buffer.1);
    area * 2 > task
}

fn resolve_geometry(record: &EditorGeometry, target: GeometryTarget) -> Option<SurfaceRect> {
    let field = match record.field {
        Some(rect) => Some(valid_pixel_rect(rect, target.buffer, false)?),
        None => None,
    };
    let caret = match record.caret {
        Some(rect) => Some(valid_pixel_rect(rect, target.buffer, true)?),
        None => None,
    };
    let (chosen, allow_zero_width) = match (field, caret) {
        (None, None) => return None,
        (Some(field), caret) => {
            if field_is_giant(field, target.buffer) {
                (caret?, true)
            } else {
                (field, false)
            }
        }
        (None, Some(caret)) => (caret, true),
    };
    map_rect(chosen, allow_zero_width, target)
}

/// Map Android task display pixels into surface-local logical coordinates.
/// The mapping uses the whole Android content area (the surface's logical
/// size) and rounds outward so a field is never narrowed into a tap point.
fn map_rect(rect: PixelRect, allow_zero_width: bool, target: GeometryTarget) -> Option<SurfaceRect> {
    let logical_width = u128::from(target.logical.0);
    let logical_height = u128::from(target.logical.1);
    let buffer_width = u128::from(target.buffer.0);
    let buffer_height = u128::from(target.buffer.1);
    if logical_width == 0 || logical_height == 0 || buffer_width == 0 || buffer_height == 0 {
        return None;
    }
    let left = u128::from(rect.left) * logical_width / buffer_width;
    let right = if rect.right == rect.left {
        left
    } else {
        (u128::from(rect.right) * logical_width + buffer_width - 1) / buffer_width
    };
    let top = u128::from(rect.top) * logical_height / buffer_height;
    let bottom = (u128::from(rect.bottom) * logical_height + buffer_height - 1) / buffer_height;
    if right < left
        || bottom <= top
        || right > logical_width
        || bottom > logical_height
        || (!allow_zero_width && right == left)
    {
        return None;
    }
    Some(SurfaceRect {
        x: i32::try_from(left).ok()?,
        y: i32::try_from(top).ok()?,
        width: i32::try_from(right - left).ok()?,
        height: i32::try_from(bottom - top).ok()?,
    })
}

fn parse_record(line: &[u8]) -> io::Result<EditorRecord> {
    if let Ok(editor) = serde_json::from_slice::<Editor>(line) {
        return Ok(EditorRecord::Editor(editor));
    }
    let value: serde_json::Value =
        serde_json::from_slice(line).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let geometry = value
        .as_object()
        .and_then(|envelope| envelope.get("editor_geometry_v1"))
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    // serde accepts an absent Option field as None; the geometry contract
    // requires field and caret to be present, using null for "not measured".
    for key in ["session", "task", "show_request", "field", "caret"] {
        if !geometry.contains_key(key) {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let envelope: GeometryEnvelope =
        serde_json::from_value(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    Ok(EditorRecord::Geometry(envelope.editor_geometry_v1))
}

#[derive(Default, Serialize)]
struct Edit {
    session: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preedit: Option<String>,
    before: u32,
    after: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    dismiss: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    show_request: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    perform_action: Option<bool>,
}

pub(super) struct TextInput {
    listener: UnixListener,
    path: PathBuf,
    client: Option<UnixStream>,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    pub manager: Option<ZwpTextInputManagerV3>,
    pub resource: Option<ZwpTextInputV3>,
    pub entered: Option<TaskObjectId>,
    editor: Option<Editor>,
    enabled: Option<Editor>,
    serial: u32,
    lifecycle_serial: u32,
    edit: Edit,
    last_touch: Option<std::time::Instant>,
    panel_manager: Option<panel::DenialTextInputPanelManagerV1>,
    panel: Option<panel::DenialTextInputPanelV1>,
    dismissed: Option<Editor>,
    /// The host keyboard's layout, given to the input method on each
    /// connection and whenever it changes.
    keyboard_layout: Option<Hint>,
    geometry: GeometryState,
}

impl TextInput {
    pub fn remove_resource(&mut self) {
        if let Some(panel) = self.panel.take() {
            panel.destroy();
        }
        self.entered = None;
        self.geometry.reset_all();
        self.update(None);
        if let Some(resource) = self.resource.take() {
            resource.destroy();
        }
        self.serial = 0;
        self.lifecycle_serial = 0;
    }

    pub fn new(path: PathBuf, manager: Option<ZwpTextInputManagerV3>) -> io::Result<Self> {
        // The parent is the same private directory checked for the main endpoint.
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        // The host parent is 0700; the guest mounts this only in a system-owned
        // 0700 directory. The host owner may differ from Android system UID 1000.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path,
            client: None,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            manager,
            resource: None,
            entered: None,
            editor: None,
            enabled: None,
            serial: 0,
            lifecycle_serial: 0,
            edit: Edit::default(),
            last_touch: None,
            panel_manager: None,
            panel: None,
            dismissed: None,
            keyboard_layout: None,
            geometry: GeometryState::default(),
        })
    }

    pub fn bind_panel_feedback(
        &mut self,
        globals: &wayland_client::globals::GlobalList,
        qh: &QueueHandle<App>,
    ) {
        self.panel_manager = globals.bind(qh, 1..=2, ()).ok();
    }

    pub fn attach_panel_feedback(&mut self, qh: &QueueHandle<App>) {
        if let (Some(manager), Some(input)) = (&self.panel_manager, &self.resource) {
            self.panel = Some(manager.get_panel(input, qh, ()));
        }
    }

    fn serial_in_lifecycle(&self, serial: u32) -> bool {
        if self.lifecycle_serial == 0 {
            return serial == self.serial;
        }
        serial.wrapping_sub(self.lifecycle_serial)
            <= self.serial.wrapping_sub(self.lifecycle_serial)
    }

    fn dismiss(&mut self, serial: u32) {
        let Some(editor) = self.enabled.clone() else { return };
        if !self.serial_in_lifecycle(serial)
            || !self
                .editor
                .as_ref()
                .is_some_and(|current| current.same_lifecycle(&editor))
            || self
                .dismissed
                .as_ref()
                .is_some_and(|dismissed| dismissed.same_lifecycle(&editor))
        {
            return;
        }
        let session = editor.session;
        let show_request = editor.show_request;
        self.dismissed = Some(editor);
        self.edit = Edit::default();
        self.queue_edit(&Edit {
            session,
            dismiss: Some(true),
            show_request: Some(show_request),
            ..Edit::default()
        });
        if droidloom_timing::traced(droidloom_timing::Diagnostic::Input) {
            eprintln!("Droidloom host panel dismissed session={session} serial={serial}");
        }
    }

    pub fn fds(&self) -> impl Iterator<Item = (RawFd, i16)> + '_ {
        std::iter::once((self.listener.as_fd().as_raw_fd(), libc::POLLIN)).chain(
            self.client.iter().map(|client| {
                (
                    client.as_fd().as_raw_fd(),
                    libc::POLLIN
                        | if self.outgoing.is_empty() {
                            0
                        } else {
                            libc::POLLOUT
                        },
                )
            }),
        )
    }

    pub fn note_touch(&mut self) {
        self.last_touch = Some(std::time::Instant::now());
    }

    pub fn pump(&mut self) -> io::Result<()> {
        match self.listener.accept() {
            Ok((client, _)) => {
                if !framework_peer(&client)? {
                    return Ok(());
                }
                self.disconnect();
                client.set_nonblocking(true)?;
                self.client = Some(client);
                self.queue(&serde_json::json!({ "editor_geometry_v1": true }));
                self.queue_keyboard_layout();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(());
        };
        let mut bytes = [0; 4096];
        // Bounded per dispatch: text input cannot starve presentation.
        match client.read(&mut bytes) {
            Ok(0) => {
                self.disconnect();
                return Ok(());
            }
            Ok(count) => self.incoming.extend_from_slice(&bytes[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if self.incoming.len() > MAX_RECORD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while let Some(end) = self.incoming.iter().position(|byte| *byte == b'\n') {
            let record = parse_record(&self.incoming[..end])?;
            self.incoming.drain(..=end);
            match record {
                EditorRecord::Editor(editor) => self.editor = Some(editor),
                EditorRecord::Geometry(geometry) => self.geometry.queue(geometry),
            }
        }
        if !self.outgoing.is_empty() {
            match client.write(&self.outgoing) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    self.outgoing.drain(..count);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn disconnect(&mut self) {
        self.dismissed = None;
        self.client = None;
        self.editor = None;
        self.incoming.clear();
        self.outgoing.clear();
        self.edit = Edit::default();
        self.geometry.reset_all();
        self.update(None);
    }

    pub fn enabled_identity(&self) -> Option<(u64, u64, u64)> {
        self.enabled
            .as_ref()
            .map(|editor| (editor.session, editor.task, editor.show_request))
    }

    /// Applies the latest geometry update for the entered+focused surface, or
    /// clears a previous rectangle when that surface, its mapping, or the
    /// editor identity no longer matches. Geometry-only notifications commit
    /// just the cursor rectangle: they never enable/disable the input, reset
    /// an in-flight edit, or resend surrounding text.
    pub fn sync_geometry(&mut self, target: Option<GeometryTarget>) {
        if self.resource.is_none() {
            return;
        }
        let Some(update) = self.geometry.reconcile(target) else {
            return;
        };
        if self.enabled.is_none() {
            return;
        }
        let Some(resource) = self.resource.as_ref() else {
            return;
        };
        match update {
            CursorUpdate::Set(rect) => {
                resource.set_cursor_rectangle(rect.x, rect.y, rect.width, rect.height);
            }
            CursorUpdate::Clear => resource.set_cursor_rectangle(0, 0, 0, 0),
        }
        resource.commit();
        self.serial = self.serial.wrapping_add(1);
        if droidloom_timing::traced(droidloom_timing::Diagnostic::Input) {
            eprintln!(
                "Droidloom text-input geometry={} serial={}",
                match update {
                    CursorUpdate::Set(_) => "set",
                    CursorUpdate::Clear => "clear",
                },
                self.serial
            );
        }
    }

    pub fn update(&mut self, focused_task: Option<u64>) {
        let desired = self.editor.as_ref().filter(|editor| {
            editor.active
                && editor.task != 0
                && Some(editor.task) == focused_task
                && self.entered.is_some()
        }).cloned();
        if desired == self.enabled {
            return;
        }
        let previous = self.enabled.take();
        let lifecycle_changed = match (&desired, &previous) {
            (Some(next), Some(old)) => !next.same_lifecycle(old),
            _ => true,
        };
        if lifecycle_changed {
            self.edit = Edit::default();
        }
        let enabling = desired
            .as_ref()
            .is_some_and(|editor| editor.needs_enable(previous.as_ref()));
        self.enabled = desired.clone();
        let Some(resource) = &self.resource else {
            self.enabled = None;
            if desired.is_none() {
                self.geometry.reset_all();
            } else {
                self.geometry.reset_wayland();
            }
            return;
        };
        if let Some(editor) = desired.as_ref() {
            // Android reports both startInput and showSoftInput for one tap.
            // Re-enabling consumes the compositor's touch authorization twice
            // and dismisses the panel immediately. A show request refreshes
            // the existing editor, without resetting its Wayland lifecycle.
            if enabling {
                resource.enable();
            }
            let (enter, submits) =
                enter_action(editor.input_type, editor.ime_options, editor.action_id);
            let (hint, purpose) =
                content_type(editor.input_type, editor.ime_options, editor.action_id);
            resource.set_content_type(hint, purpose);
            if resource.version() >= 2 {
                let actions = if submits {
                    (zwp_text_input_v3::Action::Submit as u32)
                        .to_ne_bytes()
                        .to_vec()
                } else {
                    Vec::new()
                };
                resource.set_available_actions(actions);
            }
            if let Some(panel) = &self.panel
                && panel.version() >= 2
            {
                panel.set_enter_action(enter);
            }
            if purpose != zwp_text_input_v3::ContentPurpose::Password
                && let Some(surrounding) = editor.surrounding.as_deref()
                && valid_surrounding(surrounding, editor.cursor, editor.anchor)
            {
                resource.set_surrounding_text(surrounding.to_owned(), editor.cursor, editor.anchor);
            }
        } else {
            resource.disable();
        }
        resource.commit();
        self.serial = self.serial.wrapping_add(1);
        if lifecycle_changed {
            self.lifecycle_serial = self.serial;
        }
        // A committed enable/disable invalidates the compositor's cursor
        // rectangle. A show-request refresh keeps it until sync_geometry
        // replaces or clears it for the new lifecycle identity.
        if enabling {
            self.geometry.reset_wayland();
        } else if desired.is_none() {
            self.geometry.reset_all();
        }
        if droidloom_timing::traced(droidloom_timing::Diagnostic::Input) {
            // Control trace: identifiers and status only, never Editor text.
            eprintln!(
                "Droidloom text-input editor session={:?} task={:?} show_request={:?} active={:?} focused_task={focused_task:?} serial={} touch_age_ms={:?}",
                desired.as_ref().map(|editor| editor.session),
                desired.as_ref().map(|editor| editor.task),
                desired.as_ref().map(|editor| editor.show_request),
                desired.as_ref().map(|editor| editor.active),
                self.serial,
                self.last_touch.map(|touch| touch.elapsed().as_millis())
            );
        }
    }

    fn done(&mut self, serial: u32) {
        let mut edit = std::mem::take(&mut self.edit);
        let Some(editor) = self.enabled.as_ref() else { return };
        if !self.serial_in_lifecycle(serial)
            || !self
                .editor
                .as_ref()
                .is_some_and(|current| current.same_lifecycle(editor))
        {
            return;
        }
        if edit.commit.is_none()
            && edit.preedit.is_none()
            && edit.before == 0
            && edit.after == 0
            && edit.perform_action.is_none()
        {
            return;
        }
        edit.session = editor.session;
        self.queue_edit(&edit);
    }

    /// Android types the host keyboard in the layout Android names for it.
    pub fn set_keyboard_layout(&mut self, layout: Option<Hint>) {
        if layout.is_none() || layout == self.keyboard_layout {
            return;
        }
        self.keyboard_layout = layout;
        if self.client.is_some() {
            self.queue_keyboard_layout();
        }
    }

    fn queue_keyboard_layout(&mut self) {
        if let Some(layout) = self.keyboard_layout {
            self.queue(&serde_json::json!({
                "keyboard_layout": { "language": layout.language, "type": layout.kind }
            }));
        }
    }

    fn queue_edit(&mut self, edit: &Edit) {
        self.queue(edit);
    }

    fn queue(&mut self, record: &impl Serialize) {
        if let Ok(mut bytes) = serde_json::to_vec(record) {
            bytes.push(b'\n');
            if self.outgoing.len() + bytes.len() <= MAX_RECORD {
                self.outgoing.extend(bytes);
            } else {
                self.disconnect();
            }
        }
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn framework_peer(client: &UnixStream) -> io::Result<bool> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    // SAFETY: the socket and writable credential/length storage live for the call.
    let result = unsafe {
        libc::getsockopt(
            client.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid == 1000)
}

fn valid_surrounding(text: &str, cursor: i32, anchor: i32) -> bool {
    if text.len() > 4000 {
        return false;
    }
    let (Ok(cursor), Ok(anchor)) = (usize::try_from(cursor), usize::try_from(anchor)) else {
        return false;
    };
    cursor <= text.len()
        && anchor <= text.len()
        && text.is_char_boundary(cursor)
        && text.is_char_boundary(anchor)
}

fn enter_action(input_type: u32, ime_options: u32, action_id: i32) -> (panel::EnterAction, bool) {
    use panel::EnterAction;
    const TYPE_CLASS_TEXT: u32 = 1;
    const TYPE_TEXT_FLAG_MULTI_LINE: u32 = 0x2_0000;
    const IME_MASK_ACTION: u32 = 0xff;
    const IME_ACTION_GO: u32 = 2;
    const IME_ACTION_SEARCH: u32 = 3;
    const IME_ACTION_SEND: u32 = 4;
    const IME_ACTION_NEXT: u32 = 5;
    const IME_ACTION_DONE: u32 = 6;
    const IME_ACTION_PREVIOUS: u32 = 7;
    const IME_FLAG_NO_ENTER_ACTION: u32 = 0x4000_0000;

    // Only TYPE_TEXT_FLAG_MULTI_LINE makes an Android field multi-line;
    // TYPE_TEXT_FLAG_IME_MULTI_LINE (0x4_0000) only asks fullscreen IMEs to
    // wrap text and is commonly set on single-line search boxes.
    let multiline =
        (input_type & 0xf) == TYPE_CLASS_TEXT && (input_type & TYPE_TEXT_FLAG_MULTI_LINE) != 0;
    let no_enter_action = (ime_options & IME_FLAG_NO_ENTER_ACTION) != 0;
    if !no_enter_action {
        match ime_options & IME_MASK_ACTION {
            IME_ACTION_GO => return (EnterAction::Go, true),
            IME_ACTION_SEARCH => return (EnterAction::Search, true),
            IME_ACTION_SEND => return (EnterAction::Send, true),
            IME_ACTION_NEXT => return (EnterAction::Next, true),
            IME_ACTION_DONE => return (EnterAction::Done, true),
            IME_ACTION_PREVIOUS => return (EnterAction::Previous, true),
            _ if action_id != 0 => return (EnterAction::Done, true),
            _ => {}
        }
    }
    if multiline {
        (EnterAction::Newline, false)
    } else {
        (EnterAction::Default, false)
    }
}

fn content_type(
    input_type: u32,
    ime_options: u32,
    action_id: i32,
) -> (
    zwp_text_input_v3::ContentHint,
    zwp_text_input_v3::ContentPurpose,
) {
    use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
    let class = input_type & 0xf;
    let variation = input_type & 0xff0;
    if (class == 1 && matches!(variation, 0x80 | 0x90 | 0xe0)) || (class == 2 && variation == 0x10)
    {
        return (H::HiddenText | H::SensitiveData, P::Password);
    }
    let purpose = match (class, variation) {
        (2, _) => P::Number,
        (3, _) => P::Phone,
        (1, 0x10) => P::Url,
        (1, 0x20 | 0xd0) => P::Email,
        (1, 0x60) => P::Name,
        (4, 0x10) => P::Date,
        (4, 0x20) => P::Time,
        (4, _) => P::Datetime,
        _ => P::Normal,
    };
    let mut hint = H::empty();
    if class == 1 {
        if input_type & 0x1000 != 0 {
            hint |= H::Uppercase;
        }
        if input_type & 0x2000 != 0 {
            hint |= H::Titlecase;
        }
        if input_type & 0x4000 != 0 {
            hint |= H::AutoCapitalization;
        }
        let no_suggestions = input_type & 0x8_0000 != 0 || variation == 0xb0;
        if !no_suggestions {
            if input_type & 0x8000 != 0 || (purpose == P::Normal && input_type & 0x4000 != 0) {
                hint |= H::Spellcheck;
            }
            if input_type & 0x1_0000 != 0 {
                hint |= H::Completion;
            }
        }
        // Only mark Multiline when Enter should insert a line break rather
        // than run an explicit IME action (search, go, send, next, done).
        if enter_action(input_type, ime_options, action_id).0 == panel::EnterAction::Newline {
            hint |= H::Multiline;
        }
    }
    (hint, purpose)
}

impl Dispatch<ZwpTextInputV3, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.text_input.entered = state.task_for_surface(&surface);
                state.update_text_input();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                state.text_input.entered = None;
                state.text_input.update(None);
            }
            zwp_text_input_v3::Event::CommitString { text } => state.text_input.edit.commit = text,
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                state.text_input.edit.preedit = Some(text.unwrap_or_default());
            }
            zwp_text_input_v3::Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                state.text_input.edit.before = before_length;
                state.text_input.edit.after = after_length;
            }
            zwp_text_input_v3::Event::Action { action, .. } => {
                if action == WEnum::Value(zwp_text_input_v3::Action::Submit) {
                    state.text_input.edit.perform_action = Some(true);
                }
            }
            zwp_text_input_v3::Event::Done { serial } => state.text_input.done(serial),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(App: ignore ZwpTextInputManagerV3);

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_with(session: u64, show_request: u64, task: u64, input_type: u32) -> Editor {
        Editor {
            session,
            show_request,
            task,
            active: true,
            input_type,
            ime_options: 0,
            action_id: 0,
            surrounding: None,
            cursor: 0,
            anchor: 0,
        }
    }

    #[test]
    fn dismissal_is_session_bound_idempotent_and_does_not_submit_text() {
        let mut input = fixture();
        let editor = editor_with(8, 4, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor.clone());
        input.serial = 3;
        input.dismiss(2);
        assert!(input.outgoing.is_empty());
        input.dismiss(3);
        let message: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(message["dismiss"], true);
        assert_eq!(message["session"], 8);
        assert_eq!(message["show_request"], 4);
        assert!(message.get("commit").is_none());
        input.outgoing.clear();
        input.dismiss(3);
        assert!(input.outgoing.is_empty());
        input.editor = Some(Editor {
            show_request: 5,
            ..editor
        });
        input.dismiss(3);
        assert!(input.outgoing.is_empty());
        input.enabled = input.editor.clone();
        input.serial = 4;
        input.dismiss(4);
        assert!(!input.outgoing.is_empty());
    }

    #[test]
    fn showing_an_existing_editor_does_not_reenable_it() {
        let started = editor_with(1, 0, 10, 1);
        let shown = Editor {
            show_request: 1,
            ..started.clone()
        };
        let reshown = Editor {
            show_request: 2,
            ..started.clone()
        };
        assert!(started.needs_enable(None));
        assert_ne!(started, shown); // A fresh show still sends a state commit.
        assert!(!shown.needs_enable(Some(&started)));
        assert!(!reshown.needs_enable(Some(&shown)));
        assert!(
            Editor {
                session: 2,
                ..shown.clone()
            }
            .needs_enable(Some(&shown))
        );
        assert!(
            Editor {
                task: 11,
                ..shown.clone()
            }
            .needs_enable(Some(&shown))
        );
    }

    fn fixture() -> TextInput {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        TextInput::new(
            std::env::temp_dir().join(format!("droidloom-text-{}-{id}.sock", std::process::id())),
            None,
        )
        .unwrap()
    }

    #[test]
    fn edits_are_committed_as_one_session_bound_transaction() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor);
        input.serial = 3;
        input.edit.commit = Some("caffè 🦊".into());
        input.edit.before = 2;
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["session"], 8);
        assert_eq!(edit["commit"], "caffè 🦊");
        assert_eq!(edit["before"], 2);
    }

    #[test]
    fn surrounding_text_updates_keep_in_flight_edits_within_the_same_lifecycle() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(Editor {
            surrounding: Some("stai".into()),
            cursor: 4,
            anchor: 4,
            ..editor.clone()
        });
        input.enabled = Some(editor);
        input.lifecycle_serial = 3;
        input.serial = 5;
        input.edit.commit = Some("stain?".into());
        input.edit.before = 4;
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["commit"], "stain?");
        assert_eq!(edit["before"], 4);
        input.outgoing.clear();
        input.edit.commit = Some("stale".into());
        input.done(2);
        assert!(input.outgoing.is_empty());
    }

    #[test]
    fn old_done_or_changed_android_editor_never_receives_text() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor.clone());
        input.serial = 3;
        input.edit.commit = Some("stale".into());
        input.done(2);
        assert!(input.outgoing.is_empty());
        input.editor = Some(Editor {
            session: 9,
            ..editor
        });
        input.edit.commit = Some("wrong editor".into());
        input.done(3);
        assert!(input.outgoing.is_empty());
        input.disconnect();
        assert!(input.enabled.is_none());
    }

    #[test]
    fn fragmented_editor_records_wait_for_the_complete_message() {
        let mut input = fixture();
        let (server, mut client) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        input.client = Some(server);
        client.write_all(b"{\"session\":1,\"task\":143,").unwrap();
        input.pump().unwrap();
        assert!(input.editor.is_none());
        client
            .write_all(b"\"active\":true,\"input_type\":1}\n")
            .unwrap();
        input.pump().unwrap();
        assert_eq!(input.editor.as_ref().unwrap().task, 143);
        drop(client);
        input.pump().unwrap();
        assert!(input.editor.is_none());
    }

    #[test]
    fn android_editor_purposes_capitalization_and_password_privacy() {
        use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
        assert_eq!(content_type(0x21, 0, 0).1, P::Email);
        assert_eq!(content_type(3, 0, 0).1, P::Phone);
        assert_eq!(content_type(2, 0, 0).1, P::Number);
        assert_eq!(content_type(0x61, 0, 0), (H::empty(), P::Name));
        assert_eq!(content_type(0x2_0001, 0, 0), (H::Multiline, P::Normal));
        // TYPE_TEXT_FLAG_IME_MULTI_LINE alone does not turn a field into multiline.
        assert_eq!(content_type(0x4_0001, 0, 0), (H::empty(), P::Normal));
        assert_eq!(content_type(0x2_0002, 0, 0).0, H::empty());
        assert_eq!(
            content_type(0x2_c001, 0, 0),
            (
                H::AutoCapitalization | H::Spellcheck | H::Multiline,
                P::Normal
            )
        );
        assert_eq!(
            content_type(0x2_4001, 0, 0),
            (
                H::AutoCapitalization | H::Spellcheck | H::Multiline,
                P::Normal
            )
        );
        assert_eq!(
            content_type(0x8_4001, 0, 0),
            (H::AutoCapitalization, P::Normal)
        );
        assert_eq!(content_type(0x2001, 0, 0), (H::Titlecase, P::Normal));
        assert_eq!(content_type(0x1001, 0, 0), (H::Uppercase, P::Normal));
        assert_eq!(content_type(0x8001, 0, 0), (H::Spellcheck, P::Normal));
        assert_eq!(content_type(0x1_0001, 0, 0), (H::Completion, P::Normal));
        for value in [0x81, 0x91, 0xe1, 0x12] {
            assert_eq!(
                content_type(value, 0, 0),
                (H::HiddenText | H::SensitiveData, P::Password)
            );
        }
    }

    #[test]
    fn android_enter_actions_distinguish_search_submit_and_chat_newline() {
        use panel::EnterAction as A;
        use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
        const NO_ENTER: u32 = 0x4000_0000;

        // Search box (even with IME_MULTI_LINE or MULTI_LINE when NO_ENTER_ACTION is clear).
        assert_eq!(enter_action(0x1, 3, 0), (A::Search, true));
        assert_eq!(enter_action(0x4_0001, 3, 0), (A::Search, true));
        assert_eq!(enter_action(0x2_0001, 3, 0), (A::Search, true));
        assert_eq!(content_type(0x2_0001, 3, 0), (H::empty(), P::Normal));

        // URL / Go, Next, Done, Previous, custom action_id.
        assert_eq!(enter_action(0x11, 2, 0), (A::Go, true));
        assert_eq!(enter_action(0x1, 5, 0), (A::Next, true));
        assert_eq!(enter_action(0x1, 6, 0), (A::Done, true));
        assert_eq!(enter_action(0x1, 7, 0), (A::Previous, true));
        assert_eq!(enter_action(0x1, 0, 42), (A::Done, true));

        // Chat box with Enter-is-send disabled: MULTI_LINE + NO_ENTER_ACTION -> newline.
        assert_eq!(enter_action(0x2_0001, 4 | NO_ENTER, 0), (A::Newline, false));
        assert_eq!(
            content_type(0x2_0001, 4 | NO_ENTER, 0),
            (H::Multiline, P::Normal)
        );
        // Chat box with Enter-is-send enabled: MULTI_LINE + SEND without NO_ENTER_ACTION -> send.
        assert_eq!(enter_action(0x2_0001, 4, 0), (A::Send, true));
        assert_eq!(content_type(0x2_0001, 4, 0), (H::empty(), P::Normal));

        // Single-line editor without action (e.g. terminal) -> ordinary Enter key.
        assert_eq!(enter_action(0x1, 0, 0), (A::Default, false));
        assert_eq!(enter_action(0x1, 1, 0), (A::Default, false));
        assert_eq!(enter_action(0x1, 6 | NO_ENTER, 0), (A::Default, false));
    }

    #[test]
    fn submit_action_is_forwarded_in_done_transaction() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor);
        input.serial = 3;
        input.edit.perform_action = Some(true);
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["session"], 8);
        assert_eq!(edit["perform_action"], true);
    }

    fn target(
        session: u64,
        task: u64,
        show_request: u64,
        logical: (u32, u32),
        buffer: (u32, u32),
        scale_120: u32,
    ) -> GeometryTarget {
        GeometryTarget {
            session,
            task,
            show_request,
            logical,
            buffer,
            scale_120,
            transform: 0,
            configure_serial: 1,
        }
    }

    fn geometry(
        session: u64,
        task: u64,
        show_request: u64,
        field: Option<[i64; 4]>,
        caret: Option<[i64; 4]>,
    ) -> EditorGeometry {
        EditorGeometry {
            session,
            task,
            show_request,
            field,
            caret,
        }
    }

    #[test]
    fn old_protocol_strictness_and_geometry_envelope_are_separate() {
        let editor = br#"{"session":1,"task":143,"show_request":2,"active":true,"input_type":1}"#;
        assert!(matches!(
            parse_record(editor),
            Ok(EditorRecord::Editor(_))
        ));
        for rejected in [
            br#"{"session":1,"task":143,"active":true,"input_type":1,"extra":1}"#.as_slice(),
            br#"{"session":1,"task":143,"active":true,"input_type":1,"editor_geometry_v1":true}"#.as_slice(),
            br#"{"editor_geometry_v1":true}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":1,"task":143,"show_request":2,"field":[0,0,1,1],"caret":null,"extra":1}}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":1,"task":143,"show_request":2,"field":[0,0,1,1]}}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":1,"task":143,"show_request":2,"caret":null}}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":1,"task":143,"show_request":2,"field":[0,0,1,1]},"extra":1}"#.as_slice(),
        ] {
            assert!(
                parse_record(rejected).is_err(),
                "accepted {}",
                String::from_utf8_lossy(rejected)
            );
        }
        let record = parse_record(
            br#"{"editor_geometry_v1":{"session":1,"task":143,"show_request":2,"field":[0,0,10,10],"caret":null}}"#,
        )
        .unwrap();
        match record {
            EditorRecord::Geometry(geometry) => {
                assert_eq!(geometry.session, 1);
                assert_eq!(geometry.task, 143);
                assert_eq!(geometry.show_request, 2);
                assert_eq!(geometry.field, Some([0, 0, 10, 10]));
                assert_eq!(geometry.caret, None);
            }
            EditorRecord::Editor(_) => panic!("geometry parsed as editor"),
        }
        let cleared = parse_record(
            br#"{"editor_geometry_v1":{"session":3,"task":42,"show_request":1,"field":null,"caret":null}}"#,
        )
        .unwrap();
        assert!(matches!(cleared, EditorRecord::Geometry(_)));
        // Exact guest frame examples: field+caret, explicit clear, field-only.
        for example in [
            br#"{"editor_geometry_v1":{"session":3,"task":42,"show_request":1,"field":[48,1780,1032,1860],"caret":[540,1792,540,1848]}}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":3,"task":42,"show_request":1,"field":null,"caret":null}}"#.as_slice(),
            br#"{"editor_geometry_v1":{"session":4,"task":42,"show_request":2,"field":[48,1780,1032,1860],"caret":null}}"#.as_slice(),
        ] {
            assert!(matches!(
                parse_record(example),
                Ok(EditorRecord::Geometry(_))
            ));
        }
    }

    #[test]
    fn new_connection_announces_geometry_and_old_editor_still_parses() {
        let mut input = fixture();
        let mut client = UnixStream::connect(&input.path).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        input.pump().unwrap();
        let mut line = Vec::new();
        let mut byte = [0_u8; 1];
        while line.last() != Some(&b'\n') {
            let count = client.read(&mut byte).unwrap();
            assert_ne!(count, 0);
            line.push(byte[0]);
        }
        assert_eq!(line, b"{\"editor_geometry_v1\":true}\n");
        client
            .write_all(b"{\"session\":9,\"task\":42,\"active\":true,\"input_type\":1}\n")
            .unwrap();
        input.pump().unwrap();
        let editor = input.editor.as_ref().unwrap();
        assert_eq!((editor.session, editor.task, editor.active), (9, 42, true));
        client
            .write_all(b"{\"editor_geometry_v1\":{\"session\":9,\"task\":42,\"show_request\":0,\"field\":null,\"caret\":null}}\n")
            .unwrap();
        input.pump().unwrap();
        assert_eq!(input.editor.as_ref().unwrap().session, 9);
        assert!(input.geometry.pending.is_some());
        input.disconnect();
        assert!(input.client.is_none());
        assert!(input.geometry.pending.is_none() && input.geometry.applied.is_none());
    }

    #[test]
    fn geometry_maps_android_pixels_with_outward_rounding_and_current_scale() {
        let old = target(2, 143, 7, (400, 300), (1200, 900), 360);
        let record = geometry(2, 143, 7, Some([300, 600, 600, 660]), None);
        assert_eq!(
            resolve_geometry(&record, old),
            Some(SurfaceRect {
                x: 100,
                y: 200,
                width: 100,
                height: 20,
            })
        );
        // Same Android field under a new 2x scale maps through the new dimensions.
        let new = target(2, 143, 7, (600, 450), (1200, 900), 240);
        assert_eq!(
            resolve_geometry(&record, new),
            Some(SurfaceRect {
                x: 150,
                y: 300,
                width: 150,
                height: 30,
            })
        );
        // Outward rounding never narrows a real field into a point.
        let tiny = target(2, 143, 7, (100, 100), (300, 300), 360);
        let tiny_rect = geometry(2, 143, 7, Some([1, 1, 2, 2]), None);
        assert_eq!(
            resolve_geometry(&tiny_rect, tiny),
            Some(SurfaceRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            })
        );
        // A wide, short field spanning the keyboard seam keeps its whole width.
        let seam = target(2, 143, 7, (800, 400), (2400, 1200), 360);
        let seam_field = geometry(
            2,
            143,
            7,
            Some([0, 1100, 2400, 1139]),
            Some([1200, 1100, 1200, 1139]),
        );
        assert_eq!(
            resolve_geometry(&seam_field, seam),
            Some(SurfaceRect {
                x: 0,
                y: 366,
                width: 800,
                height: 14,
            })
        );
    }

    #[test]
    fn giant_page_containers_use_visible_caret_or_clear() {
        let t = target(2, 143, 7, (400, 300), (1200, 900), 360);
        let giant = geometry(
            2,
            143,
            7,
            Some([0, 0, 1200, 900]),
            Some([100, 200, 100, 260]),
        );
        assert_eq!(
            resolve_geometry(&giant, t),
            Some(SurfaceRect {
                x: 33,
                y: 66,
                width: 0,
                height: 21,
            })
        );
        // No measured caret: do not guess from the page-sized field.
        let giant_without_caret = geometry(2, 143, 7, Some([0, 0, 1200, 900]), None);
        assert_eq!(resolve_geometry(&giant_without_caret, t), None);
        // A measured caret alone is usable.
        let caret_only = geometry(2, 143, 7, None, Some([1199, 0, 1199, 30]));
        assert_eq!(
            resolve_geometry(&caret_only, t),
            Some(SurfaceRect {
                x: 399,
                y: 0,
                width: 0,
                height: 10,
            })
        );
        // Both absent, or an invalid supplied rectangle, clears instead of guessing.
        assert_eq!(resolve_geometry(&geometry(2, 143, 7, None, None), t), None);
        assert_eq!(
            resolve_geometry(
                &geometry(2, 143, 7, Some([0, 0, 10, 10]), Some([0, 0, 1201, 1])),
                t
            ),
            None
        );
    }

    #[test]
    fn invalid_boundaries_and_zero_width_carets_are_distinguished() {
        let t = target(2, 143, 7, (400, 300), (1200, 900), 360);
        for field in [
            [-1, 0, 10, 10],
            [0, 0, 1201, 10],
            [0, 0, 10, 901],
            [0, 0, 0, 10],
            [0, 0, 10, 0],
            [10, 0, 5, 10],
            [0, 10, 10, 5],
        ] {
            assert_eq!(
                resolve_geometry(&geometry(2, 143, 7, Some(field), None), t),
                None,
                "accepted {field:?}"
            );
        }
        // A caret may be zero-width, including exactly at the right content edge.
        let edge = geometry(2, 143, 7, None, Some([1200, 840, 1200, 870]));
        assert_eq!(
            resolve_geometry(&edge, t),
            Some(SurfaceRect {
                x: 400,
                y: 280,
                width: 0,
                height: 10,
            })
        );
        assert_eq!(
            resolve_geometry(&geometry(2, 143, 7, None, Some([10, 0, 5, 10])), t),
            None
        );
        assert_eq!(
            resolve_geometry(&geometry(2, 143, 7, None, Some([0, 10, 0, 10])), t),
            None
        );
    }

    #[test]
    fn stale_geometry_is_ignored_and_identity_mapping_or_recycle_changes_clear() {
        let base = target(2, 143, 7, (400, 300), (1200, 900), 360);
        let mut state = GeometryState::default();
        state.queue(geometry(2, 143, 7, Some([0, 0, 300, 300]), None));
        assert_eq!(
            state.reconcile(Some(base)),
            Some(CursorUpdate::Set(SurfaceRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }))
        );
        let kept = state.applied.clone();
        // A record for another session/task/show request cannot replace or clear it.
        for stale in [
            geometry(1, 143, 7, Some([300, 0, 600, 300]), None),
            geometry(2, 144, 7, Some([300, 0, 600, 300]), None),
            geometry(2, 143, 6, Some([300, 0, 600, 300]), None),
        ] {
            state.queue(stale);
            assert_eq!(state.reconcile(Some(base)), None);
            assert_eq!(state.applied, kept);
        }
        // A clear/invalid update when no cursor geometry was ever applied must
        // not emit a clearing cursor request (it would clear niri's tap fallback).
        let mut empty = GeometryState::default();
        empty.queue(geometry(2, 143, 7, None, None));
        assert_eq!(empty.reconcile(Some(base)), None);
        empty.queue(geometry(2, 143, 7, Some([0, 0, 0, 0]), None));
        assert_eq!(empty.reconcile(Some(base)), None);
        assert!(empty.applied.is_none());

        // An explicit clear for the current identity clears the applied rectangle.
        state.queue(geometry(2, 143, 7, None, None));
        assert_eq!(state.reconcile(Some(base)), Some(CursorUpdate::Clear));
        assert!(state.applied.is_none());

        // Re-apply, then every mapping/lifecycle change invalidates it.
        let apply = |state: &mut GeometryState, t: GeometryTarget| {
            state.queue(geometry(t.session, t.task, t.show_request, Some([0, 0, 300, 300]), None));
            assert!(matches!(state.reconcile(Some(t)), Some(CursorUpdate::Set(_))));
        };
        for changed in [
            None,
            Some(target(2, 143, 8, (400, 300), (1200, 900), 360)),
            Some(GeometryTarget {
                configure_serial: 2,
                ..base
            }),
            Some(GeometryTarget {
                transform: 1,
                ..base
            }),
            Some(target(2, 143, 7, (400, 300), (1200, 900), 480)),
        ] {
            apply(&mut state, base);
            assert_eq!(state.reconcile(changed), Some(CursorUpdate::Clear));
            assert!(state.applied.is_none());
        }
        // A new scale with a consistent target maps the next update with the new size.
        let new_scale = target(2, 143, 7, (600, 450), (1200, 900), 240);
        apply(&mut state, base);
        assert_eq!(state.reconcile(Some(new_scale)), Some(CursorUpdate::Clear));
        apply(&mut state, new_scale);
        assert_eq!(
            state.applied.as_ref().unwrap().rect,
            SurfaceRect {
                x: 0,
                y: 0,
                width: 150,
                height: 150,
            }
        );
        // Reset on reclamation/drop forgets both pending and applied geometry.
        state.queue(geometry(2, 143, 7, Some([0, 0, 300, 300]), None));
        state.reset_all();
        assert!(state.applied.is_none() && state.pending.is_none());
    }

    struct TestWayland;
    wayland_client::delegate_noop!(TestWayland: ignore wayland_client::protocol::wl_registry::WlRegistry);
    wayland_client::delegate_noop!(TestWayland: ignore wayland_client::protocol::wl_seat::WlSeat);
    wayland_client::delegate_noop!(TestWayland: ignore ZwpTextInputManagerV3);
    wayland_client::delegate_noop!(TestWayland: ignore ZwpTextInputV3);

    fn read_requests(
        conn: &Connection,
        peer: &mut UnixStream,
    ) -> Vec<(u32, u16, Vec<u32>)> {
        conn.flush().unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            match peer.read(&mut buffer) {
                Ok(0) => panic!("private Wayland peer closed"),
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        let word = |at| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let mut records = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let object = word(offset);
            let header = word(offset + 4);
            let size = (header >> 16) as usize;
            assert!(size >= 8 && offset + size <= bytes.len());
            let payload = (offset + 8..offset + size)
                .step_by(4)
                .map(word)
                .collect();
            records.push((object, u16::try_from(header & 0xffff).unwrap(), payload));
            offset += size;
        }
        records
    }

    fn request_opcode(name: &str) -> u16 {
        ZwpTextInputV3::interface()
            .requests
            .iter()
            .position(|request| request.name == name)
            .unwrap() as u16
    }

    fn fake_text_input() -> (Connection, UnixStream, ZwpTextInputV3) {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<TestWayland>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let seat = registry.bind::<wayland_client::protocol::wl_seat::WlSeat, _, _>(
            1,
            1,
            &qh,
            (),
        );
        let manager = registry.bind::<ZwpTextInputManagerV3, _, _>(2, 1, &qh, ());
        let text = manager.get_text_input(&seat, &qh, ());
        let _ = read_requests(&conn, &mut peer);
        (conn, peer, text)
    }

    #[test]
    fn geometry_only_commit_preserves_edit_password_privacy_and_submit() {
        let (conn, mut peer, resource) = fake_text_input();
        let mut input = fixture();
        input.resource = Some(resource.clone());
        input.entered = Some(TaskObjectId(1));
        let mut editor = Editor {
            session: 12,
            show_request: 3,
            task: 143,
            active: true,
            // TYPE_CLASS_TEXT | TYPE_TEXT_VARIATION_PASSWORD
            input_type: 0x81,
            ime_options: 0,
            action_id: 0,
            surrounding: Some("not sent for password".into()),
            cursor: 0,
            anchor: 0,
        };
        input.editor = Some(editor.clone());
        input.update(Some(143));
        assert_eq!(input.enabled.as_ref(), Some(&editor));
        let setup = read_requests(&conn, &mut peer);
        let text_id = resource.id().protocol_id();
        let enable = request_opcode("enable");
        let commit = request_opcode("commit");
        let surrounding = request_opcode("set_surrounding_text");
        assert!(setup.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == enable
        }));
        assert!(
            !setup
                .iter()
                .any(|(object, opcode, _)| *object == text_id && *opcode == surrounding),
            "password surrounding text must not be sent"
        );
        assert!(setup.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == commit
        }));

        let t = target(12, 143, 3, (400, 300), (1200, 900), 360);
        input.geometry.queue(geometry(
            12,
            143,
            3,
            Some([0, 0, 300, 300]),
            None,
        ));
        input.edit.commit = Some("typed".into());
        input.sync_geometry(Some(t));
        let cursor = request_opcode("set_cursor_rectangle");
        let disable = request_opcode("disable");
        let content = request_opcode("set_content_type");
        let geometry_requests = read_requests(&conn, &mut peer);
        assert_eq!(
            geometry_requests
                .into_iter()
                .filter(|(object, _, _)| *object == text_id)
                .collect::<Vec<_>>(),
            vec![
                (
                    text_id,
                    cursor,
                    vec![0, 0, 100, 100],
                ),
                (text_id, commit, Vec::new()),
            ]
        );
        // Geometry did not enable/disable, resend surrounding/content, drop the
        // pending edit, reset the lifecycle, or queue a guest transaction.
        assert!(input.outgoing.is_empty());
        assert_eq!(input.edit.commit.as_deref(), Some("typed"));
        assert_eq!(input.enabled, Some(editor.clone()));
        assert_eq!(input.serial, 2);
        assert_eq!(input.lifecycle_serial, 1);
        let _ = (disable, content);

        // The ordinary commit still completes after the geometry-only commit.
        input.done(2);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["session"], 12);
        assert_eq!(edit["commit"], "typed");
        input.outgoing.clear();

        // Explicit clear is its own set_cursor_rectangle(0,0,0,0) + commit.
        input.geometry.queue(geometry(12, 143, 3, None, None));
        input.sync_geometry(Some(t));
        let clear = read_requests(&conn, &mut peer);
        assert_eq!(
            clear
                .into_iter()
                .filter(|(object, _, _)| *object == text_id)
                .collect::<Vec<_>>(),
            vec![
                (text_id, cursor, vec![0, 0, 0, 0]),
                (text_id, commit, Vec::new()),
            ]
        );
        assert_eq!(input.serial, 3);
        assert_eq!(input.lifecycle_serial, 1);
        assert_eq!(input.enabled, Some(editor.clone()));

        // A non-password editor still sends surrounding on a full update, and
        // that update is followed by geometry without re-enabling it.
        editor.input_type = 1;
        editor.surrounding = Some("hello".into());
        editor.cursor = 5;
        editor.anchor = 5;
        input.editor = Some(editor.clone());
        input.update(Some(143));
        let updated = read_requests(&conn, &mut peer);
        assert!(updated.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == surrounding
        }));
        assert!(
            !updated
                .iter()
                .any(|(object, opcode, _)| *object == text_id && *opcode == enable),
            "show-request refresh must not re-enable"
        );
    }

    #[test]
    fn focus_loss_and_return_drop_geometry_and_never_apply_stale_pending() {
        let (conn, mut peer, resource) = fake_text_input();
        let mut input = fixture();
        input.resource = Some(resource.clone());
        input.entered = Some(TaskObjectId(1));
        let editor = editor_with(12, 3, 143, 1);
        input.editor = Some(editor.clone());
        let text_id = resource.id().protocol_id();
        let disable = request_opcode("disable");
        let commit = request_opcode("commit");
        let cursor = request_opcode("set_cursor_rectangle");
        input.update(Some(143));
        let _ = read_requests(&conn, &mut peer);
        let t = target(12, 143, 3, (400, 300), (1200, 900), 360);
        input.geometry.queue(geometry(
            12,
            143,
            3,
            Some([0, 0, 300, 300]),
            None,
        ));
        input.sync_geometry(Some(t));
        let set = read_requests(&conn, &mut peer);
        assert!(set.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == cursor
        }));

        // Focus loss disables the input and forgets geometry; Wayland clears it.
        input.update(None);
        let disabled = read_requests(&conn, &mut peer);
        assert!(disabled.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == disable
        }));
        assert!(disabled.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == commit
        }));
        assert!(input.enabled.is_none());
        assert!(input.geometry.applied.is_none() && input.geometry.pending.is_none());

        // A late record for the old editor cannot reach Wayland while unfocused.
        input.geometry.queue(geometry(
            12,
            143,
            3,
            Some([0, 0, 300, 300]),
            None,
        ));
        input.sync_geometry(None);
        assert!(read_requests(&conn, &mut peer).is_empty());

        // Returning focus to a new editor/session rejects the old pending
        // record and only sends the new editor's ordinary enable state.
        input.geometry.queue(geometry(
            12,
            143,
            3,
            Some([0, 0, 300, 300]),
            None,
        ));
        input.editor = Some(editor_with(13, 4, 144, 1));
        input.entered = Some(TaskObjectId(2));
        input.update(Some(144));
        input.sync_geometry(Some(target(13, 144, 4, (600, 450), (1200, 900), 240)));
        let focus_return = read_requests(&conn, &mut peer);
        assert!(focus_return.iter().any(|(object, opcode, _)| {
            *object == text_id && *opcode == commit
        }));
        assert!(
            !focus_return.iter().any(|(object, opcode, _)| {
                *object == text_id && *opcode == cursor
            }),
            "stale geometry from the old focus must not be applied"
        );
        assert!(input.geometry.applied.is_none());
    }
}
