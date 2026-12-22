//! Minimal PNG decoder for Droidloom's 128x128 app icons.
//!
//! The presenter runs on the host and only needs non-interlaced 8-bit PNGs
//! produced by the application catalog. Decompression goes through the system
//! zlib at runtime so the presenter keeps its frozen link dependencies.

use std::ffi::CString;
use std::os::raw::{c_int, c_ulong};

type Uncompress =
    unsafe extern "C" fn(*mut u8, *mut c_ulong, *const u8, c_ulong) -> c_int;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const MAX_DIMENSION: u32 = 256;
const MAX_INFLATED: usize = 2 * 1024 * 1024;

struct Zlib {
    handle: *mut libc::c_void,
    uncompress: Uncompress,
}

impl Zlib {
    fn load() -> Option<Self> {
        let name = CString::new("libz.so.1").ok()?;
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            return None;
        }
        let symbol = CString::new("uncompress").ok()?;
        let pointer = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
        if pointer.is_null() {
            unsafe { libc::dlclose(handle) };
            return None;
        }
        // SAFETY: `uncompress` is zlib's C entry point with this exact signature.
        let uncompress = unsafe { std::mem::transmute::<*mut libc::c_void, Uncompress>(pointer) };
        Some(Self { handle, uncompress })
    }
}

impl Drop for Zlib {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.handle) };
    }
}

pub(crate) fn decode(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.get(..8)? != &PNG_SIGNATURE[..] {
        return None;
    }
    let mut pos = 8_usize;
    let mut header = None;
    let mut compressed = Vec::new();
    let mut saw_end = false;
    while pos.checked_add(8)? <= bytes.len() {
        let length = be_u32(bytes.get(pos..pos + 4)?)? as usize;
        let kind = bytes.get(pos + 4..pos + 8)?;
        let data_start = pos.checked_add(8)?;
        let data_end = data_start.checked_add(length)?;
        if data_end.checked_add(4)? > bytes.len() {
            return None;
        }
        let data = bytes.get(data_start..data_end)?;
        if kind == b"IHDR" {
            if header.is_some() || length != 13 {
                return None;
            }
            let width = be_u32(data.get(0..4)?)?;
            let height = be_u32(data.get(4..8)?)?;
            let bit_depth = *data.get(8)?;
            let color_type = *data.get(9)?;
            let compression = *data.get(10)?;
            let filter = *data.get(11)?;
            let interlace = *data.get(12)?;
            if width == 0
                || height == 0
                || width > MAX_DIMENSION
                || height > MAX_DIMENSION
                || bit_depth != 8
                || compression != 0
                || filter != 0
                || interlace != 0
            {
                return None;
            }
            let channels = match color_type {
                0 => 1,
                2 => 3,
                4 => 2,
                6 => 4,
                _ => return None,
            };
            header = Some((width, height, color_type, channels));
        } else if kind == b"IDAT" {
            if header.is_none() {
                return None;
            }
            if compressed.len() + data.len() > 2 * 1024 * 1024 {
                return None;
            }
            compressed.extend_from_slice(data);
        } else if kind == b"IEND" {
            saw_end = true;
            break;
        }
        pos = data_end.checked_add(4)?;
    }
    if !saw_end || compressed.is_empty() {
        return None;
    }
    let (width, height, color_type, channels) = header?;
    let row_bytes = (width as usize).checked_mul(channels)?;
    let expected = row_bytes.checked_add(1)?.checked_mul(height as usize)?;
    if expected > MAX_INFLATED {
        return None;
    }
    let mut raw = vec![0_u8; expected];
    let zlib = Zlib::load()?;
    let mut output_length = expected as c_ulong;
    let input_length = compressed.len() as c_ulong;
    // SAFETY: both buffers are live for their declared lengths.
    let status = unsafe {
        (zlib.uncompress)(
            raw.as_mut_ptr(),
            &mut output_length,
            compressed.as_ptr(),
            input_length,
        )
    };
    if status != 0 || output_length as usize != expected {
        return None;
    }

    let mut previous = vec![0_u8; row_bytes];
    let mut pixels = Vec::with_capacity(row_bytes.checked_mul(height as usize)?);
    for y in 0..height as usize {
        let row_start = y.checked_mul(row_bytes + 1)?;
        let row = raw.get(row_start..row_start + row_bytes + 1)?;
        let filter = *row.first()?;
        let source = row.get(1..)?;
        let mut current = vec![0_u8; row_bytes];
        for x in 0..row_bytes {
            let left = if x >= channels {
                *current.get(x - channels)?
            } else {
                0
            };
            let up = *previous.get(x)?;
            let upper_left = if x >= channels {
                *previous.get(x - channels)?
            } else {
                0
            };
            let value = *source.get(x)?;
            let reconstructed = match filter {
                0 => value,
                1 => value.wrapping_add(left),
                2 => value.wrapping_add(up),
                3 => value.wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => value.wrapping_add(paeth(left, up, upper_left)),
                _ => return None,
            };
            *current.get_mut(x)? = reconstructed;
        }
        pixels.extend_from_slice(&current);
        previous = current;
    }

    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let rgba = match color_type {
        6 => pixels,
        2 => {
            if pixels.len() != pixel_count.checked_mul(3)? {
                return None;
            }
            let mut result = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for pixel in pixels.chunks_exact(3) {
                let &[red, green, blue] = pixel else {
                    return None;
                };
                result.extend_from_slice(&[red, green, blue, 0xff]);
            }
            result
        }
        0 => {
            if pixels.len() != pixel_count {
                return None;
            }
            let mut result = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for &gray in &pixels {
                result.extend_from_slice(&[gray, gray, gray, 0xff]);
            }
            result
        }
        4 => {
            if pixels.len() != pixel_count.checked_mul(2)? {
                return None;
            }
            let mut result = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for pixel in pixels.chunks_exact(2) {
                let &[gray, alpha] = pixel else {
                    return None;
                };
                result.extend_from_slice(&[gray, gray, gray, alpha]);
            }
            result
        }
        _ => return None,
    };
    Some((width, height, rgba))
}

fn be_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn paeth(left: u8, up: u8, upper_left: u8) -> u8 {
    let p = i16::from(left) + i16::from(up) - i16::from(upper_left);
    let a = (p - i16::from(left)).abs();
    let b = (p - i16::from(up)).abs();
    let c = (p - i16::from(upper_left)).abs();
    if a <= b && a <= c {
        left
    } else if b <= c {
        up
    } else {
        upper_left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2x2 RGBA: red, half-transparent green, blue, white.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72, 0xb6, 0x0d,
        0x24, 0x00, 0x00, 0x00, 0x18, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x05, 0xc1, 0x01, 0x01, 0x00,
        0x00, 0x08, 0xc3, 0x20, 0xde, 0xdc, 0xe6, 0x13, 0x44, 0x72, 0xa3, 0x8a, 0x07, 0x41, 0xde, 0x07,
        0x7b, 0xde, 0xe9, 0x10, 0x25, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
        0x82,
    ];

    #[test]
    fn decodes_small_rgba_png() {
        let decoded = decode(TINY_PNG);
        let Some((width, height, rgba)) = decoded else {
            panic!("tiny png should decode");
        };
        assert_eq!((width, height), (2, 2));
        assert_eq!(
            rgba,
            vec![
                255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 255
            ]
        );
    }

    #[test]
    fn rejects_malformed_png() {
        assert!(decode(b"not a png").is_none());
        let mut truncated = TINY_PNG.to_vec();
        truncated.truncate(20);
        assert!(decode(&truncated).is_none());
    }
}
