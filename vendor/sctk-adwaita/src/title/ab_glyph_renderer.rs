//! Title renderer using ab_glyph.
//!
//! Requires no dynamically linked dependencies.
//!
//! Can fallback to a embedded Cantarell-Regular.ttf font (SIL Open Font Licence v1.1)
//! if the system font doesn't work.
use crate::title::{config, font_preference::FontPreference};
use ab_glyph::{
    point, Font, FontRef, Glyph, OutlinedGlyph, PxScale, PxScaleFont, ScaleFont, VariableFont,
};
use std::{fs::File, process::Command};
use tiny_skia::{Color, Pixmap, PremultipliedColorU8};

const CANTARELL: &[u8] = include_bytes!("Cantarell-Regular.ttf");

#[derive(Debug)]
struct LoadedFont {
    mmap: memmap2::Mmap,
    index: u32,
    bold: bool,
}

#[derive(Debug)]
pub struct AbGlyphTitleText {
    title: String,
    font: Option<LoadedFont>,
    original_px_size: f32,
    size: PxScale,
    color: Color,
    pixmap: Option<Pixmap>,
}

impl AbGlyphTitleText {
    pub fn new(color: Color) -> Self {
        let font_pref = config::titlebar_font().unwrap_or_default();
        let font_pref_pt_size = font_pref.pt_size;
        let font = load_font(&font_pref);

        let size = parse_font(&font)
            .pt_to_px_scale(font_pref_pt_size)
            .unwrap_or_else(|| {
                log::error!("invalid font units_per_em");
                PxScale { x: 17.6, y: 17.6 }
            });

        Self {
            title: <_>::default(),
            font,
            original_px_size: size.x,
            size,
            color,
            pixmap: None,
        }
    }

    pub fn update_scale(&mut self, scale: u32) {
        let new_scale = PxScale::from(self.original_px_size * scale as f32);
        if (self.size.x - new_scale.x).abs() > f32::EPSILON {
            self.size = new_scale;
            self.pixmap = self.render();
        }
    }

    pub fn update_title(&mut self, title: impl Into<String>) {
        let new_title = title.into();
        if new_title != self.title {
            self.title = new_title;
            self.pixmap = self.render();
        }
    }

    pub fn update_color(&mut self, color: Color) {
        if color != self.color {
            self.color = color;
            self.pixmap = self.render();
        }
    }

    pub fn pixmap(&self) -> Option<&Pixmap> {
        self.pixmap.as_ref()
    }

    /// Render returning the new `Pixmap`.
    fn render(&self) -> Option<Pixmap> {
        let primary_ref = parse_font(&self.font);
        let primary = primary_ref.as_scaled(self.size);

        // ab_glyph renders one face at a time. Resolve the face covering any
        // characters missing from the primary face (e.g. CJK while the body
        // font is Latin-only), instead of globally substituting a mono font.
        let missing: String = self
            .title
            .chars()
            .filter(|c| !c.is_control() && primary.glyph_id(*c).0 == 0)
            .collect();
        let fallback_loaded = (!missing.is_empty())
            .then(|| fallback_font(&missing))
            .flatten();
        let fallback_ref = fallback_loaded
            .as_ref()
            .and_then(|loaded| FontRef::try_from_slice_and_index(&loaded.mmap, loaded.index).ok());
        let fallback = fallback_ref.as_ref().map(|font| font.as_scaled(self.size));

        let glyphs = self.layout(&primary, fallback.as_ref());

        // calc combined px bound coordinates of the rendered glyphs
        // Note: It is possible for min.x to be negative, e.g. the first glyph's
        //       outline extends a little out to the left further than the layout x origin 0.0
        let all_px_bounds = glyphs.iter().map(|g| g.px_bounds()).reduce(|mut b, next| {
            b.min.x = b.min.x.min(next.min.x);
            b.max.x = b.max.x.max(next.max.x);
            b.min.y = b.min.y.min(next.min.y);
            b.max.y = b.max.y.max(next.max.y);
            b
        })?;

        // Size the pixmap to the visible glyph ink, not the font's full ascent
        // line box, so the title bar can center the actual text pixels.
        let width = all_px_bounds.width().max(1.0) as u32;
        let mut pixmap = Pixmap::new(width, all_px_bounds.height().max(1.0) as u32)?;
        let pixels = pixmap.pixels_mut();

        for glyph in glyphs {
            let bounds = glyph.px_bounds();
            // calc top/left ords in pixmap space
            // pixmap-x=0 means the *left most pixel*, equivalent to
            // px_bounds.min.x which *may be non-zero* (and similarly with y)
            // so `- px_bounds.min` converts the left-most/top-most to 0
            let pixmap_left = (bounds.min.x - all_px_bounds.min.x) as i32;
            let pixmap_top = (bounds.min.y - all_px_bounds.min.y) as i32;
            glyph.draw(|x, y, c| {
                // `ab_glyph` may return values greater than 1.0, but they are defined to be
                // same as 1.0. For our purposes, we need to constrain this value.
                let c = c.min(1.0);

                let px = pixmap_left + x as i32;
                let py = pixmap_top + y as i32;
                if px < 0 || py < 0 {
                    return;
                }
                let p_idx = py as u32 * width + px as u32;
                let Some(pixel) = pixels.get_mut(p_idx as usize) else {
                    debug_assert!(
                        false,
                        "oob pixel: x={x} y={y} top={pixmap_top} left={pixmap_left}, w={width}"
                    );
                    return;
                };

                let old_alpha_u8 = pixel.alpha();

                let new_alpha = c + (old_alpha_u8 as f32 / 255.0);
                if let Some(px) = PremultipliedColorU8::from_rgba(
                    (self.color.red() * new_alpha * 255.0) as _,
                    (self.color.green() * new_alpha * 255.0) as _,
                    (self.color.blue() * new_alpha * 255.0) as _,
                    (new_alpha * 255.0) as _,
                ) {
                    *pixel = px;
                }
            })
        }

        Some(pixmap)
    }

    /// Simple single-line glyph layout starting from `(0, ascent)`.
    fn layout<P: Font, F: Font>(
        &self,
        primary: &PxScaleFont<P>,
        fallback: Option<&PxScaleFont<F>>,
    ) -> Vec<OutlinedGlyph> {
        let mut caret = point(0.0, primary.ascent());
        let mut last_primary: Option<Glyph> = None;
        let mut last_fallback: Option<Glyph> = None;
        let mut target = Vec::new();
        for c in self.title.chars() {
            if c.is_control() {
                continue;
            }
            let use_fallback = fallback.filter(|font| {
                primary.glyph_id(c).0 == 0 && font.glyph_id(c).0 != 0
            });
            if let Some(font) = use_fallback {
                last_primary = None;
                let mut glyph = font.scaled_glyph(c);
                if let Some(previous) = last_fallback.take() {
                    caret.x += font.kern(previous.id, glyph.id);
                }
                glyph.position = caret;
                caret.x += font.h_advance(glyph.id);
                last_fallback = Some(glyph.clone());
                if let Some(outlined) = font.outline_glyph(glyph) {
                    target.push(outlined);
                }
            } else {
                last_fallback = None;
                let mut glyph = primary.scaled_glyph(c);
                if let Some(previous) = last_primary.take() {
                    caret.x += primary.kern(previous.id, glyph.id);
                }
                glyph.position = caret;
                caret.x += primary.h_advance(glyph.id);
                last_primary = Some(glyph.clone());
                if let Some(outlined) = primary.outline_glyph(glyph) {
                    target.push(outlined);
                }
            }
        }
        target
    }
}

/// Parse the memmapped system font or fallback to built-in cantarell.
fn parse_font(sys_font: &Option<LoadedFont>) -> FontRef<'_> {
    match sys_font {
        Some(loaded) => FontRef::try_from_slice_and_index(&loaded.mmap, loaded.index)
            .map(|mut f| {
                // basic "bold" handling for variable fonts
                if loaded.bold {
                    f.set_variation(b"wght", 700.0);
                }
                f
            })
            .unwrap_or_else(|_| cantarell()),
        None => cantarell(),
    }
}

#[allow(clippy::unwrap_used)]
fn cantarell() -> FontRef<'static> {
    // We control the default font, so I guess it's fine to unwrap it
    FontRef::try_from_slice(CANTARELL).unwrap()
}

fn load_font(pref: &FontPreference) -> Option<LoadedFont> {
    let (file, index) = font_file_matching(pref)?;
    let mmap = mmap(&file)?;
    Some(LoadedFont {
        mmap,
        index,
        bold: pref
            .style
            .as_deref()
            .is_some_and(|style| style.eq_ignore_ascii_case("bold")),
    })
}

/// Font-config without dynamically linked dependencies. The face index is
/// required for TrueType collections: Noto Sans CJK ships JP/KR/SC/TC/HK in
/// one `.ttc`, and loading index 0 would silently draw Japanese glyph variants.
fn font_file_matching(pref: &FontPreference) -> Option<(File, u32)> {
    let mut pattern = pref.name.clone();
    if let Some(style) = &pref.style {
        pattern.push(':');
        pattern.push_str(style);
    }
    font_file_for_pattern(&pattern)
}

fn font_file_for_pattern(pattern: &str) -> Option<(File, u32)> {
    // Droidloom's old presenter wrapper exported a private FONTCONFIG_FILE
    // that replaced the body font with a mono CJK face because ab_glyph had
    // no fallback. Resolve the real system fonts here so that workaround can
    // be removed without changing title typography.
    let output = Command::new("fc-match")
        .env_remove("FONTCONFIG_FILE")
        .env_remove("FONTCONFIG_PATH")
        .arg("-f")
        .arg("%{file}\n%{index}\n")
        .arg(pattern)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let mut lines = stdout.lines();
    let path = lines.next()?.trim();
    let index = lines
        .next()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    File::open(path).ok().map(|file| (file, index))
}

/// Ask fontconfig for a face that covers the characters missing from the
/// system body font. A charset pattern lets fontconfig choose the locale's
/// normal fallback (e.g. Noto Sans CJK SC for Chinese) rather than a mono font.
fn fallback_font(missing: &str) -> Option<LoadedFont> {
    let charset = missing
        .chars()
        .take(16)
        .map(|c| format!("{:x}", u32::from(c)))
        .collect::<Vec<_>>()
        .join(" ");
    let (file, index) = font_file_for_pattern(&format!(":charset={charset}"))?;
    Some(LoadedFont {
        mmap: mmap(&file)?,
        index,
        bold: false,
    })
}

fn mmap(file: &File) -> Option<memmap2::Mmap> {
    // Safety: System font files are not expected to be mutated during use
    unsafe { memmap2::Mmap::map(file).ok() }
}
