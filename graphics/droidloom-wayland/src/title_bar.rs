//! The title bar of a window on a compositor that draws none, such as GNOME's.
//!
//! It hangs above the window's surface, which stays the Android app's alone:
//! buffers, layers and direct scanout are the same as under a titlebar the
//! compositor draws.

use std::num::NonZeroU32;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::Duration;

use droidloom_denial_protocol::TaskObjectId;
use droidloom_window_policy::LogicalSize;
use sctk_adwaita::{AdwaitaFrame, FrameConfig};
use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::reexports::csd_frame::{
    CursorIcon, DecorationsFrame, FrameAction, FrameClick, ResizeEdge, WindowManagerCapabilities,
    WindowState,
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

use crate::title_theme::{self, BackColors, ButtonColors, TitleAppearance};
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
/// Preferred width of the back button's touch target, in logical pixels. The
/// full title-bar height (35 logical pixels) gives it a 60x35 target starting
/// at the window's left and top edges. Its chevron and press centre is x=30,
/// outside niri's top-left corner-grip hit area (`x[0,25) y[0,25)`) so a
/// horizontal swipe from the centre cancels the button instead of resizing.
pub(super) const BACK_WIDTH: u32 = 60;
/// A narrow window may share the bar with its right-side buttons; shrink the
/// target down to this, then hide it rather than overlap them, the drag area,
/// or pull the centred button back inside niri's x[0,25) grip. At 54 the
/// centre is x=27, two logical pixels outside the grip hit rectangle, and a
/// 24px button circle stays clear of the visible x[5,15) y[5,15) grip.
pub(super) const BACK_MIN_WIDTH: u32 = 54;
/// How far a press may drift outside the box before it is a drag, not a tap.
pub(super) const SLOP: f64 = 4.0;

/// Matching the right-side sctk-adwaita buttons (24 logical px diameter): the
/// back button draws the same circular chip so all window controls share one
/// visual weight.
const BUTTON_RADIUS: f64 = 12.0;
/// Chevron geometry, centred in the chip; 1.5 logical px stroke matches the
/// right-side icons instead of the old oversized chevron.
const CHEVRON_HALF_WIDTH: f64 = 2.6;
const CHEVRON_ARM: f64 = 4.6;
const CHEVRON_STROKE_HALF: f64 = 0.75;

/// How sctk-adwaita lays out the window's right-side buttons in logical pixels.
const RIGHT_BUTTON_SIZE: u32 = 24;
const RIGHT_BUTTON_MARGIN: u32 = 5;
const RIGHT_BUTTON_SPACING: u32 = 13;
/// Gap kept between the back target and the right-side buttons (still drag area).
const BACK_GAP: u32 = 6;
/// Left margin for the app icon/title when the back button is hidden.
const TITLE_SIDE_MARGIN: f32 = 10.0;
/// Gap between the back button hit box and the app icon/title.
const TITLE_BACK_GAP: f32 = 4.0;

/// The back button's logical box, relative to the decorated window's top-left
/// corner. The window itself is placed on the content surface at `location`,
/// which is where the title bar starts (a negative y above the content).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BackRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl BackRect {
    /// The box's top-left on the content/parent surface.
    pub(super) fn position(&self, window_location: (i32, i32)) -> (i32, i32) {
        (window_location.0 + self.x, window_location.1 + self.y)
    }
}

/// The chevron and balanced press/slide-off origin inside the box: the exact
/// geometric centre, so the left and right slide-off distances are equal.
pub(super) fn chevron_center(width: f64, height: f64) -> (f64, f64) {
    (width / 2.0, height / 2.0)
}

/// How many buttons sctk-adwaita draws on the right: close always, maximize
/// and minimize only when the compositor's window-manager capabilities allow.
pub(super) fn right_button_count(capabilities: Option<WindowManagerCapabilities>) -> u32 {
    let capabilities = capabilities.unwrap_or_else(WindowManagerCapabilities::all);
    1 + u32::from(capabilities.contains(WindowManagerCapabilities::MAXIMIZE))
        + u32::from(capabilities.contains(WindowManagerCapabilities::MINIMIZE))
}

/// The title bar's right-side button cluster width measured leftwards from
/// the window's right edge: margin + buttons + spacing between them.
pub(super) fn right_buttons_span(buttons: u32) -> u32 {
    if buttons == 0 {
        return 0;
    }
    RIGHT_BUTTON_MARGIN
        + RIGHT_BUTTON_SIZE
        + (buttons - 1) * (RIGHT_BUTTON_SIZE + RIGHT_BUTTON_SPACING)
}

/// Where the back button fits on a window: flush with the left and top edges,
/// preferred 60x35 logical, shrunk to leave the right-side buttons and a drag
/// gap untouched, or `None` when a centred target clearing niri's corner grip
/// cannot fit.
pub(super) fn back_rect(
    window_width: u32,
    title_height: u32,
    right_buttons: u32,
) -> Option<BackRect> {
    if window_width == 0 || title_height == 0 {
        return None;
    }
    let available = if right_buttons == 0 {
        window_width
    } else {
        window_width
            .saturating_sub(right_buttons_span(right_buttons))
            .saturating_sub(BACK_GAP)
    };
    let width = BACK_WIDTH.min(available);
    (width >= BACK_MIN_WIDTH).then_some(BackRect {
        x: 0,
        y: 0,
        width,
        height: title_height,
    })
}

/// Integer buffer scale matching sctk-adwaita's `ceil(scale_factor)`: a
/// fractional output scale still renders the title bar and this surface at
/// the same pixel density, while logical geometry stays scale-independent.
pub(super) fn buffer_scale(scale_120: u32) -> u32 {
    scale_120.div_ceil(120).clamp(1, 8)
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
/// it (`0..width` by `0..height`), never in parent coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct PressState {
    visible: bool,
    width: f64,
    height: f64,
    armed: bool,
    owner: Option<Owner>,
    last: (f64, f64),
}

impl PressState {
    /// Place the hit box in logical units local to the button's surface. A
    /// hidden box, or a resize that changes its bounds, drops any press so a
    /// stale finger or pointer cannot release (or arm) the new box.
    pub(super) fn set_bounds(&mut self, width: f64, height: f64) {
        let visible = width > 0.0 && height > 0.0;
        if !visible || self.width != width || self.height != height {
            self.armed = false;
            self.owner = None;
        }
        self.visible = visible;
        self.width = width;
        self.height = height;
    }

    pub(super) fn hide(&mut self) {
        self.set_bounds(0.0, 0.0);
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

    fn inside(&self, (x, y): (f64, f64)) -> bool {
        x >= 0.0 && y >= 0.0 && x < self.width && y < self.height
    }

    fn within_slop(&self, (x, y): (f64, f64)) -> bool {
        x >= -SLOP && y >= -SLOP && x < self.width + SLOP && y < self.height + SLOP
    }

    /// Start a press, unless one is already owned: a second finger or the
    /// pointer must never replace it.
    fn press(&mut self, at: (f64, f64), owner: Owner) -> bool {
        if !self.visible || self.owner.is_some() || !self.inside(at) {
            return false;
        }
        self.armed = true;
        self.owner = Some(owner);
        self.last = at;
        true
    }

    fn moved(&mut self, at: (f64, f64)) {
        self.last = at;
        if self.armed && !self.within_slop(at) {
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
        let send = self.armed && self.inside(self.last);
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

/// One window's back button: a shm subsurface hugging the title bar's top-left
/// corner. Its buffer and hit box only cover that corner; everything else on
/// the title bar stays with sctk-adwaita (drag and the right-side buttons).
struct BackFaces {
    active_idle: SlotBuffer,
    active_hover: SlotBuffer,
    active_pressed: SlotBuffer,
    inactive_idle: SlotBuffer,
    inactive_hover: SlotBuffer,
}

pub(super) struct BackButton {
    surface: wl_surface::WlSurface,
    /// Kept alive: dropping it would destroy the button's surface.
    _subsurface: wl_subsurface::WlSubsurface,
    pool: SlotPool,
    faces: Option<BackFaces>,
    faces_palette: Option<BackColors>,
    palette: BackColors,
    active: bool,
    hovered: bool,
    width: u32,
    height: u32,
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
        palette: BackColors,
    ) -> Option<Self> {
        let pool = SlotPool::new(5, shm).ok()?;
        let parent = window.wl_surface().clone();
        let (subsurface, surface) = subcompositor.create_subsurface(parent, qh);
        subsurface.set_desync();
        Some(Self {
            surface,
            _subsurface: subsurface,
            pool,
            faces: None,
            faces_palette: None,
            palette,
            active: false,
            hovered: false,
            width: 0,
            height: 0,
            scale: 0,
            shown: false,
            state: PressState::default(),
        })
    }

    /// Follow the matugen palette; `place` rebuilds the faces and repaints.
    pub(super) fn set_palette(&mut self, palette: BackColors) {
        self.palette = palette;
    }

    /// Dim the chip with the window's focus state like the right-side buttons.
    pub(super) fn set_active(&mut self, active: bool) {
        if self.active != active {
            self.active = active;
            self.refresh();
        }
    }

    /// Follow the frame: place the top-left corner at the decorated window's
    /// top-left (`window_location`, parent space), keep the hit box in the
    /// logical rect sctk-adwaita left free, and hide when there is no room.
    pub(super) fn place(
        &mut self,
        window_location: (i32, i32),
        rect: Option<BackRect>,
        scale: u32,
    ) {
        let Some(rect) = rect else {
            self.state.hide();
            self.refresh();
            return;
        };
        let (x, y) = rect.position(window_location);
        self._subsurface.set_position(x, y);
        self.state
            .set_bounds(f64::from(rect.width), f64::from(rect.height));
        let old = self.ensure(rect.width, rect.height, scale);
        self.refresh();
        drop(old);
    }

    /// Rebuild the two faces for this logical size and integer scale. Unchanged
    /// boxes keep their faces and press state.
    fn ensure(
        &mut self,
        width: u32,
        height: u32,
        scale: u32,
    ) -> Option<BackFaces> {
        let scale = scale.clamp(1, 8);
        if self.faces.is_some()
            && self.width == width
            && self.height == height
            && self.scale == scale
            && self.faces_palette == Some(self.palette)
        {
            return None;
        }
        let Some(faces) = make_faces(&mut self.pool, width, height, scale, self.palette) else {
            // Without faces, never keep the last buffer covering the corner.
            let old = self.faces.take();
            self.faces_palette = None;
            self.width = 0;
            self.height = 0;
            self.scale = 0;
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            self.shown = false;
            drop(old);
            return None;
        };
        let old = self.faces.replace(faces);
        self.faces_palette = Some(self.palette);
        self.width = width;
        self.height = height;
        self.scale = scale;
        self.surface.set_buffer_scale(scale as i32);
        old
    }

    /// Draw what the state says: the circular chip matches the right-side
    /// buttons, with hover and pressed variants plus an inactive dimming.
    fn refresh(&mut self) {
        let face = if self.state.visible() {
            self.faces.as_ref().map(|faces| {
                if self.active {
                    if self.state.armed() {
                        &faces.active_pressed
                    } else if self.hovered {
                        &faces.active_hover
                    } else {
                        &faces.active_idle
                    }
                } else if self.hovered {
                    &faces.inactive_hover
                } else {
                    &faces.inactive_idle
                }
            })
        } else {
            None
        };
        let Some(buffer) = face else {
            if self.shown {
                self.surface.attach(None, 0, 0);
                self.surface.commit();
                self.shown = false;
            }
            return;
        };
        let width = self.width as i32 * self.scale as i32;
        let height = self.height as i32 * self.scale as i32;
        self.surface.attach(Some(buffer.wl_buffer()), 0, 0);
        self.surface.damage_buffer(0, 0, width, height);
        self.surface.commit();
        self.shown = true;
    }

    /// The one entry point for events routed here; also repaints.
    pub(super) fn dispatch(&mut self, event: ButtonEvent) -> ButtonAction {
        if let ButtonEvent::Pointer { kind, on_button, .. } = event {
            self.hovered = match kind {
                PointerKind::Enter
                | PointerKind::Motion
                | PointerKind::Press
                | PointerKind::Release => on_button,
                PointerKind::Leave => false,
                PointerKind::Other => self.hovered,
            };
        }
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

fn make_faces(
    pool: &mut SlotPool,
    width: u32,
    height: u32,
    scale: u32,
    palette: BackColors,
) -> Option<BackFaces> {
    let pixel_width = i32::try_from(width.checked_mul(scale)?).ok()?;
    let pixel_height = i32::try_from(height.checked_mul(scale)?).ok()?;
    let stride = pixel_width.checked_mul(4)?;
    let mut make = |colors: ButtonColors| -> Option<SlotBuffer> {
        let (buffer, canvas) =
            pool.create_buffer(pixel_width, pixel_height, stride, wl_shm::Format::Argb8888)
                .ok()?;
        paint(
            canvas,
            pixel_width as usize,
            pixel_height as usize,
            stride as usize,
            width as f64,
            height as f64,
            scale,
            colors,
        );
        Some(buffer)
    };
    Some(BackFaces {
        active_idle: make(palette.idle)?,
        active_hover: make(palette.hover)?,
        active_pressed: make(palette.pressed)?,
        inactive_idle: make(palette.inactive_idle)?,
        inactive_hover: make(palette.inactive_hover)?,
    })
}

fn distance_to_segment(
    px: f64,
    py: f64,
    ax: f64,
    ay: f64,
    bx: f64,
    by: f64,
) -> f64 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let qx = ax + t * dx;
    let qy = ay + t * dy;
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

/// A circular chip with a left-pointing chevron, matching the right-side
/// sctk-adwaita buttons. The buffer is wl_shm ARGB8888 (little-endian B,G,R,A)
/// with premultiplied alpha, so colours are written in that order.
fn paint(
    canvas: &mut [u8],
    pixel_width: usize,
    pixel_height: usize,
    stride: usize,
    width: f64,
    height: f64,
    scale: u32,
    colors: ButtonColors,
) {
    let scale_f = f64::from(scale);
    let (center_x, center_y) = chevron_center(width, height);
    let left = (center_x - CHEVRON_HALF_WIDTH, center_y);
    let top_right = (center_x + CHEVRON_HALF_WIDTH, center_y - CHEVRON_ARM);
    let bottom_right = (center_x + CHEVRON_HALF_WIDTH, center_y + CHEVRON_ARM);
    let background = colors.background;
    let icon = colors.icon;
    for y in 0..pixel_height {
        for x in 0..pixel_width {
            let offset = y * stride + x * 4;
            if offset + 3 >= canvas.len() {
                continue;
            }
            let pixel_x = x as f64 + 0.5;
            let pixel_y = y as f64 + 0.5;
            let dx = pixel_x - center_x * scale_f;
            let dy = pixel_y - center_y * scale_f;
            let circle = (BUTTON_RADIUS * scale_f + 0.5 - (dx * dx + dy * dy).sqrt())
                .clamp(0.0, 1.0) as f32;
            if circle <= 0.0 {
                canvas[offset..offset + 4].copy_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let logical_x = pixel_x / scale_f;
            let logical_y = pixel_y / scale_f;
            let chevron_distance = distance_to_segment(
                logical_x,
                logical_y,
                left.0,
                left.1,
                top_right.0,
                top_right.1,
            )
            .min(distance_to_segment(
                logical_x,
                logical_y,
                left.0,
                left.1,
                bottom_right.0,
                bottom_right.1,
            ));
            let chevron = (CHEVRON_STROKE_HALF * scale_f + 0.5
                - chevron_distance * scale_f)
                .clamp(0.0, 1.0) as f32;
            let circle_alpha = circle * background.alpha();
            let icon_alpha = chevron * icon.alpha();
            let out_alpha = icon_alpha + circle_alpha * (1.0 - icon_alpha);
            if out_alpha <= 0.0 {
                canvas[offset..offset + 4].copy_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let red = icon.red() * icon_alpha
                + background.red() * circle_alpha * (1.0 - icon_alpha);
            let green = icon.green() * icon_alpha
                + background.green() * circle_alpha * (1.0 - icon_alpha);
            let blue = icon.blue() * icon_alpha
                + background.blue() * circle_alpha * (1.0 - icon_alpha);
            let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            canvas[offset..offset + 4].copy_from_slice(&[
                byte(blue),
                byte(green),
                byte(red),
                byte(out_alpha),
            ]);
        }
    }
}
/// Present only where the compositor has no xdg-decoration.
pub struct TitleBars {
    compositor: Arc<CompositorState>,
    subcompositor: Arc<SubcompositorState>,
    theme: title_theme::TitleTheme,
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
            theme: title_theme::TitleTheme::load(),
            pointer: None,
            hovered: None,
            back_pressed: None,
            swallowed: ContactGate::default(),
            touched: None,
        })
    }

    /// Poll descriptor for Dux's `dms-colors.json`.
    pub fn fd(&self) -> Option<RawFd> {
        self.theme.fd()
    }

    /// Reload the palette if DMS changed; returns the new appearance.
    pub fn changed(&mut self) -> Option<TitleAppearance> {
        self.theme
            .changed()
            .then(|| self.theme.appearance().clone())
    }

    pub fn create(
        &self,
        window: &Window,
        shm: &Shm,
        title: &str,
        icon: Option<&(u32, u32, Vec<u8>)>,
        qh: &QueueHandle<App>,
    ) -> Option<TitleBar> {
        let appearance = self.theme.appearance();
        let mut frame = AdwaitaFrame::new(
            window,
            shm,
            self.compositor.clone(),
            self.subcompositor.clone(),
            qh.clone(),
            FrameConfig::new(appearance.theme.clone()),
        )
        .inspect_err(|error| eprintln!("Droidloom: no title bar: {error}"))
        .ok()?;
        frame.set_title(title);
        if let Some((width, height, rgba)) = icon {
            frame.set_title_icon_rgba(*width, *height, rgba);
        }
        let back =
            BackButton::create(window, shm, qh, &self.subcompositor, appearance.back);
        Some(TitleBar {
            frame,
            capabilities: None,
            shown: None,
            back,
            active: false,
        })
    }
}

pub struct TitleBar {
    frame: AdwaitaFrame<App>,
    capabilities: Option<WindowManagerCapabilities>,
    /// The content size and scale the frame was laid out for.
    shown: Option<(LogicalSize, u32)>,
    /// The back button at the title bar's left, when one could be made.
    back: Option<BackButton>,
    /// Whether the toplevel is activated; the back button dims with the frame.
    active: bool,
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
        let active = configure.state.contains(WindowState::ACTIVATED);
        if self.active != active {
            self.active = active;
            if let Some(back) = &mut self.back {
                back.set_active(active);
            }
        }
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

    /// Apply a new matugen palette without recreating the window or frame.
    pub fn set_appearance(&mut self, appearance: &TitleAppearance) {
        self.frame
            .set_config(FrameConfig::new(appearance.theme.clone()));
        if let Some(back) = &mut self.back {
            back.set_palette(appearance.back);
        }
        self.place_back();
        self.redraw();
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
    /// above the content), flush left and top; a zero title height or a narrow
    /// window with no room before the right-side buttons hides it.
    fn place_back(&mut self) {
        let window_location = self.frame.location();
        let (_, title) = self.frame.add_borders(0, 0);
        let rect = self.shown.and_then(|(size, _)| {
            back_rect(
                size.width,
                title,
                right_button_count(self.capabilities),
            )
        });
        // Keep the app icon/title after the back button's hit box, or at the
        // normal side margin when a narrow window hides the back button.
        let title_left = rect
            .map(|back| back.width as f32 + TITLE_BACK_GAP)
            .unwrap_or(TITLE_SIDE_MARGIN);
        self.frame.set_title_left(Some(title_left));
        let scale = self
            .shown
            .map_or(1, |(_, scale_120)| buffer_scale(scale_120));
        if let Some(back) = &mut self.back {
            back.place(window_location, rect, scale);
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
    use sctk_adwaita::theme::Color;

    const TITLE: f64 = 35.0;
    const W: f64 = BACK_WIDTH as f64;

    fn shown() -> PressState {
        let mut s = PressState::default();
        s.set_bounds(W, TITLE);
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

    // niri layout/resize_handle.rs: GRIP_SIZE 10, GRIP_INSET 5, HIT_SIZE 30,
    // top-left grip center (10, 10) at top_inset 0, clamped to the tile. The
    // resulting top-left touch area is x[0,25) y[0,25).
    const NIRI_GRIP_SIZE: f64 = 10.0;
    const NIRI_GRIP_INSET: f64 = 5.0;
    const NIRI_HIT_SIZE: f64 = 30.0;
    const NIRI_TOP_INSET: f64 = 0.0;
    const NIRI_VISIBLE_GRIP_RIGHT: f64 = NIRI_GRIP_INSET + NIRI_GRIP_SIZE;

    fn niri_top_left_grip_hit(window: (f64, f64), pos: (f64, f64)) -> bool {
        let center_x = NIRI_GRIP_INSET + NIRI_GRIP_SIZE / 2.0;
        let center_y = NIRI_TOP_INSET + NIRI_GRIP_INSET + NIRI_GRIP_SIZE / 2.0;
        let x0 = (center_x - NIRI_HIT_SIZE / 2.0).max(0.0);
        let x1 = (center_x + NIRI_HIT_SIZE / 2.0).min(window.0.max(x0));
        let y_min = NIRI_TOP_INSET.min(window.1).max(0.0);
        let y0 = (center_y - NIRI_HIT_SIZE / 2.0).max(y_min);
        let y1 = (center_y + NIRI_HIT_SIZE / 2.0).min(window.1.max(y0));
        pos.0 >= x0 && pos.0 < x1 && pos.1 >= y0 && pos.1 < y1
    }

    #[test]
    fn niri_grip_criterion_matches_the_measured_corner() {
        for pos in [(0.0, 0.0), (10.0, 10.0), (24.99, 17.5), (10.0, 24.99)] {
            assert!(niri_top_left_grip_hit((762.0, 941.0), pos), "{pos:?}");
        }
        for pos in [(25.0, 17.5), (30.0, 17.5), (10.0, 25.0), (0.0, 25.0)] {
            assert!(!niri_top_left_grip_hit((762.0, 941.0), pos), "{pos:?}");
        }
    }

    #[test]
    fn back_rect_hugs_left_and_top_edges() {
        let rect = back_rect(762, 35, 3).expect("fits");
        assert_eq!(rect, BackRect { x: 0, y: 0, width: 60, height: 35 });
        assert_eq!(rect.position((0, -35)), (0, -35));
        assert_eq!(rect.position((0, -35)).1 + rect.height as i32, 0);
        assert_eq!(rect.position((0, -35)).0, 0);
        let (cx, cy) = chevron_center(f64::from(rect.width), f64::from(rect.height));
        assert_eq!((cx, cy), (30.0, 17.5));
    }

    #[test]
    fn chevron_center_clears_niri_grip_and_is_balanced_for_every_visible_width() {
        for buttons in 0..=3 {
            for window_width in 0..=500 {
                let Some(rect) = back_rect(window_width, 35, buttons) else {
                    continue;
                };
                let (cx, cy) = chevron_center(f64::from(rect.width), f64::from(rect.height));
                assert!(cx > 25.0, "width={} center={cx}", rect.width);
                assert!(cx > NIRI_VISIBLE_GRIP_RIGHT);
                assert_eq!(cx, f64::from(rect.width) - cx, "left/right slide-off balanced");
                assert!(
                    !niri_top_left_grip_hit((f64::from(window_width), 600.0), (cx, cy)),
                    "window_width={window_width} buttons={buttons} rect={rect:?} center=({cx},{cy})"
                );
            }
        }
    }

    #[test]
    fn back_rect_shrinks_before_right_buttons_then_hides() {
        assert_eq!(back_rect(400, 35, 3).unwrap().width, 60);
        assert_eq!(back_rect(169, 35, 3).unwrap().width, 60);
        assert_eq!(back_rect(168, 35, 3).unwrap().width, 59);
        assert_eq!(back_rect(163, 35, 3).unwrap().width, 54);
        assert_eq!(back_rect(162, 35, 3), None);
        assert_eq!(back_rect(160, 35, 3), None);
        assert_eq!(back_rect(100, 35, 3), None);
        assert_eq!(back_rect(0, 35, 3), None);
        assert_eq!(back_rect(400, 0, 3), None, "hidden title bar hides the button");
    }

    #[test]
    fn back_rect_never_overlaps_right_buttons_or_leaves_no_drag_gap() {
        for buttons in 0..=3 {
            let span = right_buttons_span(buttons);
            for width in 0..=500 {
                let Some(rect) = back_rect(width, 35, buttons) else {
                    continue;
                };
                assert_eq!((rect.x, rect.y), (0, 0));
                assert_eq!(rect.height, 35);
                assert!(rect.width >= BACK_MIN_WIDTH && rect.width <= BACK_WIDTH);
                assert!(rect.width <= width);
                let back_end = rect.width;
                if buttons > 0 {
                    let right_start = width.saturating_sub(span);
                    assert!(back_end + BACK_GAP <= right_start, "width={width} buttons={buttons}");
                }
            }
        }
    }

    #[test]
    fn right_button_capabilities_follow_sctk_adwaita() {
        use smithay_client_toolkit::reexports::csd_frame::WindowManagerCapabilities as Caps;
        assert_eq!(right_button_count(None), 3);
        assert_eq!(right_button_count(Some(Caps::all())), 3);
        assert_eq!(right_button_count(Some(Caps::WINDOW_MENU)), 1);
        assert_eq!(right_button_count(Some(Caps::MAXIMIZE)), 2);
        assert_eq!(right_button_count(Some(Caps::MINIMIZE)), 2);
        assert_eq!(right_buttons_span(0), 0);
        assert_eq!(right_buttons_span(1), 29);
        assert_eq!(right_buttons_span(2), 66);
        assert_eq!(right_buttons_span(3), 103);
        assert_eq!(back_rect(100, 35, 1).unwrap().width, 60);
        assert_eq!(back_rect(130, 35, 2).unwrap().width, 58);
        assert_eq!(back_rect(100, 35, 2), None);
        assert_eq!(back_rect(170, 35, 3).unwrap().width, 60);
        assert_eq!(back_rect(160, 35, 3), None);
    }

    #[test]
    fn fractional_scale_matches_title_bar_ceil() {
        for (scale_120, expected) in [
            (0, 1),
            (120, 1),
            (135, 2),
            (150, 2),
            (180, 2),
            (240, 2),
            (300, 3),
            (360, 3),
            (480, 4),
        ] {
            assert_eq!(buffer_scale(scale_120), expected, "scale_120={scale_120}");
        }
    }

    #[test]
    fn paint_draws_centered_circular_chip_and_never_paints_the_corner_grip() {
        let background = Color::from_rgba8(0xff, 0xff, 0xff, 0xff);
        let icon = Color::from_rgba8(0, 0, 0, 0xff);
        for width in [BACK_MIN_WIDTH, BACK_WIDTH] {
            for scale in [1_u32, 2, 3] {
                let scale_f = f64::from(scale);
                let pixel_width = width as usize * scale as usize;
                let pixel_height = 35 * scale as usize;
                let stride = pixel_width * 4;
                let (want_x, want_y) = chevron_center(f64::from(width), 35.0);
                let mut canvas = vec![0xaa; stride * pixel_height];
                paint(
                    &mut canvas,
                    pixel_width,
                    pixel_height,
                    stride,
                    f64::from(width),
                    35.0,
                    scale,
                    ButtonColors { background, icon },
                );
                let (mut min_x, mut max_x, mut min_y, mut max_y) =
                    (usize::MAX, 0_usize, usize::MAX, 0_usize);
                let mut white = 0_usize;
                let mut chevron = 0_usize;
                for y in 0..pixel_height {
                    for x in 0..pixel_width {
                        let logical_x = (x as f64 + 0.5) / scale_f;
                        let logical_y = (y as f64 + 0.5) / scale_f;
                        let px = &canvas[y * stride + x * 4..y * stride + x * 4 + 4];
                        if logical_x < NIRI_VISIBLE_GRIP_RIGHT
                            && logical_y < NIRI_VISIBLE_GRIP_RIGHT
                        {
                            assert_eq!(
                                px,
                                &[0, 0, 0, 0],
                                "chip overlaps the visible corner grip at \
                                 width={width} scale={scale} ({logical_x},{logical_y})"
                            );
                        }
                        if px[3] > 0 {
                            let dx = logical_x - want_x;
                            let dy = logical_y - want_y;
                            assert!(
                                (dx * dx + dy * dy).sqrt() <= BUTTON_RADIUS + 1.0,
                                "painted pixel outside the circular chip at \
                                 width={width} scale={scale} ({logical_x},{logical_y})"
                            );
                        }
                        if *px == [0xff, 0xff, 0xff, 0xff] {
                            white += 1;
                        }
                        // The chip is opaque white; the black chevron blended over
                        // it leaves opaque, darker gray pixels inside the circle.
                        if px[3] == 0xff && px[0] == px[1] && px[1] == px[2] && px[0] < 0xff {
                            chevron += 1;
                            min_x = min_x.min(x);
                            max_x = max_x.max(x);
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
                assert!(white > 0, "circular chip drawn at width={width} scale={scale}");
                assert!(chevron > 0, "chevron drawn at width={width} scale={scale}");
                let drawn_x = (min_x + max_x + 1) as f64 / 2.0 / scale_f;
                let drawn_y = (min_y + max_y + 1) as f64 / 2.0 / scale_f;
                assert!(
                    (drawn_x - want_x).abs() <= 0.75 && (drawn_y - want_y).abs() <= 0.75,
                    "chevron off-center at width={width} scale={scale}: \
                     drawn=({drawn_x},{drawn_y}) want=({want_x},{want_y})"
                );
            }
        }
    }

    #[test]
    fn paint_uses_premultiplied_bgra_for_wl_shm() {
        let background = Color::from_rgba8(200, 100, 50, 255);
        let icon = Color::from_rgba8(10, 20, 30, 255);
        // Wide enough that both the idle background and centre chevron hit
        // fully covered pixels at 3x.
        let width = BACK_WIDTH as usize;
        let height = 35;
        let scale = 3;
        let pixel_width = width * scale;
        let pixel_height = height * scale;
        let stride = pixel_width * 4;
        let mut canvas = vec![0u8; stride * pixel_height];
        paint(
            &mut canvas,
            pixel_width,
            pixel_height,
            stride,
            width as f64,
            height as f64,
            scale as u32,
            ButtonColors { background, icon },
        );
        let pixels: Vec<&[u8]> = canvas.chunks_exact(4).collect();
        assert!(pixels.contains(&&[50, 100, 200, 255][..]), "background is B,G,R,A");
        assert!(pixels.contains(&&[30, 20, 10, 255][..]), "icon is B,G,R,A");
        assert!(pixels.iter().any(|px| *px == [0, 0, 0, 0]));
    }

    #[test]
    fn every_corner_of_the_box_still_taps() {
        for at in [(0.0, 0.0), (59.9, 0.0), (0.0, 34.9), (59.9, 34.9), (30.0, 17.5)] {
            let mut s = shown();
            assert_eq!(press_pointer(&mut s, at), ButtonAction::Consume);
            assert_eq!(release_pointer(&mut s, at, true), ButtonAction::SendBack, "{at:?}");
        }
    }

    #[test]
    fn center_tap_and_balanced_slide_off_start_from_the_chevron_centre() {
        for width in [BACK_MIN_WIDTH, BACK_WIDTH] {
            let box_w = f64::from(width);
            let (cx, cy) = chevron_center(box_w, TITLE);
            assert_eq!(cx, box_w - cx, "left/right slide-off distances equal");
            let fresh = || {
                let mut s = PressState::default();
                s.set_bounds(box_w, TITLE);
                s
            };
            let mut tap = fresh();
            assert_eq!(press_pointer(&mut tap, (cx, cy)), ButtonAction::Consume);
            assert_eq!(release_pointer(&mut tap, (cx, cy), true), ButtonAction::SendBack);

            let mut right = fresh();
            let right_off = (box_w + SLOP + 1.0, cy);
            assert_eq!(press_pointer(&mut right, (cx, cy)), ButtonAction::Consume);
            assert_eq!(
                motion_pointer(&mut right, right_off, true),
                ButtonAction::Consume
            );
            assert_eq!(
                release_pointer(&mut right, right_off, true),
                ButtonAction::Consume,
                "a slide off from the centre cancels without BACK"
            );

            let mut left = fresh();
            let left_off = (-SLOP - 1.0, cy);
            assert_eq!(press_pointer(&mut left, (cx, cy)), ButtonAction::Consume);
            assert_eq!(
                motion_pointer(&mut left, left_off, true),
                ButtonAction::Consume
            );
            assert_eq!(
                release_pointer(&mut left, left_off, true),
                ButtonAction::Consume,
                "the symmetric slide off cancels without BACK"
            );
            assert_eq!(
                (right_off.0 - cx).abs(),
                (cx - left_off.0).abs(),
                "left and right slide-off travel are balanced"
            );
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
        assert_eq!(motion_pointer(&mut s, (60.0, 16.0), false), ButtonAction::Consume);
        assert_eq!(release_pointer(&mut s, (60.0, 16.0), false), ButtonAction::Consume);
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
        for at in [(-1.0, 17.5), (60.0, 17.5), (30.0, -1.0), (30.0, 35.0)] {
            let mut s = shown();
            assert_eq!(press_pointer(&mut s, (30.0, 17.5)), ButtonAction::Consume);
            assert_eq!(motion_pointer(&mut s, at, true), ButtonAction::Consume, "still armed in the slop");
            assert_eq!(release_pointer(&mut s, at, true), ButtonAction::Consume, "release {at:?}");
        }
    }

    #[test]
    fn hits_stop_at_the_edge_of_the_box() {
        for at in [(-0.1, 17.5), (60.0, 17.5), (30.0, -0.1), (30.0, 35.0)] {
            let mut s = shown();
            assert_eq!(press_pointer(&mut s, at), ButtonAction::Consume);
            assert!(!s.armed(), "outside the box must not arm at {at:?}");
            assert_eq!(release_pointer(&mut s, at, true), ButtonAction::Consume);
        }
    }

    #[test]
    fn a_resize_changing_the_box_drops_the_press() {
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        s.set_bounds(40.0, TITLE);
        assert!(!s.armed());
        assert_eq!(release_pointer(&mut s, (10.0, 10.0), true), ButtonAction::Consume);
        // Same box on a repeated configure keeps a press alive.
        let mut s = shown();
        assert_eq!(press_pointer(&mut s, (10.0, 10.0)), ButtonAction::Consume);
        s.set_bounds(W, TITLE);
        assert!(s.armed());
        assert_eq!(release_pointer(&mut s, (10.0, 10.0), true), ButtonAction::SendBack);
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
        s.hide();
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
        let rect = back_rect(400, 35, 3).unwrap();
        let (x, y) = rect.position((8, -35));
        assert_eq!((x, y), (8, -35));
        assert!(y + rect.height as i32 <= 0);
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
