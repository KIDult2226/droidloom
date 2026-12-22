//! Dux/DMS matugen palette for Droidloom's client-side title bars.
//!
//! Dux writes `dms-colors.json` when matugen changes with the wallpaper. The
//! presenter watches that file and updates every open title bar in place, so
//! the title bar, window buttons and back button follow the host palette
//! without restarting.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use serde::Deserialize;
use sctk_adwaita::theme::{Color, ColorMap, ColorTheme};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonColors {
    pub background: Color,
    pub icon: Color,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackColors {
    pub idle: ButtonColors,
    pub hover: ButtonColors,
    pub pressed: ButtonColors,
    pub inactive_idle: ButtonColors,
    pub inactive_hover: ButtonColors,
}

#[derive(Clone, Debug)]
pub struct TitleAppearance {
    /// AdwaitaFrame palette. sctk-adwaita (via tiny-skia) writes RGBA bytes
    /// into a wl_shm Argb8888 buffer, so the channels are swapped here to
    /// display the intended sRGB colour.
    pub theme: ColorTheme,
    /// BackButton paints its own BGRX buffer directly; these are intended
    /// display colours.
    pub back: BackColors,
}

#[derive(Deserialize)]
struct DmsFile {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    colors: Option<BTreeMap<String, BTreeMap<String, String>>>,
}

pub struct TitleTheme {
    paths: Vec<PathBuf>,
    watch: Option<OwnedFd>,
    signature: String,
    appearance: TitleAppearance,
}

impl TitleTheme {
    pub fn load() -> Self {
        let paths = candidate_paths(
            std::env::var_os("XDG_CACHE_HOME"),
            std::env::var_os("XDG_STATE_HOME"),
            std::env::var_os("HOME"),
        );
        Self::load_paths(paths)
    }

    fn load_paths(paths: Vec<PathBuf>) -> Self {
        let watch = watch_paths(&paths);
        let mut theme = Self {
            paths,
            watch,
            signature: String::new(),
            appearance: fallback_appearance(),
        };
        theme.reload();
        theme
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.watch.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn appearance(&self) -> &TitleAppearance {
        &self.appearance
    }

    /// Drain the watch and reload the newest DMS palette. True when the
    /// appearance changed.
    pub fn changed(&mut self) -> bool {
        if let Some(watch) = &self.watch {
            let mut events = [0_u8; 4096];
            // SAFETY: `events` is writable for its length and the watch is a
            // live nonblocking inotify descriptor.
            while unsafe { libc::read(watch.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) }
                > 0
            {}
        } else {
            return false;
        }
        self.reload()
    }

    fn reload(&mut self) -> bool {
        let newest = newest_palette(&self.paths);
        let (signature, appearance) = match newest {
            Some((mode, palette)) => {
                let signature = palette_signature(&mode, &palette);
                let appearance = appearance_from_palette(&mode, &palette);
                (signature, appearance)
            }
            None => ("fallback".to_owned(), fallback_appearance()),
        };
        if signature == self.signature {
            return false;
        }
        self.signature = signature;
        self.appearance = appearance;
        true
    }
}

fn candidate_paths(
    cache_home: Option<OsString>,
    state_home: Option<OsString>,
    home: Option<OsString>,
) -> Vec<PathBuf> {
    let home = home.map(PathBuf::from).filter(|path| path.is_absolute());
    let cache = cache_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".cache")));
    let state = state_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".local/state")));
    let mut paths = Vec::new();
    if let Some(cache) = cache {
        paths.push(cache.join("dms/dms-colors.json"));
    }
    if let Some(state) = state {
        paths.push(state.join("dms/dms-colors.json"));
        paths.push(state.join("DankMaterialShell/dms-colors.json"));
    }
    paths
}

fn newest_palette(paths: &[PathBuf]) -> Option<(String, BTreeMap<String, String>)> {
    let path = paths
        .iter()
        .filter_map(|path| {
            let modified = fs::metadata(path).ok()?.modified().ok()?;
            Some((path, modified))
        })
        .max_by_key(|(_, modified)| *modified)
        .map(|(path, _)| path)?;
    let bytes = fs::read(path).ok()?;
    let file: DmsFile = serde_json::from_slice(&bytes).ok()?;
    let colors = file.colors?;
    let mode = file.mode.unwrap_or_else(|| "dark".to_owned());
    let light = mode.eq_ignore_ascii_case("light");
    let palette = if light {
        colors.get("light").or_else(|| colors.get("dark"))?
    } else {
        colors.get("dark").or_else(|| colors.get("light"))?
    };
    Some((mode, palette.clone()))
}

fn palette_signature(mode: &str, palette: &BTreeMap<String, String>) -> String {
    let mut signature = mode.to_ascii_lowercase();
    signature.push('|');
    for (key, value) in palette {
        signature.push_str(key);
        signature.push('=');
        signature.push_str(value);
        signature.push(';');
    }
    signature
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Rgb(u8, u8, u8);

impl Rgb {
    fn view(self) -> Color {
        Color::from_rgba8(self.0, self.1, self.2, 255)
    }

    /// Compensate sctk-adwaita's tiny-skia RGBA bytes in a little-endian
    /// wl_shm Argb8888 buffer (compositors display blue and red swapped).
    fn adwaita(self) -> Color {
        Color::from_rgba8(self.2, self.1, self.0, 255)
    }
}

fn from_color(color: Color) -> Rgb {
    let color = color.to_color_u8();
    Rgb(color.red(), color.green(), color.blue())
}

fn parse_hex(value: &str) -> Option<Rgb> {
    let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
    let (r, g, b) = match hex.len() {
        6 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
        ),
        8 => (
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
            u8::from_str_radix(&hex[6..8], 16).ok()?,
        ),
        _ => return None,
    };
    Some(Rgb(r, g, b))
}

fn palette_rgb(palette: &BTreeMap<String, String>, key: &str, fallback: Color) -> Rgb {
    palette
        .get(key)
        .and_then(|value| parse_hex(value))
        .unwrap_or_else(|| from_color(fallback))
}

fn fallback_appearance() -> TitleAppearance {
    let theme = ColorTheme::auto();
    let active = &theme.active;
    let inactive = &theme.inactive;
    let back = BackColors {
        idle: ButtonColors {
            background: active.button_idle,
            icon: active.button_icon,
        },
        hover: ButtonColors {
            background: active.button_hover,
            icon: active.button_icon,
        },
        pressed: ButtonColors {
            background: active.button_hover,
            icon: active.button_icon,
        },
        inactive_idle: ButtonColors {
            background: inactive.button_idle,
            icon: inactive.button_icon,
        },
        inactive_hover: ButtonColors {
            background: inactive.button_hover,
            icon: inactive.button_icon,
        },
    };
    TitleAppearance { theme, back }
}

pub(crate) fn appearance_from_palette(
    mode: &str,
    palette: &BTreeMap<String, String>,
) -> TitleAppearance {
    let light = mode.eq_ignore_ascii_case("light");
    let base = if light {
        ColorTheme::light()
    } else {
        ColorTheme::dark()
    };
    let header = palette_rgb(palette, "surface_container", base.active.headerbar);
    let idle = palette_rgb(palette, "surface_container_highest", base.active.button_idle);
    let hover = palette_rgb(palette, "outline_variant", base.active.button_hover);
    let icon = palette_rgb(palette, "on_surface", base.active.button_icon);
    let border = palette_rgb(palette, "outline_variant", base.active.border_color);
    let font = palette_rgb(palette, "on_surface", base.active.font_color);

    let inactive_header =
        palette_rgb(palette, "surface_container_low", base.inactive.headerbar);
    let inactive_idle = palette_rgb(palette, "surface_container", base.inactive.button_idle);
    let inactive_hover =
        palette_rgb(palette, "surface_variant", base.inactive.button_hover);
    let inactive_icon =
        palette_rgb(palette, "on_surface_variant", base.inactive.button_icon);
    let inactive_border =
        palette_rgb(palette, "outline_variant", base.inactive.border_color);
    let inactive_font = palette_rgb(palette, "on_surface_variant", base.inactive.font_color);

    let primary = palette_rgb(palette, "primary", base.active.font_color);
    let on_primary = palette_rgb(palette, "on_primary", base.active.headerbar);

    TitleAppearance {
        theme: ColorTheme {
            active: ColorMap {
                headerbar: header.adwaita(),
                button_idle: idle.adwaita(),
                button_hover: hover.adwaita(),
                button_icon: icon.adwaita(),
                border_color: border.adwaita(),
                font_color: font.adwaita(),
            },
            inactive: ColorMap {
                headerbar: inactive_header.adwaita(),
                button_idle: inactive_idle.adwaita(),
                button_hover: inactive_hover.adwaita(),
                button_icon: inactive_icon.adwaita(),
                border_color: inactive_border.adwaita(),
                font_color: inactive_font.adwaita(),
            },
        },
        back: BackColors {
            idle: ButtonColors {
                background: idle.view(),
                icon: icon.view(),
            },
            hover: ButtonColors {
                background: hover.view(),
                icon: icon.view(),
            },
            pressed: ButtonColors {
                background: primary.view(),
                icon: on_primary.view(),
            },
            inactive_idle: ButtonColors {
                background: inactive_idle.view(),
                icon: inactive_icon.view(),
            },
            inactive_hover: ButtonColors {
                background: inactive_hover.view(),
                icon: inactive_icon.view(),
            },
        },
    }
}

fn watch_paths(paths: &[PathBuf]) -> Option<OwnedFd> {
    // SAFETY: plain syscall without pointers.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    // SAFETY: inotify_init1 returned a new descriptor owned by nothing else.
    let watch = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut directories = BTreeSet::new();
    let mut added = false;
    for path in paths {
        let Some(directory) = path.parent() else {
            continue;
        };
        if !directory.is_dir() || !directories.insert(directory.to_path_buf()) {
            continue;
        }
        let mut name = directory.as_os_str().as_bytes().to_vec();
        name.push(0);
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let result = unsafe {
            libc::inotify_add_watch(
                watch.as_raw_fd(),
                name.as_ptr().cast(),
                libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_DELETE,
            )
        };
        if result >= 0 {
            added = true;
        } else {
            eprintln!(
                "Droidloom cannot watch title palette {}: {}",
                directory.display(),
                io::Error::last_os_error()
            );
        }
    }
    added.then_some(watch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_colors_are_display_rgb_for_back_and_swapped_for_adwaita() {
        let palette = BTreeMap::from([
            ("surface_container".into(), "#102030".into()),
            ("surface_container_high".into(), "#405060".into()),
            ("surface_variant".into(), "#708090".into()),
            ("on_surface".into(), "#a0b0c0".into()),
            ("outline_variant".into(), "#d0e0f0".into()),
            ("primary".into(), "#112233".into()),
            ("on_primary".into(), "#445566".into()),
        ]);
        let appearance = appearance_from_palette("dark", &palette);
        let header = appearance.theme.active.headerbar.to_color_u8();
        assert_eq!((header.red(), header.green(), header.blue()), (0x30, 0x20, 0x10));
        let back = appearance.back.pressed;
        let bg = back.background.to_color_u8();
        let icon = back.icon.to_color_u8();
        assert_eq!((bg.red(), bg.green(), bg.blue()), (0x11, 0x22, 0x33));
        assert_eq!((icon.red(), icon.green(), icon.blue()), (0x44, 0x55, 0x66));
    }

    #[test]
    fn watching_dms_file_reloads_palette_in_place() {
        let unique = format!(
            "droidloom-title-theme-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let directory = std::env::temp_dir().join(unique);
        fs::create_dir_all(directory.join("dms")).unwrap();
        let path = directory.join("dms/dms-colors.json");
        fs::write(
            &path,
            r##"{"mode":"dark","colors":{"dark":{"surface_container":"#102030","primary":"#112233","on_primary":"#ffffff"}}}"##,
        )
        .unwrap();
        let mut theme = TitleTheme::load_paths(vec![path.clone()]);
        assert_eq!(theme.appearance().back.pressed.background.to_color_u8().red(), 0x11);

        fs::write(
            &path,
            r##"{"mode":"light","colors":{"light":{"surface_container":"#405060","primary":"#aabbcc","on_primary":"#000000"}}}"##,
        )
        .unwrap();
        assert!(theme.changed(), "inotify event should reload the new palette");
        let pressed = theme.appearance().back.pressed.background.to_color_u8();
        assert_eq!((pressed.red(), pressed.green(), pressed.blue()), (0xaa, 0xbb, 0xcc));
        assert!(!theme.changed(), "unchanged file must not repaint again");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn signature_tracks_palette_content() {
        let mut palette = BTreeMap::from([("primary".into(), "#112233".into())]);
        let first = palette_signature("dark", &palette);
        assert_eq!(first, palette_signature("dark", &palette));
        palette.insert("primary".into(), "#334455".into());
        assert_ne!(first, palette_signature("dark", &palette));
        assert_ne!(first, palette_signature("light", &BTreeMap::from([("primary".into(), "#112233".into())])));
    }
}
