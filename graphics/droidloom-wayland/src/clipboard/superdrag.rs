//! Screenshot analysis for system-wide long-press drag from Android apps.
//!
//! Android apps may hide their view tree from accessibility services, so the
//! presenter works from a window screenshot instead.  Text and image selection
//! runs in a small Python helper because the host already ships OpenCV and
//! Tesseract for the desktop; the Rust presenter only transports the PNG and
//! turns the result into a drag payload.

use super::{MAX_TEXT, wire};
use serde::Deserialize;
use std::{
    fs,
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[derive(Debug)]
pub(super) enum Payload {
    Text {
        text: String,
        preview: Option<String>,
    },
    Image {
        file: Arc<tempfile::NamedTempFile>,
        name: String,
        mime: String,
        preview: Option<String>,
    },
}

pub(super) struct Hint {
    pub kind: String,
    pub text: Option<String>,
    pub exact_text: Option<String>,
    pub bounds: Option<(f64, f64, f64, f64)>,
}

#[derive(Deserialize)]
struct HelperResult {
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    preview_b64: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl Payload {
    pub(super) fn into_clip(self, id: String) -> Option<wire::Clip> {
        match self {
            Payload::Text { text, preview } => {
                if text.trim().is_empty() || text.len() > MAX_TEXT {
                    return None;
                }
                let description = wire::Description {
                    id,
                    base: 0,
                    text: Some(text.clone()),
                    html: None,
                    blobs: Vec::new(),
                    drag_task: None,
                    source_task: None,
                    preview: valid_preview(preview),
                    drag_x: None,
                    drag_y: None,
                };
                description.validate().ok()?;
                Some(wire::Clip {
                    description,
                    files: Vec::new(),
                })
            }
            Payload::Image {
                file,
                name,
                mime,
                preview,
            } => {
                let size = fs::metadata(file.path()).ok()?.len();
                if size == 0 || size > wire::MAX_BYTES {
                    return None;
                }
                let description = wire::Description {
                    id,
                    base: 0,
                    text: None,
                    html: None,
                    blobs: vec![wire::Blob { mime, name, size }],
                    drag_task: None,
                    source_task: None,
                    preview: valid_preview(preview),
                    drag_x: None,
                    drag_y: None,
                };
                description.validate().ok()?;
                Some(wire::Clip {
                    description,
                    files: vec![file],
                })
            }
        }
    }
}

fn valid_preview(preview: Option<String>) -> Option<String> {
    preview.filter(|value| {
        !value.is_empty()
            && value.len() <= wire::MAX_PREVIEW
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    })
}

fn helper_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DROIDLOOM_SUPERDRAG_HELPER") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(directory) = exe.parent() {
            candidates.push(directory.join("superdrag_analyze.py"));
        }
    }
    candidates.push(PathBuf::from("/usr/lib/droidloom/superdrag_analyze.py"));
    candidates.push(PathBuf::from(
        "/usr/local/libexec/droidloom-superdrag-analyze.py",
    ));
    candidates.into_iter().find(|path| path.is_file())
}

pub(super) fn exact_image(
    file: Arc<tempfile::NamedTempFile>,
    name: String,
    mime: String,
    preview: Option<String>,
) -> Option<Payload> {
    let size = fs::metadata(file.path()).ok()?.len();
    if size == 0
        || size > wire::MAX_BYTES
        || name.is_empty()
        || name.len() > 255
        || name.chars().any(char::is_control)
        || mime.len() > 128
        || !mime.starts_with("image/")
        || mime.chars().any(char::is_control)
    {
        return None;
    }
    Some(Payload::Image {
        file,
        name,
        mime,
        preview: valid_preview(preview),
    })
}

pub(super) fn analyze(
    screenshot: &tempfile::NamedTempFile,
    nx: f64,
    ny: f64,
    directory: &Path,
    hint: Option<Hint>,
) -> io::Result<Payload> {
    let helper = helper_path().ok_or_else(wire::invalid)?;
    let output = tempfile::Builder::new()
        .prefix("super-crop-")
        .suffix(".png")
        .tempfile_in(directory)?;
    let output_path = output.path().to_path_buf();
    let hint_text = hint.as_ref().and_then(|hint| hint.text.clone());
    let exact_text = hint.as_ref().and_then(|hint| hint.exact_text.clone());
    let preferred_text = exact_text.clone().or_else(|| hint_text.clone());
    let mut command = Command::new("python3");
    command
        .arg(&helper)
        .arg(screenshot.path())
        .arg(format!("{:.6}", nx.clamp(0.0, 1.0)))
        .arg(format!("{:.6}", ny.clamp(0.0, 1.0)))
        .arg(&output_path);
    if let Some(hint) = hint.as_ref()
        && let Some((left, top, right, bottom)) = hint.bounds
    {
        command
            .arg("--hint-kind")
            .arg(&hint.kind)
            .arg("--hint-bounds")
            .arg(format!("{:.6},{:.6},{:.6},{:.6}", left, top, right, bottom));
    }
    let result = command
        .output()
        .map_err(|error| io::Error::other(error.to_string()))?;
    if !result.status.success() {
        eprintln!(
            "Droidloom super drag: helper failed status={:?} stderr={} stdout={}",
            result.status.code(),
            String::from_utf8_lossy(&result.stderr),
            String::from_utf8_lossy(&result.stdout)
        );
        if let Some(text) = preferred_text {
            let text = text.trim().to_string();
            if !text.is_empty() && text.len() <= MAX_TEXT {
                return Ok(Payload::Text { text, preview: None });
            }
        }
        return Err(wire::invalid());
    }
    let parsed: HelperResult = serde_json::from_slice(&result.stdout).map_err(|error| {
        eprintln!(
            "Droidloom super drag: helper output invalid ({error}): {}",
            String::from_utf8_lossy(&result.stdout)
        );
        wire::invalid()
    })?;
    match parsed.kind.as_str() {
        "text" => {
            if parsed.preview_b64.is_some() && valid_preview(parsed.preview_b64.clone()).is_none() {
                eprintln!(
                    "Droidloom super drag: text preview rejected ({:?})",
                    parsed.preview_b64.as_ref().map(String::len)
                );
            }
            drop(output);
            let text = preferred_text
                .or(parsed.text)
                .unwrap_or_default()
                .trim()
                .to_string();
            if text.is_empty() || text.len() > MAX_TEXT {
                eprintln!("Droidloom super drag: text rejected len={}", text.len());
                return Err(wire::invalid());
            }
            Ok(Payload::Text {
                text,
                preview: valid_preview(parsed.preview_b64),
            })
        }
        "image" => {
            let size = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                eprintln!("Droidloom super drag: image crop empty");
                return Err(wire::invalid());
            }
            let name = format!("super-image-{}.png", std::process::id());
            Ok(Payload::Image {
                file: Arc::new(output),
                name,
                mime: "image/png".into(),
                preview: valid_preview(parsed.preview_b64),
            })
        }
        other => {
            if let Some(text) = exact_text {
                let text = text.trim().to_string();
                if !text.is_empty() && text.len() <= MAX_TEXT {
                    return Ok(Payload::Text {
                        text,
                        preview: valid_preview(parsed.preview_b64),
                    });
                }
            }
            eprintln!(
                "Droidloom super drag: helper found nothing kind={other} reason={:?} error={:?}",
                parsed.reason, parsed.error
            );
            drop(output);
            Err(wire::invalid())
        }
    }
}
