use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use z13helper_core::protocol::LightingState;

const KEYBOARD_ID: &str = "0003:00000B05:00001A30";
const LIGHTBAR_ID: &str = "0003:00000B05:000018C6";
const REPORT_ID: u8 = 0x5d;

pub struct AuraDevices {
    sys_root: PathBuf,
    dev_root: PathBuf,
    devices: HashMap<String, (PathBuf, File)>,
    reconnected: HashSet<String>,
    open_errors: HashMap<String, String>,
}

impl Default for AuraDevices {
    fn default() -> Self {
        Self::new("/sys", "/dev")
    }
}

impl AuraDevices {
    pub fn new(sys_root: impl Into<PathBuf>, dev_root: impl Into<PathBuf>) -> Self {
        Self {
            sys_root: sys_root.into(),
            dev_root: dev_root.into(),
            devices: HashMap::new(),
            reconnected: HashSet::new(),
            open_errors: HashMap::new(),
        }
    }

    pub fn refresh(&mut self) {
        let class = self.sys_root.join("class/hidraw");
        let mut found = HashMap::new();
        for entry in fs::read_dir(class).into_iter().flatten().flatten() {
            let uevent = fs::read_to_string(entry.path().join("device/uevent")).unwrap_or_default();
            let name = if uevent.contains(KEYBOARD_ID) {
                Some("keyboard")
            } else if uevent.contains(LIGHTBAR_ID) {
                Some("lightbar")
            } else {
                None
            };
            if let Some(name) = name {
                let descriptor = entry.path().join("device/report_descriptor");
                if has_aura_report(&descriptor) {
                    found
                        .entry(name.to_owned())
                        .or_insert_with(|| self.dev_root.join(entry.file_name()));
                }
            }
        }
        self.devices.retain(|name, _| found.contains_key(name));
        self.open_errors.retain(|name, _| found.contains_key(name));
        for (name, path) in found {
            let changed = self
                .devices
                .get(&name)
                .is_none_or(|(previous_path, _)| previous_path != &path);
            if changed {
                self.devices.remove(&name);
                match OpenOptions::new().read(true).write(true).open(&path) {
                    Ok(file) => {
                        self.open_errors.remove(&name);
                        self.reconnected.insert(name.clone());
                        self.devices.insert(name, (path, file));
                    }
                    Err(error) => {
                        let error = format!("open Aura {name} {}: {error}", path.display());
                        if self.open_errors.get(&name) != Some(&error) {
                            tracing::warn!(%error, "cannot open Aura device");
                        }
                        self.open_errors.insert(name, error);
                    }
                }
            }
        }
    }

    /// Refresh, then drain devices (re)opened since the last call. Only the
    /// hotplug path drains, so other refreshes cannot hide a reconnect.
    pub fn take_reconnected(&mut self) -> Vec<String> {
        self.refresh();
        self.reconnected
            .drain()
            .filter(|name| self.devices.contains_key(name))
            .collect()
    }

    pub fn available(&self, device: &str) -> bool {
        self.devices.contains_key(device)
    }

    fn write(&mut self, device: &str, reports: &[[u8; 64]]) -> Result<(), String> {
        self.refresh();
        match self.devices.get_mut(device) {
            Some((_, file)) => write_reports(file, reports),
            None => Err(self
                .open_errors
                .get(device)
                .cloned()
                .unwrap_or_else(|| format!("Aura {device} device is not connected"))),
        }
    }

    pub fn apply(&mut self, device: &str, state: &LightingState) -> Result<(), String> {
        let reports = encode_reports(state)?;
        let Err(first_error) = self.write(device, &reports) else {
            return Ok(());
        };

        // Retry one complete, already-validated command through a freshly
        // opened descriptor.
        self.devices.remove(device);
        let Err(retry_error) = self.write(device, &reports) else {
            return Ok(());
        };
        self.devices.remove(device);
        Err(format!(
            "Aura command failed ({first_error}); retry with a fresh handle failed ({retry_error})"
        ))
    }
}

fn has_aura_report(path: &std::path::Path) -> bool {
    fs::read(path).is_ok_and(|descriptor| descriptor_has_aura_report(&descriptor))
}

fn descriptor_has_aura_report(descriptor: &[u8]) -> bool {
    descriptor.windows(2).any(|item| item == [0x85, REPORT_ID])
}

#[cfg(test)]
fn apply_to_writer(writer: &mut impl Write, state: &LightingState) -> Result<(), String> {
    let reports = encode_reports(state)?;
    write_reports(writer, &reports)
}

/// Rejects values no device can show. A state that is off keeps them for
/// later, so there they are checked too but may also be left empty.
pub fn validate(state: &LightingState) -> Result<(), String> {
    let mut lit = state.clone();
    if !state.enabled {
        lit.enabled = true;
        for (value, default) in [
            (&mut lit.mode, "static"),
            (&mut lit.color, "000000"),
            (&mut lit.color2, "000000"),
        ] {
            if value.is_empty() {
                *value = default.into();
            }
        }
    }
    encode_reports(&lit).map(drop)
}

fn encode_reports(state: &LightingState) -> Result<Vec<[u8; 64]>, String> {
    let mut reports = vec![
        report(&[REPORT_ID, 0xB9]),
        report(b"]ASUS Tech.Inc."),
        report(&[REPORT_ID, 0x05, 0x20, 0x31, 0x00, 0x1A]),
        report(&[REPORT_ID, 0xC0, 0x03, 0x01]),
    ];
    if !state.enabled {
        reports.push(report(&[REPORT_ID, 0xBD, 0x01, 0, 0, 0, 0, 0xFF]));
        reports.push(report(&[REPORT_ID, 0xBA, 0xC5, 0xC4, 0]));
        return Ok(reports);
    }
    if !(0..=3).contains(&state.brightness) {
        return Err("Aura brightness must be between 0 and 3".into());
    }
    let [red, green, blue] = parse_color(&state.color)?;
    let [red2, green2, blue2] = parse_color(&state.color2)?;
    let mode = mode_byte(&state.mode)?;
    let speed = speed_byte(&state.speed)?;
    let random = if [red, green, blue] == [0, 0, 0] {
        0xFF
    } else if mode == 0x01 {
        0x01
    } else {
        0
    };
    reports.push(report(&[
        REPORT_ID, 0xBD, 0x01, 0xFF, 0x1F, 0xFF, 0xFF, 0xFF,
    ]));
    reports.push(report(&[
        REPORT_ID,
        0xBA,
        0xC5,
        0xC4,
        state.brightness as u8,
    ]));
    // The Z13 protocol requires both zone packets for every physical Aura
    // device. Each device consumes its own zone and ignores the other one.
    for zone in [0, 1] {
        reports.push(report(&[
            REPORT_ID, 0xB3, zone, mode, red, green, blue, speed, 0, random, red2, green2, blue2,
        ]));
        reports.push(report(&[REPORT_ID, 0xB5, 0, 0, 0]));
        reports.push(report(&[REPORT_ID, 0xB4]));
    }
    Ok(reports)
}

fn report(bytes: &[u8]) -> [u8; 64] {
    let mut report = [0u8; 64];
    let length = bytes.len().min(report.len());
    report[..length].copy_from_slice(&bytes[..length]);
    report
}

fn write_reports(writer: &mut impl Write, reports: &[[u8; 64]]) -> Result<(), String> {
    for report in reports {
        writer
            .write_all(report)
            .map_err(|error| format!("write Aura report: {error}"))?;
    }
    Ok(())
}

fn parse_color(value: &str) -> Result<[u8; 3], String> {
    let digits = value.strip_prefix('#').unwrap_or(value);
    // from_str_radix alone would accept a leading sign.
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "Aura color must contain six hexadecimal digits, got {value:?}"
        ));
    }
    let number = u32::from_str_radix(digits, 16).map_err(|error| error.to_string())?;
    let [_, red, green, blue] = number.to_be_bytes();
    Ok([red, green, blue])
}

fn mode_byte(mode: &str) -> Result<u8, String> {
    match mode {
        "static" => Ok(0x00),
        "breathe" => Ok(0x01),
        "cycle" => Ok(0x02),
        "rainbow" => Ok(0x03),
        "strobe" => Ok(0x0A),
        _ => Err(format!("unsupported Aura mode {mode:?}")),
    }
}

fn speed_byte(speed: &str) -> Result<u8, String> {
    match speed {
        "slow" => Ok(0xE1),
        "normal" | "" => Ok(0xEB),
        "fast" => Ok(0xF5),
        _ => Err(format!("unsupported Aura speed {speed:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_and_modes_validate() {
        assert_eq!(parse_color("FF8000").unwrap(), [255, 128, 0]);
        assert_eq!(parse_color("#FF8000").unwrap(), [255, 128, 0]);
        for invalid in ["black", "yellow", "+F8000", "##F800"] {
            assert!(parse_color(invalid).is_err(), "{invalid}");
        }
        assert_eq!(mode_byte("rainbow").unwrap(), 3);
        assert_eq!(speed_byte("fast").unwrap(), 0xF5);
    }

    #[test]
    fn invalid_enabled_state_is_rejected_before_any_report_is_written() {
        let mut reports = Vec::new();
        let invalid = LightingState {
            enabled: true,
            mode: "static".into(),
            color: "not-a-color".into(),
            color2: "000000".into(),
            speed: "normal".into(),
            brightness: 3,
        };
        assert!(apply_to_writer(&mut reports, &invalid).is_err());
        assert!(reports.is_empty());

        let mut invalid_brightness = invalid;
        invalid_brightness.color = "FFFFFF".into();
        invalid_brightness.brightness = 4;
        assert!(apply_to_writer(&mut reports, &invalid_brightness).is_err());
        assert!(reports.is_empty());
    }

    #[test]
    fn only_aura_report_descriptors_are_accepted() {
        assert!(descriptor_has_aura_report(&[0x05, 0x0C, 0x85, 0x5D, 0x09]));
        assert!(!descriptor_has_aura_report(&[0x05, 0x0C, 0x85, 0x5A, 0x09]));
        assert!(!descriptor_has_aura_report(&[0x5D, 0x85]));
    }

    #[test]
    fn apply_writes_selected_color_to_both_z13_zones() {
        let mut reports = Vec::new();
        let state = LightingState {
            enabled: true,
            mode: "static".into(),
            color: "F6D32D".into(),
            color2: "000000".into(),
            speed: "normal".into(),
            brightness: 3,
        };

        apply_to_writer(&mut reports, &state).unwrap();

        let mode_reports = reports
            .chunks_exact(64)
            .filter(|report| report[..2] == [REPORT_ID, 0xB3])
            .collect::<Vec<_>>();
        assert_eq!(mode_reports.len(), 2);
        assert_eq!(mode_reports[0][2..8], [0, 0, 0xF6, 0xD3, 0x2D, 0xEB]);
        assert_eq!(mode_reports[1][2..8], [1, 0, 0xF6, 0xD3, 0x2D, 0xEB]);
    }

    #[test]
    fn refresh_reopens_aura_handles_when_hidraw_path_changes() {
        let root = std::env::temp_dir().join(format!(
            "z13helper-aura-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sys_root = root.join("sys");
        let dev_root = root.join("dev");
        let make_device = |name: &str| {
            let device = sys_root.join("class/hidraw").join(name).join("device");
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("uevent"), KEYBOARD_ID).unwrap();
            fs::write(device.join("report_descriptor"), [0x85, REPORT_ID]).unwrap();
            fs::create_dir_all(&dev_root).unwrap();
            fs::write(dev_root.join(name), []).unwrap();
        };

        make_device("hidraw0");
        let mut devices = AuraDevices::new(&sys_root, &dev_root);
        assert_eq!(devices.take_reconnected(), ["keyboard"]);
        fs::remove_dir_all(sys_root.join("class/hidraw/hidraw0")).unwrap();
        fs::remove_file(dev_root.join("hidraw0")).unwrap();
        make_device("hidraw1");
        // Observe and apply refresh too; only the hotplug drain consumes it.
        devices.refresh();
        assert_eq!(devices.take_reconnected(), ["keyboard"]);
        assert!(devices.take_reconnected().is_empty());
        assert_eq!(devices.devices["keyboard"].0, dev_root.join("hidraw1"));

        // A present node that cannot be opened reports why it failed.
        fs::remove_dir_all(sys_root.join("class/hidraw/hidraw1")).unwrap();
        fs::remove_file(dev_root.join("hidraw1")).unwrap();
        make_device("hidraw2");
        fs::remove_file(dev_root.join("hidraw2")).unwrap();
        fs::create_dir(dev_root.join("hidraw2")).unwrap();
        let error = devices
            .apply("keyboard", &LightingState::default())
            .unwrap_err();
        assert!(!error.contains("not connected"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }
}
