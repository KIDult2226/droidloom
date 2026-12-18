//! The title bar of a window on a compositor that draws none, such as GNOME's.
//!
//! It hangs above the window's surface, which stays the Android app's alone:
//! buffers, layers and direct scanout are the same as under a titlebar the
//! compositor draws.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use droidloom_denial_protocol::TaskObjectId;
use droidloom_window_policy::LogicalSize;
use sctk_adwaita::{AdwaitaFrame, FrameConfig};
use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::reexports::csd_frame::{
    CursorIcon, DecorationsFrame, FrameAction, FrameClick, ResizeEdge, WindowManagerCapabilities,
};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, BTN_RIGHT, PointerData, PointerEvent, PointerEventKind, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchData;
use smithay_client_toolkit::seat::SeatError;
use smithay_client_toolkit::shell::xdg::XdgSurface;
use smithay_client_toolkit::shell::xdg::window::{Window, WindowConfigure};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_pointer, wl_seat, wl_shm, wl_subsurface, wl_surface, wl_touch};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_toplevel;

use crate::App;

/// glibc 2.43 gave `acosf` a new version, and a program linked to it starts on
/// no older system. The title bar's drawing is all that calls it.
#[unsafe(no_mangle)]
extern "C" fn acosf(value: f32) -> f32 {
    f64::from(value).acos() as f32
}

use droidloom_denial_protocol::{InputEvent, KeyAction};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::Buffer as SlotBuffer;

/// Android lays a hardware keyboard out from evdev codes, so this route carries
/// evdev: KEY_BACK is 158. (4 is KEY_3 and would type a digit.)
const KEY_BACK: u32 = 158;
/// The button's size in logical pixels, both as a surface and as a hit box.
pub(super) const BACK_SIZE: f64 = 32.0;
/// How far a press may drift outside the box before it is a drag, not a tap.
pub(super) const SLOP: f64 = 4.0;

/// Where the button is placed, in the *content* surface's coordinates: the
/// frame draws the title bar above the content, at a negative y.
pub(super) fn back_origin(location: (i32, i32)) -> (i32, i32) {
    let (x, y) = location;
    (x + 32, y + 2) // Clear the compositor's 30px touch-resize corner.
}

/// Who owns the current press. One owner at a time: a second finger or the
/// pointer cannot take a press over, and only the owner can release it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Pointer,
    Touch(i32),
}

/// What the caller does with an event it routed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ButtonAction {
    /// Not the button's: hand it on (title bar, or Android).
    Pass,
    /// The button's: do nothing else.
    Consume,
    /// The button's and the press finished on it: send one KEY_BACK pair.
    SendBack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerKind {
    Enter,
    Motion,
    Leave,
    Press,
    Release,
    Other,
}

/// Everything the button decides, in one place, so the dispatch itself can be
/// tested: positions are local to the button's surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ButtonEvent {
    Pointer { kind: PointerKind, at: (f64, f64), on_button: bool, left: bool, focused: bool },
    /// A contact that is not ours went down: the press cancels, nothing sends.
    OtherContact,
    /// `others` counts the contacts already down elsewhere in the same gesture.
    TouchDown { id: i32, at: (f64, f64), on_button: bool, others: usize },
    TouchMotion { id: i32, at: (f64, f64) },
    TouchUp { id: i32 },
    TouchCancel,
}

/// The press state machine plus its event dispatch, in the button surface's own
/// coordinates. Pointer and touch positions for this subsurface arrive local to
/// it (`0..BACK_SIZE`), never in parent coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct PressState {
    visible: bool,
    armed: bool,
    owner: Option<Owner>,
    last: (f64, f64),
}

fn inside_local((x, y): (f64, f64)) -> bool {
    x >= 0.0 && y >= 0.0 && x < BACK_SIZE && y < BACK_SIZE
}

fn within_slop(at: (f64, f64)) -> bool {
    let (x, y) = at;
    x >= -SLOP && y >= -SLOP && x < BACK_SIZE + SLOP && y < BACK_SIZE + SLOP
}

impl PressState {
    /// A hidden button (fullscreen, no title bar) cannot arm, and hiding drops
    /// the press: nothing left to release and nothing to re-show.
    pub(super) fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.armed = false;
            self.owner = None;
        }
    }

    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    pub(super) fn armed(&self) -> bool {
        self.armed
    }

    fn owns(&self, owner: Owner) -> bool {
        self.owner == Some(owner)
    }

    /// Start a press, unless one is already owned: a second finger or the
    /// pointer must never replace it.
    fn press(&mut self, at: (f64, f64), owner: Owner) -> bool {
        if !self.visible || self.owner.is_some() || !inside_local(at) {
            return false;
        }
        self.armed = true;
        self.owner = Some(owner);
        self.last = at;
        true
    }

    fn moved(&mut self, at: (f64, f64)) {
        self.last = at;
        if self.armed && !within_slop(at) {
            self.armed = false;
        }
    }

    /// Only the owner releases, and only sends if the press stayed on the box.
    fn release(&mut self, owner: Owner, at: Option<(f64, f64)>) -> bool {
        if !self.owns(owner) {
            return false;
        }
        if let Some(at) = at {
            self.last = at;
        }
        let send = self.armed && inside_local(self.last);
        self.armed = false;
        self.owner = None;
        send
    }

    /// End the press but keep the owner: its release still belongs here and
    /// must be consumed, never forwarded and never sent.
    fn cancel(&mut self) {
        self.armed = false;
    }

    /// A cancelled stream leaves nothing behind.
    fn forget(&mut self) {
        self.armed = false;
        self.owner = None;
    }

    /// The dispatch. Positions are the event's, i.e. the button's local space.
    pub(super) fn dispatch(&mut self, event: ButtonEvent) -> ButtonAction {
        match event {
            ButtonEvent::Pointer { kind, at, on_button, left, focused } => {
                if self.owns(Owner::Pointer) {
                    // Held: the pointer belongs to us wherever it goes. Another
                    // button's press or release must not end the primary press.
                    return match kind {
                        PointerKind::Motion => {
                            self.moved(at);
                            ButtonAction::Consume
                        }
                        PointerKind::Leave => {
                            self.forget();
                            ButtonAction::Consume
                        }
                        PointerKind::Release if !left => ButtonAction::Consume,
                        PointerKind::Press if !left => ButtonAction::Consume,
                        PointerKind::Release => {
                            // Off our surface the coordinates belong to another
                            // surface; they cannot prove the press stayed here.
                            if !on_button {
                                self.forget();
                                return ButtonAction::Consume;
                            }
                            let send = focused && self.release(Owner::Pointer, Some(at));
                            if send { ButtonAction::SendBack } else { ButtonAction::Consume }
                        }
                        _ => ButtonAction::Consume,
                    };
                }
                if !on_button {
                    return ButtonAction::Pass;
                }
                match kind {
                    PointerKind::Press if left => {
                        // An unfocused window never arms: Android would deliver
                        // the key to whatever is focused instead.
                        if focused {
                            self.press(at, Owner::Pointer);
                        }
                        ButtonAction::Consume
                    }
                    PointerKind::Release => {
                        if left && focused && self.release(Owner::Pointer, Some(at)) {
                            ButtonAction::SendBack
                        } else {
                            ButtonAction::Consume
                        }
                    }
                    PointerKind::Other => ButtonAction::Pass,
                    _ => ButtonAction::Consume,
                }
            }
            ButtonEvent::TouchDown { id, at, on_button, others } => {
                if !on_button {
                    return ButtonAction::Pass;
                }
                if self.owner.is_some() || others > 0 {
                    // A second contact in one gesture never replaces the press
                    // and never sends BACK: the pending press is cancelled.
                    self.cancel();
                    return ButtonAction::Consume;
                }
                self.press(at, Owner::Touch(id));
                ButtonAction::Consume
            }
            ButtonEvent::OtherContact => {
                if self.owner.is_some() {
                    self.cancel();
                    ButtonAction::Consume
                } else {
                    ButtonAction::Pass
                }
            }
            ButtonEvent::TouchMotion { id, at } => {
                if self.owns(Owner::Touch(id)) {
                    self.moved(at);
                    ButtonAction::Consume
                } else {
                    // Ordinary title-bar motion is not ours to swallow.
                    ButtonAction::Pass
                }
            }
            ButtonEvent::TouchUp { id } => {
                if self.owns(Owner::Touch(id)) {
                    if self.release(Owner::Touch(id), None) {
                        ButtonAction::SendBack
                    } else {
                        ButtonAction::Consume
                    }
                } else {
                    ButtonAction::Pass
                }
            }
            ButtonEvent::TouchCancel => {
                let owned = self.owner.is_some();
                self.forget();
                if owned { ButtonAction::Consume } else { ButtonAction::Pass }
            }
        }
    }
}


/// Contacts swallowed so a two-finger gesture never reaches Android; their
/// releases must be swallowed too, or the app would see unpaired contacts.
#[derive(Default)]
pub(super) struct ContactGate {
    swallowed: std::collections::BTreeSet<i32>,
}

impl ContactGate {
    pub(super) fn swallow(&mut self, id: i32) {
        self.swallowed.insert(id);
    }

    /// True when this id was swallowed and is being ended now.
    pub(super) fn take(&mut self, id: i32) -> bool {
        self.swallowed.remove(&id)
    }

    pub(super) fn clear(&mut self) {
        self.swallowed.clear();
    }
}

/// One window's back button: a shm subsurface over the title bar's left edge.
pub(super) struct BackButton {
    surface: wl_surface::WlSurface,
    /// Kept alive: dropping it would destroy the button's surface.
    _subsurface: wl_subsurface::WlSubsurface,
    pool: SlotPool,
    faces: Option<(SlotBuffer, SlotBuffer)>,
    scale: u32,
    shown: bool,
    state: PressState,
}

impl BackButton {
    fn create(
        window: &Window,
        shm: &Shm,
        qh: &QueueHandle<App>,
        subcompositor: &SubcompositorState,
    ) -> Option<Self> {
        let side = BACK_SIZE as usize * 4;
        let pool = SlotPool::new(side * side * 4 * 2, shm).ok()?;
        let parent = window.wl_surface().clone();
        let (subsurface, surface) = subcompositor.create_subsurface(parent, qh);
        subsurface.set_desync();
        Some(Self {
            surface,
            _subsurface: subsurface,
            pool,
            faces: None,
            scale: 0,
            shown: false,
            state: PressState::default(),
        })
    }

    /// Follow the frame: position from the frame's location (parent space),
    /// visibility from the title bar's height.
    pub(super) fn place(&mut self, location: (i32, i32), title_height: u32, scale: u32) {
        let (x, y) = back_origin(location);
        self._subsurface.set_position(x, y);
        self.state.set_visible(title_height > 0);
        self.ensure(scale);
        self.refresh();
    }

    fn ensure(&mut self, scale: u32) {
        let scale = scale.clamp(1, 4);
        if self.faces.is_some() && self.scale == scale {
            return;
        }
        let side = BACK_SIZE as i32 * scale as i32;
        let stride = side * 4;
        let Ok((normal, canvas)) =
            self.pool.create_buffer(side, side, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };
        paint(canvas, side as usize, stride as usize, false);
        let Ok((pressed, canvas)) =
            self.pool.create_buffer(side, side, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };
        paint(canvas, side as usize, stride as usize, true);
        self.surface.set_buffer_scale(scale as i32);
        let old = self.faces.replace((normal, pressed));
        self.scale = scale;
        self.shown = false;
        self.refresh();
        drop(old);
    }

    /// Draw what the state says: nothing while hidden, the pressed face while
    /// armed, the idle face otherwise.
    fn refresh(&mut self) {
        if !self.state.visible() {
            if self.shown {
                self.surface.attach(None, 0, 0);
                self.surface.commit();
                self.shown = false;
            }
            return;
        }
        let Some((normal, pressed)) = self.faces.as_ref() else {
            return;
        };
        let buffer = if self.state.armed() { pressed } else { normal };
        let side = BACK_SIZE as i32 * self.scale as i32;
        self.surface.attach(Some(buffer.wl_buffer()), 0, 0);
        self.surface.damage_buffer(0, 0, side, side);
        self.surface.commit();
        self.shown = true;
    }

    /// The one entry point for events routed here; also repaints.
    pub(super) fn dispatch(&mut self, event: ButtonEvent) -> ButtonAction {
        let action = self.state.dispatch(event);
        self.refresh();
        action
    }

    /// Whether the pointer holds the press on this button.
    pub(super) fn owns_pointer(&self) -> bool {
        self.state.owner == Some(Owner::Pointer)
    }

    /// Whether that finger started a press on this button.
    pub(super) fn owns_finger(&self, id: i32) -> bool {
        self.state.owner == Some(Owner::Touch(id))
    }
}

/// A left-pointing chevron on a transparent face; the pressed face is filled.
fn paint(canvas: &mut [u8], side: usize, stride: usize, pressed: bool) {
    for y in 0..side {
        for x in 0..side {
            let offset = y * stride + x * 4;
            if offset + 3 >= canvas.len() {
                continue;
            }
            let fill = if pressed { [0x40, 0x40, 0x40, 0x66] } else { [0, 0, 0, 0] };
            canvas[offset..offset + 4].copy_from_slice(&fill);
        }
    }
    let unit = side as f64 / BACK_SIZE as f64;
    let cx = side as f64 / 2.0 - 3.0 * unit;
    let cy = side as f64 / 2.0;
    let arm = 6.0 * unit;
    let thickness = (2.2 * unit).max(1.6);
    for step in 0..=48 {
        let t = step as f64 / 48.0;
        splat(canvas, side, stride, cx + t * arm, cy - t * arm, thickness);
        splat(canvas, side, stride, cx + t * arm, cy + t * arm, thickness);
    }
}

fn splat(canvas: &mut [u8], side: usize, stride: usize, x: f64, y: f64, radius: f64) {
    let r = radius.ceil() as i32;
    for dy in -r..=r {
        for dx in -r..=r {
            if (dx * dx + dy * dy) as f64 > radius * radius {
                continue;
            }
            let px = x.round() as i32 + dx;
            let py = y.round() as i32 + dy;
            if px < 0 || py < 0 || px as usize >= side || py as usize >= side {
                continue;
            }
            let offset = py as usize * stride + px as usize * 4;
            if offset + 3 < canvas.len() {
                canvas[offset..offset + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
            }
        }
    }
}
/// Present only where the compositor has no xdg-decoration.
pub struct TitleBars {
    compositor: Arc<CompositorState>,
    subcompositor: Arc<SubcompositorState>,
    pointer: Option<ThemedPointer>,
    /// The window whose title bar or border the pointer is on.
    hovered: Option<TaskObjectId>,
    /// The window whose back button holds the pointer press, until it ends.
    back_pressed: Option<TaskObjectId>,
    /// Contacts swallowed so a two-finger gesture never reaches Android.
    swallowed: ContactGate,
    /// The finger on a title bar, and its window.
    pub(super) touched: Option<(i32, TaskObjectId)>,
}

impl TitleBars {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<App>) -> Option<Self> {
        let compositor = CompositorState::bind(globals, qh).ok()?;
        let subcompositor =
            SubcompositorState::bind(compositor.wl_compositor().clone(), globals, qh).ok()?;
        Some(Self {
            compositor: Arc::new(compositor),
            subcompositor: Arc::new(subcompositor),
            pointer: None,
            hovered: None,
            back_pressed: None,
            swallowed: ContactGate::default(),
            touched: None,
        })
    }

    pub fn create(
        &self,
        window: &Window,
        shm: &Shm,
        title: &str,
        qh: &QueueHandle<App>,
    ) -> Option<TitleBar> {
        let mut frame = AdwaitaFrame::new(
            window,
            shm,
            self.compositor.clone(),
            self.subcompositor.clone(),
            qh.clone(),
            FrameConfig::auto(),
        )
        .inspect_err(|error| eprintln!("Droidloom: no title bar: {error}"))
        .ok()?;
        frame.set_title(title);
        let back = BackButton::create(window, shm, qh, &self.subcompositor);
        Some(TitleBar { frame, capabilities: None, shown: None, back })
    }
}

pub struct TitleBar {
    frame: AdwaitaFrame<App>,
    capabilities: Option<WindowManagerCapabilities>,
    /// The content size and scale the frame was laid out for.
    shown: Option<(LogicalSize, u32)>,
    /// The back button at the title bar's left, when one could be made.
    back: Option<BackButton>,
}

impl TitleBar {
    /// What is left for Android of a size the compositor gave the window.
    pub fn content(&mut self, configure: &WindowConfigure) -> (Option<u32>, Option<u32>) {
        // sctk-adwaita rebuilds the buttons with zero offsets on every update.
        // Preserve their hit boxes on focus changes. A real capability change
        // needs resize() to lay them out again, even at the same size and scale.
        if self.capabilities != Some(configure.capabilities) {
            self.frame.update_wm_capabilities(configure.capabilities);
            self.capabilities = Some(configure.capabilities);
            self.shown = None;
        }
        self.frame.update_state(configure.state);
        let (width, height) = configure.new_size;
        let height = height.map(|height| self.frame.subtract_borders(NonZeroU32::MIN, height).1);
        (
            width.map(NonZeroU32::get),
            height.map(|height| height.map_or(1, NonZeroU32::get)),
        )
    }

    pub fn bounds(&self, (width, height): (u32, u32)) -> (u32, u32) {
        let (_, title) = self.frame.add_borders(0, 0);
        (width, height.saturating_sub(title).max(1))
    }

    /// Fit the content. The window's next frame applies it.
    pub fn fit(&mut self, window: &Window, size: LogicalSize, scale_120: u32) {
        if self.shown != Some((size, scale_120)) {
            let (Some(width), Some(height)) =
                (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            else {
                return;
            };
            self.shown = Some((size, scale_120));
            self.frame.set_scaling_factor(f64::from(scale_120) / 120.0);
            self.frame.resize(width, height);
        }
        let (x, y) = self.frame.location();
        let (width, height) = self.frame.add_borders(size.width, size.height);
        window
            .xdg_surface()
            .set_window_geometry(x, y, width.cast_signed(), height.cast_signed());
        self.place_back();
        self.redraw();
    }

    fn redraw(&mut self) {
        if self.shown.is_some() && self.frame.is_dirty() {
            self.frame.draw();
        }
    }

    /// Keep the button on the title bar: its origin is the frame's (a negative y
    /// above the content), and a zero title height means it must not show.
    fn place_back(&mut self) {
        let location = self.frame.location();
        let (_, title) = self.frame.add_borders(0, 0);
        let scale = self.shown.map_or(1, |(_, scale_120)| {
            (scale_120 as f64 / 120.0).round().max(1.0) as u32
        });
        if let Some(back) = &mut self.back {
            back.place(location, title, scale);
        }
    }
}

impl App {
    /// A title bar needs pointer shapes, for its edges.
    pub(super) fn open_pointer(
        &mut self,
        qh: &QueueHandle<Self>,
        seat: &wl_seat::WlSeat,
    ) -> Result<wl_pointer::WlPointer, SeatError> {
        let Some(bars) = &mut self.title_bars else {
            return self.seat_state.get_pointer(qh, seat);
        };
        let themed = self.seat_state.get_pointer_with_theme(
            qh,
            seat,
            self.shm.wl_shm(),
            self.compositor.create_surface(qh),
            ThemeSpec::System,
        )?;
        let pointer = themed.pointer().clone();
        bars.pointer = Some(themed);
        Ok(pointer)
    }

    pub(super) fn forget_title_bar_pointer(&mut self) {
        if let Some(bars) = &mut self.title_bars {
            bars.pointer = None;
            bars.hovered = None;
        }
    }

    fn set_pointer_shape(&self, conn: &Connection, icon: CursorIcon) {
        if let Some(pointer) = self.title_bars.as_ref().and_then(|bars| bars.pointer.as_ref()) {
            // A theme without the shape leaves the pointer as it is.
            let _ = pointer.set_cursor(conn, icon);
        }
    }

    /// The window whose title bar or border `surface` is, told where it is pointed at.
    fn title_bar_at(
        &mut self,
        surface: &wl_surface::WlSurface,
        (x, y): (f64, f64),
    ) -> Option<(TaskObjectId, CursorIcon)> {
        let id = surface.id();
        self.tasks.iter_mut().find_map(|(object, task)| {
            let bar = task.title_bar.as_mut()?;
            let icon = bar.frame.click_point_moved(Duration::ZERO, &id, x, y)?;
            bar.redraw();
            Some((*object, icon))
        })
    }

    /// Whether the event was a title bar's, and not for Android.
    pub(super) fn title_bar_event(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        event: &PointerEvent,
    ) -> bool {
        if self.back_pointer(event, conn) {
            return true;
        }
        let Some(hovered) = self.title_bars.as_ref().map(|bars| bars.hovered) else {
            return false;
        };
        let (button, time, serial, pressed) = match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                let entered = matches!(event.kind, PointerEventKind::Enter { .. });
                if !entered && hovered.is_none() {
                    return false;
                }
                let found = self.title_bar_at(&event.surface, event.position);
                if entered || found.is_some() {
                    let icon = found.map_or(CursorIcon::Default, |(_, icon)| icon);
                    self.set_pointer_shape(conn, icon);
                }
                self.title_bars.as_mut().expect("checked").hovered = found.map(|found| found.0);
                return found.is_some();
            }
            PointerEventKind::Leave { .. } => {
                let Some(object) = hovered else { return false };
                self.title_bars.as_mut().expect("checked").hovered = None;
                if let Some(bar) = self.title_bar(object) {
                    bar.frame.click_point_left();
                    bar.redraw();
                }
                return true;
            }
            PointerEventKind::Press { button, time, serial } => (button, time, serial, true),
            PointerEventKind::Release { button, time, serial } => (button, time, serial, false),
            PointerEventKind::Axis { .. } => return hovered.is_some(),
        };
        let Some(object) = hovered else { return false };
        let click = match button {
            BTN_LEFT => FrameClick::Normal,
            BTN_RIGHT => FrameClick::Alternate,
            _ => return true,
        };
        let Some(seat) = pointer.data::<PointerData>().map(PointerData::seat) else {
            return true;
        };
        self.click_title_bar(conn, qh, object, seat, serial, (click, time, pressed));
        true
    }

    /// Whether the finger went down on a title bar.
    pub(super) fn title_bar_touched(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        touch: &wl_touch::WlTouch,
        surface: &wl_surface::WlSurface,
        (serial, time, id): (u32, u32, i32),
        position: (f64, f64),
        others: usize,
    ) -> bool {
        if self.title_bars.is_none() {
            return false;
        }
        if let Some(object) = self.back_object_of(surface)
            && let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut())
        {
            let action = back.dispatch(ButtonEvent::TouchDown {
                id,
                at: position,
                on_button: true,
                others,
            });
            if action == ButtonAction::Pass {
                return false;
            }
            self.title_bars.as_mut().expect("checked").touched = Some((id, object));
            return true;
        }
        let Some((object, _)) = self.title_bar_at(surface, position) else {
            return false;
        };
        self.title_bars.as_mut().expect("checked").touched = Some((id, object));
        if let Some(data) = touch.data::<TouchData>() {
            let click = (FrameClick::Normal, time, true);
            self.click_title_bar(conn, qh, object, data.seat(), serial, click);
        }
        true
    }

    /// Whether the finger that went up had gone down on a title bar.
    pub(super) fn title_bar_released(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        touch: &wl_touch::WlTouch,
        (serial, time, id): (u32, u32, i32),
    ) -> bool {
        let Some((_, object)) = self
            .title_bars
            .as_mut()
            .and_then(|bars| bars.touched.take_if(|(finger, _)| *finger == id))
        else {
            return false;
        };
        if let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut()) {
            match back.dispatch(ButtonEvent::TouchUp { id }) {
                ButtonAction::Pass => {}
                ButtonAction::Consume => return true,
                ButtonAction::SendBack => {
                    self.release_back(object, time, crate::input_time::Device::Touch);
                    return true;
                }
            }
        }
        if let Some(data) = touch.data::<TouchData>() {
            let click = (FrameClick::Normal, time, false);
            self.click_title_bar(conn, qh, object, data.seat(), serial, click);
        }
        if let Some(bar) = self.title_bar(object) {
            bar.frame.click_point_left();
            bar.redraw();
        }
        true
    }

    fn title_bar(&mut self, object: TaskObjectId) -> Option<&mut TitleBar> {
        self.tasks.get_mut(&object)?.title_bar.as_mut()
    }

    /// The task whose back button draws on `surface`.
    pub(super) fn back_object_of(&self, surface: &wl_surface::WlSurface) -> Option<TaskObjectId> {
        let id = surface.id();
        self.tasks.iter().find_map(|(object, task)| {
            let back = task.title_bar.as_ref()?.back.as_ref()?;
            (back.surface.id() == id).then_some(*object)
        })
    }

    /// Send BACK to exactly this window's task, and only while it is focused:
    /// Android delivers keys to the focused window, so an unfocused press would
    /// otherwise land in another app. The key record carries evdev codes.
    fn release_back(&mut self, object: TaskObjectId, time: u32, device: crate::input_time::Device) {
        if self.focused != Some(object) {
            return;
        }
        let Ok(timestamp) = self.input_time(device, time) else {
            return;
        };
        for action in [KeyAction::Down, KeyAction::Up] {
            let event = InputEvent::Key { action, keycode: KEY_BACK, repeat: 0 };
            if let Err(error) = self.send_input(object, event, timestamp) {
                self.fail(&error);
            }
        }
    }

    /// Pointer events routed to a back button, including the press it holds
    /// across surfaces until the release. True when consumed.
    fn back_pointer(&mut self, event: &PointerEvent, conn: &Connection) -> bool {
        let on_surface = self.back_object_of(&event.surface);
        let held = self.title_bars.as_ref().and_then(|bars| bars.back_pressed);
        let Some(object) = held.or(on_surface) else {
            return false;
        };
        let kind = match event.kind {
            PointerEventKind::Enter { .. } => PointerKind::Enter,
            PointerEventKind::Motion { .. } => PointerKind::Motion,
            PointerEventKind::Leave { .. } => PointerKind::Leave,
            PointerEventKind::Press { .. } => PointerKind::Press,
            PointerEventKind::Release { .. } => PointerKind::Release,
            PointerEventKind::Axis { .. } => PointerKind::Other,
        };
        let left = matches!(
            event.kind,
            PointerEventKind::Press { button, .. } | PointerEventKind::Release { button, .. }
                if button == BTN_LEFT
        );
        let focused = self.focused == Some(object);
        let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut()) else {
            return false;
        };
        let action = back.dispatch(ButtonEvent::Pointer {
            kind,
            at: event.position,
            on_button: on_surface == Some(object),
            left,
            focused,
        });
        let holds_pointer = self
            .title_bar(object)
            .and_then(|bar| bar.back.as_ref())
            .is_some_and(|back| back.owns_pointer());
        if let Some(bars) = self.title_bars.as_mut() {
            bars.back_pressed = if holds_pointer { Some(object) } else { None };
        }
        match action {
            ButtonAction::Pass => false,
            ButtonAction::Consume => {
                if matches!(event.kind, PointerEventKind::Enter { .. }) {
                    self.set_pointer_shape(conn, CursorIcon::Pointer);
                }
                true
            }
            ButtonAction::SendBack => {
                let time = match event.kind {
                    PointerEventKind::Release { time, .. } => time,
                    _ => 0,
                };
                self.release_back(object, time, crate::input_time::Device::Pointer);
                true
            }
        }
    }

    /// Touch motion on the armed back button: a drag cancels the press.
    pub(super) fn back_touch_moved(&mut self, id: i32, position: (f64, f64)) -> bool {
        let Some(object) = self
            .title_bars
            .as_ref()
            .and_then(|bars| bars.touched)
            .filter(|(finger, _)| *finger == id)
            .map(|(_, object)| object)
        else {
            return false;
        };
        let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut()) else {
            return false;
        };
        back.dispatch(ButtonEvent::TouchMotion { id, at: position }) != ButtonAction::Pass
    }

    /// Whether a finger that started on a back button is still down.
    pub(super) fn back_owns_touch(&self) -> bool {
        self.title_bars
            .as_ref()
            .and_then(|bars| bars.touched)
            .is_some_and(|(id, object)| {
                self.tasks
                    .get(&object)
                    .and_then(|task| task.title_bar.as_ref())
                    .and_then(|bar| bar.back.as_ref())
                    .is_some_and(|back| back.owns_finger(id))
            })
    }

    /// Disarm, but keep routing the first finger's up so it releases ownership.
    pub(super) fn back_other_contact(&mut self) {
        let touched = self.title_bars.as_ref().and_then(|bars| bars.touched);
        if let Some((_, object)) = touched
            && let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut())
        {
            back.dispatch(ButtonEvent::OtherContact);
        }
    }

    pub(super) fn swallow_contact(&mut self, id: i32) {
        if let Some(bars) = self.title_bars.as_mut() {
            bars.swallowed.swallow(id);
        }
    }

    /// True when this id was swallowed and is ending now: never forwarded.
    pub(super) fn take_swallowed(&mut self, id: i32) -> bool {
        self.title_bars
            .as_mut()
            .is_some_and(|bars| bars.swallowed.take(id))
    }

    pub(super) fn clear_swallowed(&mut self) {
        if let Some(bars) = self.title_bars.as_mut() {
            bars.swallowed.clear();
        }
    }

    /// A cancelled touch stream never sends and leaves nothing behind.
    pub(super) fn back_touch_cancelled(&mut self) {
        if let Some((_, object)) = self.title_bars.as_mut().and_then(|bars| bars.touched.take())
            && let Some(back) = self.title_bar(object).and_then(|bar| bar.back.as_mut())
        {
            back.dispatch(ButtonEvent::TouchCancel);
        }
    }

    fn click_title_bar(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        seat: &wl_seat::WlSeat,
        serial: u32,
        (click, time, pressed): (FrameClick, u32, bool),
    ) {
        let time = Duration::from_millis(time.into());
        let Some(action) = self
            .title_bar(object)
            .and_then(|bar| bar.frame.on_click(time, click, pressed))
        else {
            return;
        };
        let Some(window) = self.tasks.get(&object).and_then(|task| task.window.clone()) else {
            return;
        };
        match action {
            FrameAction::Close => {
                use smithay_client_toolkit::shell::xdg::window::WindowHandler;
                self.request_close(conn, qh, &window);
            }
            FrameAction::Minimize => window.set_minimized(),
            FrameAction::Maximize => window.set_maximized(),
            FrameAction::UnMaximize => window.unset_maximized(),
            FrameAction::ShowMenu(x, y) => window.show_window_menu(seat, serial, (x, y)),
            FrameAction::Move => window.move_(seat, serial),
            FrameAction::Resize(edge) => window.resize(seat, serial, toplevel_edge(edge)),
            _ => {}
        }
    }
}

fn toplevel_edge(edge: ResizeEdge) -> xdg_toplevel::ResizeEdge {
    match edge {
        ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
        ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
        ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
        ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
        ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
        ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
        ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
        _ => xdg_toplevel::ResizeEdge::None,
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

smithay_client_toolkit::delegate_shm!(App);
smithay_client_toolkit::delegate_subcompositor!(App);

#[cfg(test)]
mod back_tests {
    use super::*;

    fn shown() -> PressState {
        let mut s = PressState::default();
        s.set_visible(true);
        s
    }

    fn press_pointer(s: &mut PressState, at: (f64, f64)) -> ButtonAction {
        press_pointer_focused(s, at, true)
    }

    fn press_pointer_focused(s: &mut PressState, at: (f64, f64), focused: bool) -> ButtonAction {
        s.dispatch(ButtonEvent::Pointer {
            kind: PointerKind::Press, at, on_button: true, left: true, focused,
        })
    }

    fn motion_pointer(s: &mut PressState, at: (f64, f64), on_button: bool) -> ButtonAction {
        s.dispatch(ButtonEvent::Pointer {
            kind: PointerKind::Motion, at, on_button, left: false, focused: true,
        })
    }

    fn release_pointer(s: &mut PressState, at: (f64, f64), on_button: bool) -> ButtonAction {
        release_pointer_button(s, at, on_button, true)
    }

    fn release_pointer_button(
        s: &mut PressState, at: (f64, f64), on_button: bool, left: bool,
    ) -> ButtonAction {
        s.dispatch(ButtonEvent::Pointer {
            kind: PointerKind::Release, at, on_button, left, focused: true,
        })
    }

    fn touch_down(s: &mut PressState, id: i32, at: (f64, f64), others: usize) -> ButtonAction {
        s.dispatch(ButtonEvent::TouchDown { id, at, on_button: true, others })
    }

    #[test]
    fn every_corner_of_the_box_still_taps() {
        for at in [(0.0, 0.0), (31.9, 0.0), (0.0, 31.9), (31.9, 31.9), (16.0, 16.0)] {
            let mut s = shown();
            assert_eq!(press_pointer(&mut s, at), ButtonAction::Consume);
            assert_eq!(release_pointer(&mut s, at, true), ButtonAction::SendBack, "{at:?}");
        }
    }

    #[test]
    fn small_movement_inside_is_still_a_tap() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        assert_eq!(motion_pointer(&mut s, (13.0, 6.0), true), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (13.0, 6.0), true), ButtonAction::SendBack);
    }

    #[test]
    fn a_drag_past_the_slop_never_sends() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        assert_eq!(motion_pointer(&mut s, (60.0, 10.0), true), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (60.0, 10.0), true), ButtonAction::Consume);
    }

    #[test]
    fn a_held_press_released_off_the_button_never_sends() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
        assert_eq!(motion_pointer(&mut s, (40.0, 16.0), false), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (40.0, 16.0), false), ButtonAction::Consume);
        assert!(!s.armed());
    }

    #[test]
    fn leaving_while_held_drops_the_press_and_later_events_pass() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
        assert_eq!(
            s.dispatch(ButtonEvent::Pointer {
                kind: PointerKind::Leave, at: (16.0, 16.0), on_button: true, left: false, focused: true,
            }),
            ButtonAction::Consume
        );
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), false), ButtonAction::Pass);
    }

    #[test]
    fn slop_is_not_a_hit_box_on_release() {
        for at in [(-1.0, 16.0), (32.0, 16.0), (16.0, -1.0), (16.0, 32.0)] {
            let mut s = shown();
            assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
            assert_eq!(motion_pointer(&mut s, at, true), ButtonAction::Consume, "still armed in the slop");
            assert_eq!(release_pointer(&mut s, at, true), ButtonAction::Consume, "release {at:?}");
        }
    }

    #[test]
    fn a_release_on_another_surface_never_sends_even_at_the_same_numbers() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), false), ButtonAction::Consume);
        assert_eq!(s.dispatch(ButtonEvent::Pointer {
            kind: PointerKind::Leave, at: (16.0, 16.0), on_button: false, left: false, focused: true,
        }), ButtonAction::Pass, "ownership is gone after the release");
    }

    #[test]
    fn a_missed_release_does_not_hold_the_pointer_forever() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), false), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), false), ButtonAction::Pass);
    }

    #[test]
    fn an_unfocused_window_never_arms() {
        let mut s = shown();
        assert_eq!(press_pointer_focused(&mut s, (16.0, 16.0), false), ButtonAction::Consume);
        assert!(!s.armed(), "unfocused press must not arm");
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), true), ButtonAction::Consume);
    }

    #[test]
    fn another_button_does_not_end_the_primary_press() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (16.0, 16.0)), ButtonAction::Consume);
        // Right-button release while the left button is held.
        assert_eq!(release_pointer_button(&mut s, (16.0, 16.0), true, false), ButtonAction::Consume);
        assert!(s.armed());
        // Right-button press too.
        assert_eq!(
            s.dispatch(ButtonEvent::Pointer {
                kind: PointerKind::Press, at: (16.0, 16.0), on_button: true, left: false, focused: true,
            }),
            ButtonAction::Consume
        );
        assert!(s.armed());
        assert_eq!(release_pointer(&mut s, (16.0, 16.0), true), ButtonAction::SendBack);
    }

    #[test]
    fn two_fingers_on_the_button_never_send_whichever_lands_first() {
        // Button first, second finger follows.
        let mut s = shown();
        assert_eq!(touch_down(&mut s, 1, (10.0, 10.0), 0), ButtonAction::Consume);
        assert_eq!(touch_down(&mut s, 2, (20.0, 12.0), 1), ButtonAction::Consume, "refused, press cancelled");
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 1 }), ButtonAction::Consume, "no send");
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 2 }), ButtonAction::Pass);

        // A finger elsewhere first, then the button: it must not arm.
        let mut s = shown();
        assert_eq!(touch_down(&mut s, 1, (10.0, 10.0), 1), ButtonAction::Consume, "others>0 refuses");
        assert!(!s.armed());
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 1 }), ButtonAction::Pass);
    }

    #[test]
    fn a_second_contact_cancels_an_armed_touch_press() {
        let mut s = shown();
        assert_eq!(touch_down(&mut s, 1, (10.0, 10.0), 0), ButtonAction::Consume);
        assert_eq!(s.dispatch(ButtonEvent::OtherContact), ButtonAction::Consume);
        assert!(!s.armed());
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 1 }), ButtonAction::Consume, "owner ended, no send");
    }

    #[test]
    fn the_pointer_cannot_replace_a_touch_press() {
        let mut s = shown();
        assert_eq!(touch_down(&mut s, 7, (10.0, 10.0), 0), ButtonAction::Consume);
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (10.0, 10.0), true), ButtonAction::Consume, "not the owner");
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 7 }), ButtonAction::SendBack, "only once");
    }

    #[test]
    fn a_touch_cannot_replace_a_pointer_press() {
        // Any second contact, touch or pointer, cancels: one gesture, no BACK.
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        assert_eq!(touch_down(&mut s, 3, (10.0, 10.0), 0), ButtonAction::Consume);
        assert!(!s.armed(), "the second contact cancelled the pointer press");
        assert_eq!(release_pointer(&mut s, (10.0, 10.0), true), ButtonAction::Consume);
    }

    #[test]
    fn ordinary_title_bar_motion_is_not_swallowed() {
        let mut s = shown();
        assert_eq!(s.dispatch(ButtonEvent::TouchMotion { id: 9, at: (5.0, 5.0) }), ButtonAction::Pass);
        assert_eq!(motion_pointer(&mut s, (5.0, 5.0), false), ButtonAction::Pass);
    }

    #[test]
    fn a_cancelled_stream_leaves_nothing_behind() {
        let mut s = shown();
        assert_eq!(touch_down(&mut s, 4, (10.0, 10.0), 0), ButtonAction::Consume);
        assert_eq!(s.dispatch(ButtonEvent::TouchCancel), ButtonAction::Consume);
        assert!(!s.armed());
        assert_eq!(s.dispatch(ButtonEvent::TouchUp { id: 4 }), ButtonAction::Pass);
    }

    #[test]
    fn hiding_cancels_and_never_re_arms() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        s.set_visible(false);
        assert!(!s.armed());
        assert_eq!(release_pointer(&mut s, (10.0, 10.0), true), ButtonAction::Consume);
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        assert!(!s.armed(), "a hidden button cannot arm");
    }

    #[test]
    fn swallowed_contacts_end_in_pairs() {
        let mut gate = ContactGate::default();
        gate.swallow(2);
        assert!(gate.take(2), "the swallowed contact's release is swallowed");
        assert!(!gate.take(2), "and only once");
        assert!(!gate.take(3), "a forwarded contact is not touched here");
        gate.swallow(4);
        gate.clear();
        assert!(!gate.take(4), "a cancelled stream drops every swallow");
    }

    #[test]
    fn placement_is_parent_space_while_hits_are_local() {
        let (x, y) = back_origin((8, -35));
        assert!(x >= 8 + 30 && y >= -35 && y + BACK_SIZE as i32 <= 0);
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (4.0, 4.0)), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (4.0, 4.0), true), ButtonAction::SendBack);
    }

    #[test]
    fn back_is_evdev_key_back() {
        assert_eq!(KEY_BACK, 158);
        assert_ne!(KEY_BACK, 4, "4 is KEY_3");
    }
}
