//! Android names the device after its host.
//!
//! Prefer the host's hardware model from machine-info over a diagnostic
//! device-tree description. The maker is the tree model's first word when its first
//! compatible names the same vendor, as in `oneplus,iceland` for "OnePlus Pad
//! 4"; Android reports it as manufacturer and brand. The device name is the host's pretty hostname, else its hostname;
//! Android's system server copies it into `Settings.Global.DEVICE_NAME`.
//!
//! The chassis decides which Android alarms may wake the host from suspend: all
//! of them on a phone or tablet, only alarm clocks on a computer.

use std::fs;

const DEVICE_TREE_MODEL: &str = "/sys/firmware/devicetree/base/model";
const DEVICE_TREE_COMPATIBLE: &str = "/sys/firmware/devicetree/base/compatible";
const DEVICE_TREE_CHASSIS: &str = "/sys/firmware/devicetree/base/chassis-type";
const DMI_CHASSIS: &str = "/sys/class/dmi/id/chassis_type";
const MACHINE_INFO: &str = "/etc/machine-info";
const HOSTNAME: &str = "/proc/sys/kernel/hostname";
const DEFAULT_MODEL: &str = "Droidloom";
const DEFAULT_BRAND: &str = "Droidloom";
const DEFAULT_DEVICE: &str = "droidloom";
/// Android's limit for a property value, without the terminating NUL.
const VALUE_BYTES: usize = 91;
const DEVICE_BYTES: usize = 32;
const PRODUCT_PARTITIONS: [&str; 9] = [
    "bootimage",
    "system",
    "system_ext",
    "vendor",
    "odm",
    "product",
    "system_dlkm",
    "vendor_dlkm",
    "odm_dlkm",
];
const MODEL_PROPERTIES: [&str; 2] = ["ro.product.model", "ro.product.product.model"];
const MANUFACTURER_PROPERTIES: [&str; 2] = [
    "ro.product.manufacturer",
    "ro.product.product.manufacturer",
];
const BRAND_PROPERTIES: [&str; 2] = ["ro.product.brand", "ro.product.product.brand"];
const DEVICE_PROPERTIES: [&str; 3] = [
    "ro.product.device",
    "ro.product.product.device",
    "ro.build.product",
];
const NAME_PROPERTIES: [&str; 2] = ["ro.product.name", "ro.product.product.name"];
/// Y900 / TB522FU official Lenovo/ZUXOS identity, verified from stock A17 getprop
/// (`TB522FU_CN_OPEN_USER_Q32800.1_A17_ZUXOS_2.5.10.076_ST_261103`).
const Y900_MANUFACTURER: &str = "LENOVO";
const Y900_MODEL: &str = "TB522FU";
const Y900_DEVICE: &str = "TB522FU";
const Y900_PRODUCT: &str = "TB522FU_PRC";
const Y900_DISPLAY_ZH: &str = "联想平板 拯救者 Y900 13";
const Y900_DISPLAY_EN: &str = "LenovoTab LEGION Y900 13";
pub(crate) const DEVICE_NAME_PROPERTY: &str = "ro.droidloom.device_name";
const CHASSIS_PROPERTY: &str = "ro.droidloom.chassis";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub model: String,
    pub maker: Option<String>,
    pub device: String,
    pub product: String,
    pub name: Option<String>,
    /// As hostnamectl names it; only `handset` and `tablet` matter.
    pub chassis: Option<String>,
}

impl Identity {
    pub(crate) fn brand(&self) -> &str {
        self.maker.as_deref().unwrap_or(DEFAULT_BRAND)
    }
}

fn is_y900_hardware(identity: &Identity) -> bool {
    identity.chassis.as_deref() == Some("tablet")
        && identity.model == Y900_MODEL
        && identity.device == "y900"
}

fn is_y900_tablet(identity: &Identity) -> bool {
    identity.chassis.as_deref() == Some("tablet")
        && identity.model == Y900_MODEL
        && identity.device == Y900_DEVICE
        && identity.product == Y900_PRODUCT
}

/// The host-wake alarm policy reads `ro.droidloom.chassis`: a tablet may wake
/// the host for any Android alarm, a computer only for alarm clocks. The Y900
/// keeps tablet product characteristics but has a suspend-capable host, so it
/// uses the computer alarm policy.
fn alarm_chassis(identity: &Identity) -> Option<&str> {
    if is_y900_tablet(identity) {
        Some("computer")
    } else {
        identity.chassis.as_deref()
    }
}

pub(crate) fn host() -> Identity {
    let read = |path| fs::read_to_string(path).ok();
    let tree_model = read(DEVICE_TREE_MODEL).and_then(|model| value(&model));
    let compatible = read(DEVICE_TREE_COMPATIBLE);
    let maker = tree_model
        .as_deref()
        .zip(compatible.as_deref())
        .and_then(|(model, compatible)| maker(model, compatible));
    let device = compatible
        .as_deref()
        .and_then(device_code)
        .unwrap_or_else(|| DEFAULT_DEVICE.to_owned());
    let product = product_name(&device);
    let info = read(MACHINE_INFO);
    let model = info
        .as_deref()
        .and_then(|info| machine_info(info, "HARDWARE_MODEL"))
        .or(tree_model)
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let name = info
        .as_deref()
        .and_then(|info| machine_info(info, "PRETTY_HOSTNAME"))
        .or_else(|| read(HOSTNAME).and_then(|name| value(&name)));
    let chassis = info
        .as_deref()
        .and_then(|info| machine_info(info, "CHASSIS"))
        .or_else(|| read(DEVICE_TREE_CHASSIS).and_then(|chassis| value(&chassis)))
        .or_else(|| read(DMI_CHASSIS).and_then(|number| dmi_chassis(&number)));
    let mut identity = Identity { model, maker, device, product, name, chassis };
    if is_y900_hardware(&identity) {
        // Use the official Android product identity from the stock ZUXOS
        // firmware instead of the kernel codename (`y900`).
        identity.device = Y900_DEVICE.to_owned();
        identity.product = Y900_PRODUCT.to_owned();
    }
    identity
}

/// The SMBIOS chassis types that are phones and tablets. Laptops, convertibles
/// and detachables stay unnamed: they are computers.
fn dmi_chassis(number: &str) -> Option<String> {
    match number.trim() {
        "11" => Some("handset".to_owned()),
        "30" => Some("tablet".to_owned()),
        _ => None,
    }
}

/// The model's first word, when the first compatible's vendor prefix is that
/// word in lower case.
fn maker(model: &str, compatible: &str) -> Option<String> {
    let word = model.split_whitespace().next()?;
    let (vendor, _) = compatible.split('\0').next()?.split_once(',')?;
    (vendor == word.to_lowercase()).then(|| word.to_owned())
}

/// The board codename from the first devicetree compatible (`vendor,board`).
fn device_code(compatible: &str) -> Option<String> {
    let (_, board) = compatible.split('\0').next()?.split_once(',')?;
    let clean: String = board
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    let clean = clean.trim_matches(|c| matches!(c, '_' | '-' | '.'));
    (!clean.is_empty() && clean.len() <= DEVICE_BYTES).then(|| clean.to_owned())
}

fn product_name(device: &str) -> String {
    if device == DEFAULT_DEVICE {
        DEFAULT_DEVICE.to_owned()
    } else {
        format!("{DEFAULT_DEVICE}_{device}")
    }
}

/// Maps a partition-scoped `ro.product.<partition>.<field>` property key to its
/// host-derived replacement value.
pub(crate) fn partition_property<'a>(key: &str, identity: &'a Identity) -> Option<&'a str> {
    let field = if let Some(rest) = key.strip_prefix("ro.product.") {
        match rest.split_once('.') {
            Some((partition, field)) if PRODUCT_PARTITIONS.contains(&partition) => field,
            None => rest,
            Some(_) => return None,
        }
    } else if key == "ro.build.product" {
        return Some(identity.device.as_str());
    } else {
        return None;
    };
    match field {
        "brand" => Some(identity.brand()),
        "manufacturer" => Some(if is_y900_tablet(identity) {
            Y900_MANUFACTURER
        } else {
            identity.brand()
        }),
        "model" => Some(identity.model.as_str()),
        "device" => Some(identity.device.as_str()),
        "name" => Some(identity.product.as_str()),
        _ => None,
    }
}

/// Replaces the image's model, brand, device, product name, and device name in
/// product properties, which Android loads last.
pub(crate) fn product_properties(original: &str, identity: &Identity) -> String {
    let tablet = identity.chassis.as_deref() == Some("tablet");
    // The Android image has no panel density. A wm override alone leaves apps
    // comparing the fallback 213 dpi against the tablet's logical 400 dpi.
    // Guest Turnip's assisted submit can block Flutter during Surface changes.
    // The pinned phone base image did not inherit window_extensions.mk, so
    // enable Activity Embedding for all apps and Settings' own two-pane rules.
    let y900 = is_y900_tablet(identity);
    let panel_defaults = [
        ("ro.sf.lcd_density", "400"),
        ("vendor.display.lcd_density", "400"),
        ("debug.mesa.vk.enable.submit.thread", "false"),
        ("persist.wm.extensions.activity_embedding_guard_with_android_15", "false"),
        ("persist.settings.large_screen_opt.enabled", "true"),
    ];
    // Official stock ZUXOS display/market properties, kept separate from the
    // non-stock compatibility hints below.
    let official_y900 = [
        ("ro.product.display", Y900_DISPLAY_ZH),
        ("ro.product.en.display", Y900_DISPLAY_EN),
        ("ro.config.lgsi.market_name", Y900_DISPLAY_ZH),
        ("ro.config.lgsi.en.market_name", Y900_DISPLAY_EN),
        ("ro.config.lgsi.short_market_name", Y900_DISPLAY_ZH),
        // Official stock ZUXOS pad markers. In particular QQ/TIM on Lenovo
        // checks ro.config.zui.devicetype (PAD/PAD_WITH_SIM) for pad mode.
        ("ro.config.zui.devicetype", "PAD"),
        ("ro.odm.lenovo.device", "tablet"),
        ("ro.config.lgsi.device.type", "pad"),
    ];
    // Extra tablet markers sometimes read by Chinese apps/modules; not official
    // Lenovo firmware properties.
    let compatibility_y900 = [
        ("persist.sys.app.layout", "tablet"),
        // I-Am-Pad-Ultra's QQ/TIM COW override (note the stock spelling).
        ("persist.sys.muiltdisplay_type", "0"),
        ("ro.product.characteristics", "tablet"),
        ("ro.product.marketname", Y900_DISPLAY_EN),
        ("ro.product.product.marketname", Y900_DISPLAY_EN),
    ];
    let overrides = if y900 { &panel_defaults[..] } else { &[] };
    let mut output = String::with_capacity(original.len() + 512);
    for line in original.lines() {
        if line.split_once('=').is_some_and(|(key, _)| {
            let key = key.trim();
            MODEL_PROPERTIES.contains(&key)
                || MANUFACTURER_PROPERTIES.contains(&key)
                || BRAND_PROPERTIES.contains(&key)
                || DEVICE_PROPERTIES.contains(&key)
                || NAME_PROPERTIES.contains(&key)
                || key == DEVICE_NAME_PROPERTY
                || key == CHASSIS_PROPERTY
                || (tablet && key == "ro.build.characteristics")
                || overrides.iter().any(|(name, _)| *name == key)
                || (y900
                    && (official_y900.iter().any(|(name, _)| *name == key)
                        || compatibility_y900.iter().any(|(name, _)| *name == key)))
        }) {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    for key in MODEL_PROPERTIES {
        output.push_str(&format!("{key}={}\n", identity.model));
    }
    let brand = identity.brand();
    let manufacturer = if y900 { Y900_MANUFACTURER } else { brand };
    for key in MANUFACTURER_PROPERTIES {
        output.push_str(&format!("{key}={manufacturer}\n"));
    }
    for key in BRAND_PROPERTIES {
        output.push_str(&format!("{key}={brand}\n"));
    }
    for key in DEVICE_PROPERTIES {
        output.push_str(&format!("{key}={}\n", identity.device));
    }
    let product_name = identity.product.as_str();
    for key in NAME_PROPERTIES {
        output.push_str(&format!("{key}={product_name}\n"));
    }
    if let Some(name) = &identity.name {
        output.push_str(&format!("{DEVICE_NAME_PROPERTY}={name}\n"));
    }
    if let Some(chassis) = alarm_chassis(identity) {
        output.push_str(&format!("{CHASSIS_PROPERTY}={chassis}\n"));
    }
    // Apps use the Android property, not the private alarm-policy property.
    if tablet {
        output.push_str("ro.build.characteristics=tablet\n");
    }
    for (key, value) in overrides {
        output.push_str(&format!("{key}={value}\n"));
    }
    if y900 {
        for (key, value) in official_y900 {
            output.push_str(&format!("{key}={value}\n"));
        }
        for (key, value) in compatibility_y900 {
            output.push_str(&format!("{key}={value}\n"));
        }
    }
    output
}

/// A value from machine-info(5), which is environment-file syntax.
fn machine_info(info: &str, name: &str) -> Option<String> {
    let raw = info.lines().find_map(|line| {
        let (key, raw) = line.trim().split_once('=')?;
        (key.trim() == name).then_some(raw.trim())
    })?;
    let unquoted = match raw.as_bytes() {
        [b'"', .., b'"'] if raw.len() >= 2 => {
            let mut text = String::new();
            let mut escaped = false;
            for c in raw[1..raw.len() - 1].chars() {
                if escaped || c != '\\' {
                    text.push(c);
                    escaped = false;
                } else {
                    escaped = true;
                }
            }
            text
        }
        [b'\'', .., b'\''] if raw.len() >= 2 => raw[1..raw.len() - 1].to_owned(),
        _ => raw.to_owned(),
    };
    value(&unquoted)
}

/// One property line: no control characters, at most Android's length.
fn value(text: &str) -> Option<String> {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut clean = clean.trim();
    while clean.len() > VALUE_BYTES {
        let mut end = VALUE_BYTES;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean = clean[..end].trim_end();
    }
    (!clean.is_empty()).then(|| clean.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_tree_model_is_cleaned() {
        assert_eq!(value("OnePlus 12R\0").as_deref(), Some("OnePlus 12R"));
        assert_eq!(value("\0\n"), None);
        let long = "é".repeat(60);
        assert!(value(&long).unwrap().len() <= VALUE_BYTES);
    }

    #[test]
    fn machine_info_reads_quoted_and_plain_values() {
        let info = "CHASSIS=handset\nPRETTY_HOSTNAME=\"Kai's \\\"phone\\\"\"\n";
        assert_eq!(machine_info(info, "PRETTY_HOSTNAME").as_deref(), Some("Kai's \"phone\""));
        assert_eq!(
            machine_info("PRETTY_HOSTNAME=Aston", "PRETTY_HOSTNAME").as_deref(),
            Some("Aston")
        );
        assert_eq!(machine_info("PRETTY_HOSTNAME=''", "PRETTY_HOSTNAME"), None);
        assert_eq!(machine_info("CHASSIS=handset", "PRETTY_HOSTNAME"), None);
        assert_eq!(machine_info(info, "CHASSIS").as_deref(), Some("handset"));
    }

    #[test]
    fn only_dmi_phones_and_tablets_are_named() {
        assert_eq!(dmi_chassis("11\n").as_deref(), Some("handset"));
        assert_eq!(dmi_chassis("30\n").as_deref(), Some("tablet"));
        for computer in ["3", "9", "10", "31", "32"] {
            assert_eq!(dmi_chassis(computer), None);
        }
    }

    #[test]
    fn replaces_the_image_identity_and_keeps_everything_else() {
        let identity = Identity {
            model: "OnePlus 12R".into(),
            maker: Some("OnePlus".into()),
            device: "aston".into(),
            product: "droidloom_aston".into(),
            name: Some("AstonDenial".into()),
            chassis: Some("handset".into()),
        };
        let input = "# image\nro.product.product.model=Cuttlefish arm64 phone\nro.product.product.brand=generic\nro.product.product.device=vsoc_arm64_only\nro.product.product.name=aosp_cf\n";
        let result = product_properties(input, &identity);
        assert_eq!(
            result,
            "# image\nro.product.model=OnePlus 12R\nro.product.product.model=OnePlus 12R\nro.product.manufacturer=OnePlus\nro.product.product.manufacturer=OnePlus\nro.product.brand=OnePlus\nro.product.product.brand=OnePlus\nro.product.device=aston\nro.product.product.device=aston\nro.build.product=aston\nro.product.name=droidloom_aston\nro.product.product.name=droidloom_aston\nro.droidloom.device_name=AstonDenial\nro.droidloom.chassis=handset\n"
        );
        assert_eq!(product_properties(&result, &identity), result);
        let unnamed = Identity {
            model: DEFAULT_MODEL.into(),
            maker: None,
            device: DEFAULT_DEVICE.into(),
            product: DEFAULT_DEVICE.into(),
            name: None,
            chassis: None,
        };
        let result = product_properties(input, &unnamed);
        assert!(!result.contains(DEVICE_NAME_PROPERTY));
        assert!(result.contains("ro.product.product.brand=Droidloom\n"));
        assert!(result.contains("ro.product.product.device=droidloom\n"));
        assert!(result.contains("ro.product.product.name=droidloom\n"));
    }

    #[test]
    fn tablet_properties_replace_generic_defaults_without_changing_other_hosts() {
        let info = "HARDWARE_MODEL=TB522FU\nCHASSIS=tablet\n";
        let mut host = Identity {
            model: machine_info(info, "HARDWARE_MODEL").unwrap(),
            maker: Some("Lenovo".into()),
            device: "TB522FU".into(),
            product: "TB522FU_PRC".into(),
            name: None,
            chassis: machine_info(info, "CHASSIS"),
        };
        let image = "ro.build.characteristics=default\nro.sf.lcd_density=213\ndebug.mesa.vk.enable.submit.thread=true\n";
        let tablet = product_properties(image, &host);
        assert!(tablet.contains("ro.product.model=TB522FU\n"));
        assert!(tablet.contains("ro.product.product.model=TB522FU\n"));
        assert!(tablet.contains("ro.product.manufacturer=LENOVO\n"));
        assert!(tablet.contains("ro.product.product.manufacturer=LENOVO\n"));
        assert!(tablet.contains("ro.product.brand=Lenovo\n"));
        assert!(tablet.contains("ro.product.product.brand=Lenovo\n"));
        assert!(tablet.contains("ro.product.device=TB522FU\n"));
        assert!(tablet.contains("ro.product.product.device=TB522FU\n"));
        assert!(tablet.contains("ro.build.product=TB522FU\n"));
        assert!(tablet.contains("ro.product.name=TB522FU_PRC\n"));
        assert!(tablet.contains("ro.product.product.name=TB522FU_PRC\n"));
        assert!(tablet.contains("ro.droidloom.chassis=computer\n"));
        assert!(tablet.contains("ro.build.characteristics=tablet\n"));
        assert!(!tablet.contains("ro.droidloom.chassis=tablet\n"));
        assert!(!tablet.contains("characteristics=default"));
        assert!(tablet.contains("ro.sf.lcd_density=400\n"));
        assert!(tablet.contains("vendor.display.lcd_density=400\n"));
        assert!(tablet.contains("debug.mesa.vk.enable.submit.thread=false\n"));
        assert!(tablet.contains("persist.wm.extensions.activity_embedding_guard_with_android_15=false\n"));
        assert!(tablet.contains("persist.settings.large_screen_opt.enabled=true\n"));
        assert!(tablet.contains("ro.product.display=联想平板 拯救者 Y900 13\n"));
        assert!(tablet.contains("ro.product.en.display=LenovoTab LEGION Y900 13\n"));
        assert!(tablet.contains("ro.config.lgsi.market_name=联想平板 拯救者 Y900 13\n"));
        assert!(tablet.contains("ro.config.lgsi.en.market_name=LenovoTab LEGION Y900 13\n"));
        assert!(tablet.contains("ro.config.lgsi.short_market_name=联想平板 拯救者 Y900 13\n"));
        assert!(tablet.contains("ro.config.zui.devicetype=PAD\n"));
        assert!(tablet.contains("ro.odm.lenovo.device=tablet\n"));
        assert!(tablet.contains("ro.config.lgsi.device.type=pad\n"));
        assert!(tablet.contains("persist.sys.app.layout=tablet\n"));
        assert!(tablet.contains("persist.sys.muiltdisplay_type=0\n"));
        assert!(tablet.contains("ro.product.characteristics=tablet\n"));
        assert!(tablet.contains("ro.product.marketname=LenovoTab LEGION Y900 13\n"));
        assert!(tablet.contains("ro.product.product.marketname=LenovoTab LEGION Y900 13\n"));
        assert!(!tablet.contains("ro.product.name=y900"));
        assert!(!tablet.contains("Lenovo Legion Y900"));
        assert!(!tablet.contains("ro.product.name=droidloom_y900"));
        assert!(!tablet.contains("ro.sf.lcd_density=213"));
        assert!(!tablet.contains("submit.thread=true"));
        assert_eq!(
            partition_property("ro.product.manufacturer", &host),
            Some("LENOVO")
        );
        assert_eq!(partition_property("ro.product.brand", &host), Some("Lenovo"));
        assert_eq!(partition_property("ro.product.device", &host), Some("TB522FU"));
        assert_eq!(partition_property("ro.product.name", &host), Some("TB522FU_PRC"));
        assert_eq!(product_properties(&tablet, &host), tablet);
        host.device = "another-tablet".into();
        let other = product_properties(image, &host);
        assert!(other.contains("ro.sf.lcd_density=213\n"));
        assert!(other.contains("debug.mesa.vk.enable.submit.thread=true\n"));
        assert!(!other.contains("vendor.display.lcd_density="));
        assert!(!other.contains("activity_embedding_guard_with_android_15"));
        assert!(!other.contains("persist.settings.large_screen_opt.enabled"));
        assert!(!other.contains("persist.sys.app.layout"));
        assert!(!other.contains("ro.product.characteristics"));
        assert!(!other.contains("ro.product.marketname"));
        assert!(!other.contains("ro.product.display"));
        assert!(other.contains("ro.droidloom.chassis=tablet\n"));
        assert!(other.contains("ro.product.name=TB522FU_PRC\n"));
        assert!(other.contains("ro.product.manufacturer=Lenovo\n"));
        host.chassis = None;
        assert!(product_properties(image, &host).starts_with(image));
    }

    #[test]
    fn maker_and_device_code_come_from_first_compatible() {
        let compatible = "oneplus,iceland\0qcom,kaanapali\0";
        assert_eq!(maker("OnePlus Pad 4", compatible).as_deref(), Some("OnePlus"));
        assert_eq!(device_code(compatible).as_deref(), Some("iceland"));
        assert_eq!(product_name("iceland"), "droidloom_iceland");
        assert_eq!(product_name("droidloom"), "droidloom");
        assert_eq!(maker("Pad 4", compatible), None);
        assert_eq!(maker("OnePlus Pad 4", "qcom,kaanapali\0"), None);
        assert_eq!(maker("OnePlus Pad 4", "oneplus\0"), None);
        assert_eq!(device_code("oneplus\0"), None);
    }
}
