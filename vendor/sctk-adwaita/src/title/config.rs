//! System font configuration.
use crate::title::font_preference::FontPreference;
use std::process::Command;

fn gsetting(schema: &str, key: &str) -> Option<FontPreference> {
    // outputs something like: `'Cantarell Bold 12'`
    let stdout = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())?;
    FontPreference::from_name_style_size(stdout.trim().trim_matches('\''))
}

/// Query system for which font to use for window titles.
///
/// Droidloom: prefer the system body font so CSD titles match the desktop's
/// regular UI text (and SSD title bars), instead of the WM title font.
pub(crate) fn titlebar_font() -> Option<FontPreference> {
    for (schema, key) in [
        ("org.gnome.desktop.interface", "font-name"),
        ("org.gnome.desktop.wm.preferences", "titlebar-font"),
    ] {
        if let Some(font) = gsetting(schema, key) {
            return Some(font);
        }
    }
    None
}
