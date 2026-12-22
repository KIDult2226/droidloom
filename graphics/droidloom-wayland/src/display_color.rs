use std::fs;

use droidloom_denial_protocol::{DisplayColor, color_mode, hdr_type};

const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
const CTA_EXTENSION_TAG: u8 = 0x02;
const CTA_EXTENDED_TAG: u8 = 0x07;
const CTA_COLORIMETRY: u8 = 0x05;
const CTA_HDR_STATIC_METADATA: u8 = 0x06;

/// Read the HDR and color capabilities of the panel behind Wayland connector
/// `name`, falling back to SDR when no EDID is available.
pub(crate) fn for_connector(name: Option<&str>) -> DisplayColor {
    connector_edid(name)
        .as_deref()
        .and_then(parse_edid)
        .unwrap_or_else(DisplayColor::sdr)
}

fn connector_edid(name: Option<&str>) -> Option<Vec<u8>> {
    let entries = fs::read_dir("/sys/class/drm").ok()?;
    let mut fallback = None;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(entry_name) = file_name.to_str() else {
            continue;
        };
        if !entry_name.starts_with("card") || entry_name.contains("Writeback") {
            continue;
        }
        let matched = match name {
            Some(name) => {
                entry_name == name
                    || entry_name
                        .strip_suffix(name)
                        .is_some_and(|prefix| prefix.ends_with('-'))
            }
            None => true,
        };
        if !matched {
            continue;
        }
        let Ok(edid) = fs::read(entry.path().join("edid")) else {
            continue;
        };
        if edid.is_empty() {
            continue;
        }
        if name.is_some() {
            return Some(edid);
        }
        fallback.get_or_insert(edid);
    }
    fallback
}

fn parse_edid(edid: &[u8]) -> Option<DisplayColor> {
    if edid.len() < 128 || edid[..8] != EDID_HEADER {
        return None;
    }
    let extension_count = usize::from(edid[126]);
    let mut hdr_types = 0;
    let mut color_modes = color_mode::NATIVE | color_mode::SRGB;
    let mut bt2020 = false;
    let mut max_cll = None;
    let mut max_fall = None;
    let mut min_cll = None;

    for index in 1..=extension_count {
        let Some(start) = index.checked_mul(128) else {
            break;
        };
        let Some(extension) = edid.get(start..start + 128) else {
            break;
        };
        if extension[0] != CTA_EXTENSION_TAG || extension[1] < 3 {
            continue;
        }
        let data_end = usize::from(extension[2]);
        if !(4..=127).contains(&data_end) {
            continue;
        }
        let mut offset = 4;
        while offset < data_end {
            let header = extension[offset];
            let tag = header >> 5;
            let length = usize::from(header & 0x1f);
            let payload_start = offset + 1;
            let Some(payload_end) = payload_start.checked_add(length) else {
                break;
            };
            if payload_end > data_end {
                break;
            }
            let payload = &extension[payload_start..payload_end];
            if tag == CTA_EXTENDED_TAG && !payload.is_empty() {
                match payload[0] {
                    CTA_COLORIMETRY if payload.len() >= 2 => {
                        // BT.2020 RGB/YCC flags advertise a wide-gamut panel.
                        if payload[1] & 0xe0 != 0 {
                            bt2020 = true;
                        }
                    }
                    CTA_HDR_STATIC_METADATA if payload.len() >= 3 => {
                        let eotf = payload[1];
                        if eotf & (1 << 2) != 0 {
                            hdr_types |= hdr_type::HDR10;
                        }
                        if eotf & (1 << 3) != 0 {
                            hdr_types |= hdr_type::HLG;
                        }
                        if payload.len() >= 4 {
                            let value = u32::from(payload[3]);
                            if value != 0 {
                                max_cll = Some(value);
                            }
                        }
                        if payload.len() >= 5 {
                            let value = u32::from(payload[4]);
                            if value != 0 {
                                max_fall = Some(value);
                            }
                        }
                        if payload.len() >= 6 {
                            min_cll = Some(u32::from(payload[5]));
                        }
                    }
                    _ => {}
                }
            }
            offset = payload_end;
        }
    }

    if bt2020 {
        color_modes |= color_mode::DISPLAY_BT2020 | color_mode::BT2020;
    }
    if hdr_types & hdr_type::HDR10 != 0 {
        color_modes |= color_mode::BT2100_PQ;
    }
    if hdr_types & hdr_type::HLG != 0 {
        color_modes |= color_mode::BT2100_HLG;
    }
    let max_cd = max_cll.map_or(0.0, luminance_cd);
    Some(DisplayColor {
        hdr_types,
        color_modes,
        max_luminance_millicd: (max_cd * 1000.0).round() as u32,
        max_average_luminance_millicd: max_fall
            .map_or(0, |value| (luminance_cd(value) * 1000.0).round() as u32),
        min_luminance_microcd: min_cll.map_or(0, |value| {
            let ratio = f64::from(value) / 255.0;
            (max_cd * ratio * ratio / 100.0 * 1_000_000.0).round() as u32
        }),
    })
}

fn luminance_cd(value: u32) -> f64 {
    50.0 * 2_f64.powf(f64::from(value) / 32.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr_edid() -> [u8; 256] {
        let mut edid = [0u8; 256];
        edid[..8].copy_from_slice(&EDID_HEADER);
        edid[126] = 1;
        let cta = &mut edid[128..];
        cta[..15].copy_from_slice(&[
            0x02, 0x03, 0x0f, 0x00, 0xe3, 0x05, 0xc0, 0x00, 0xe6, 0x06, 0x04, 0x01, 0x93, 0x73,
            0x16,
        ]);
        edid
    }

    #[test]
    fn parses_hdr10_static_metadata() {
        let color = parse_edid(&hdr_edid()).unwrap();
        assert_eq!(color.hdr_types, hdr_type::HDR10);
        assert_ne!(color.color_modes & color_mode::BT2020, 0);
        assert_ne!(color.color_modes & color_mode::DISPLAY_BT2020, 0);
        assert_ne!(color.color_modes & color_mode::BT2100_PQ, 0);
        assert_eq!(color.max_luminance_millicd, 1_207_332);
        assert_eq!(color.max_average_luminance_millicd, 603_666);
        assert_eq!(color.min_luminance_microcd, 89_865);
    }

    #[test]
    fn rejects_non_edid_and_defaults_to_sdr() {
        assert!(parse_edid(&[0u8; 128]).is_none());
        assert_eq!(parse_edid(&hdr_edid()).unwrap().hdr_types, hdr_type::HDR10);
        let mut plain = [0u8; 128];
        plain[..8].copy_from_slice(&EDID_HEADER);
        assert_eq!(
            parse_edid(&plain).unwrap().color_modes,
            color_mode::NATIVE | color_mode::SRGB
        );
    }
}
