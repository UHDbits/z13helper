use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};
use z13helper_core::{ControllerAction, DaemonEventKind};

use crate::steam::SteamBlocker;
use crate::wake;

const SYS_INPUT: &str = "/sys/class/input";
const DEV_INPUT: &str = "/dev/input";
const KEY_PROG3: u16 = 202;
const EV_SYN: u16 = 0;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_HAT0X: u16 = 16;
const ABS_HAT0Y: u16 = 17;
const INPUT_PROP_ACCELEROMETER: usize = 6;
const BTN_SOUTH: u16 = 304;
const BTN_EAST: u16 = 305;
const BTN_DPAD_UP: u16 = 544;
const BTN_DPAD_DOWN: u16 = 545;
const BTN_DPAD_LEFT: u16 = 546;
const BTN_DPAD_RIGHT: u16 = 547;
const STEAM_VENDOR: u16 = 0x28de;
const STEAM_VIRTUAL_GAMEPAD: u16 = 0x11ff;
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
// EVIOCGABS(axis) is _IOR('E', 0x40 + axis, struct input_absinfo). The
// struct is six i32 values on every Linux ABI supported by this daemon.
const EVIOCGABS_BASE: libc::c_ulong = 0x8018_4540;
/// Capture ends unless the GUI renews it, so a crashed GUI cannot leave
/// controllers exclusively grabbed from games.
const CAPTURE_LEASE: Duration = Duration::from_secs(3);
/// While capturing: how often to look for new controllers and Steam children.
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
const BUTTON_RETRY: Duration = Duration::from_secs(2);
const REPEAT_INITIAL: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(120);
/// ~40% of signed 16-bit stick range; engage a digital direction.
const STICK_ENGAGE: i32 = 13107;
/// ~25% of signed 16-bit stick range; release with hysteresis below engage.
const STICK_RELEASE: i32 = 8192;
/// Size of `struct input_event`: a timeval, then u16 type, u16 code, i32 value.
const EVENT_BYTES: usize = std::mem::size_of::<libc::timeval>() + 8;

const GAMEPAD_BUTTONS: &[usize] = &[
    304, 305, 307, 308, 310, 311, 312, 313, 314, 315, 316, 317, 318, 319,
];

fn find_button_device() -> Option<PathBuf> {
    for entry in fs::read_dir(SYS_INPUT).ok()?.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        if read_trimmed(entry.path().join("device/name")) == "Asus WMI hotkeys" {
            return Some(Path::new(DEV_INPUT).join(entry.file_name()));
        }
    }
    None
}

/// Report hardware-button presses. The thread sleeps in the kernel until the
/// device has events and is left to process exit.
pub fn spawn_button_watcher(sender: SyncSender<DaemonEventKind>) {
    std::thread::spawn(move || {
        loop {
            if let Some(path) = find_button_device()
                && let Ok(device) = File::open(&path)
                && let Err(error) = watch_button(device, &sender)
            {
                tracing::warn!(%error, path = %path.display(), "button watcher reconnecting");
            }
            std::thread::sleep(BUTTON_RETRY);
        }
    });
}

/// Returns only when the device fails, such as after it was removed.
fn watch_button(mut device: impl Read, sender: &SyncSender<DaemonEventKind>) -> io::Result<()> {
    let mut event = [0_u8; EVENT_BYTES];
    loop {
        device.read_exact(&mut event)?;
        if decode_event(&event) == (EV_KEY, KEY_PROG3, 1) {
            let _ = sender.try_send(DaemonEventKind::GuiToggle);
            wake::notify();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeviceClass {
    Ignore,
    Controller,
    GrabOnly,
}

#[derive(Default)]
struct CapabilityBits(Vec<u64>);

impl CapabilityBits {
    fn parse(text: &str) -> Self {
        Self(
            text.split_whitespace()
                .rev()
                .filter_map(|word| u64::from_str_radix(word, 16).ok())
                .collect(),
        )
    }

    fn contains(&self, bit: usize) -> bool {
        self.0
            .get(bit / 64)
            .is_some_and(|word| word & (1_u64 << (bit % 64)) != 0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StickState {
    x: i32,
    y: i32,
    direction: Option<ControllerAction>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AxisRange {
    minimum: i32,
    maximum: i32,
}

impl AxisRange {
    fn new(minimum: i32, maximum: i32) -> Option<Self> {
        (minimum < maximum).then_some(Self { minimum, maximum })
    }

    /// Normalize a reported ABS value to the signed stick domain used by the
    /// dead-zone logic. The midpoint is zero even for asymmetric ranges and
    /// values outside the ioctl-reported range are harmlessly clamped.
    fn normalize(self, value: i32) -> i32 {
        let minimum = i64::from(self.minimum);
        let maximum = i64::from(self.maximum);
        let value = i64::from(value).clamp(minimum, maximum);
        let midpoint = minimum + (maximum - minimum) / 2;
        if value <= midpoint {
            let span = midpoint - minimum;
            if span == 0 {
                return 0;
            }
            (-32_768_i64 + (value - minimum) * 32_768 / span) as i32
        } else {
            let span = maximum - midpoint;
            if span == 0 {
                return 0;
            }
            ((value - midpoint) * 32_767 / span) as i32
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StickCalibration {
    x: Option<AxisRange>,
    y: Option<AxisRange>,
}

impl StickCalibration {
    fn normalize_x(self, value: i32) -> i32 {
        self.x.map_or(0, |range| range.normalize(value))
    }

    fn normalize_y(self, value: i32) -> i32 {
        self.y.map_or(0, |range| range.normalize(value))
    }
}

struct ControllerDevice {
    path: PathBuf,
    file: File,
    class: DeviceClass,
    grabbed: bool,
    held: HashMap<ControllerAction, Instant>,
    stick: StickState,
    /// Set by SYN_DROPPED; events are discarded until the next SYN_REPORT.
    dropping: bool,
    calibration: StickCalibration,
}

/// Controllers held exclusively for the overlay. Fields drop in order: closing
/// the devices ends their grabs, then Steam may read hidraw again.
struct CaptureSession {
    devices: Vec<ControllerDevice>,
    steam: SteamBlocker,
    lease_end: Instant,
    next_scan: Instant,
}

impl CaptureSession {
    fn new(now: Instant) -> Self {
        Self {
            devices: Vec::new(),
            steam: SteamBlocker::default(),
            lease_end: now,
            next_scan: now,
        }
    }

    /// Grab controllers that appeared since the last scan, then keep Steam
    /// blocked only while every controller is held.
    fn refresh(&mut self, input: &InputPaths) {
        scan_controllers(&mut self.devices, input);
        for device in self.devices.iter_mut().filter(|device| !device.grabbed) {
            grab(device);
        }
        if fully_grabbed(&self.devices) {
            self.steam.block();
        } else {
            self.steam.unblock();
        }
        self.next_scan = Instant::now() + SCAN_INTERVAL;
    }

    /// Handle the devices whose entry in `polled` is ready.
    fn read(&mut self, polled: &[libc::pollfd], sender: &SyncSender<ControllerAction>) {
        let before = self.devices.len();
        let mut polled = polled.iter();
        self.devices.retain_mut(|device| {
            if polled.next().is_none_or(|entry| entry.revents == 0) {
                return true;
            }
            read_device(device, sender)
                .inspect_err(|error| {
                    tracing::info!(path = %device.path.display(), %error, "controller disconnected");
                })
                .is_ok()
        });
        if self.devices.len() != before {
            // Rescan now, so Steam is not left blocked without a controller.
            self.next_scan = Instant::now();
        }
    }

    fn deadline(&self) -> Instant {
        self.devices
            .iter()
            .flat_map(|device| device.held.values().copied())
            .fold(self.lease_end.min(self.next_scan), Instant::min)
    }
}

fn fully_grabbed(devices: &[ControllerDevice]) -> bool {
    !devices.is_empty() && devices.iter().all(|device| device.grabbed)
}

struct InputPaths {
    sys: PathBuf,
    dev: PathBuf,
}

/// Controls the capture thread, which sleeps while nothing is captured. The
/// GTK process never opens `/dev/input`; it receives only normalized actions
/// over the socket.
pub struct ControllerCapture(UnixStream);

impl ControllerCapture {
    pub fn start(sender: SyncSender<ControllerAction>) -> io::Result<Self> {
        let input = InputPaths {
            sys: SYS_INPUT.into(),
            dev: DEV_INPUT.into(),
        };
        Self::start_at(sender, input, CAPTURE_LEASE)
    }

    fn start_at(
        sender: SyncSender<ControllerAction>,
        input: InputPaths,
        lease: Duration,
    ) -> io::Result<Self> {
        let (control, requests) = UnixStream::pair()?;
        control.set_nonblocking(true)?;
        requests.set_nonblocking(true)?;
        std::thread::Builder::new()
            .name("z13helper-capture".into())
            .spawn(move || capture_loop(&requests, &sender, &input, lease))?;
        Ok(Self(control))
    }

    /// Start or renew the capture lease, or end it.
    pub fn request(&self, enabled: bool) {
        if let Err(error) = (&self.0).write_all(&[u8::from(enabled)]) {
            tracing::warn!(%error, enabled, "could not request controller capture");
        }
    }
}

/// Runs until the `ControllerCapture` is dropped. Leaving `session` in any way
/// releases the controllers and Steam.
fn capture_loop(
    requests: &UnixStream,
    sender: &SyncSender<ControllerAction>,
    input: &InputPaths,
    lease: Duration,
) {
    let mut session = None::<CaptureSession>;
    loop {
        let now = Instant::now();
        session = session.filter(|session| session.lease_end > now);
        if let Some(session) = session.as_mut().filter(|session| session.next_scan <= now) {
            session.refresh(input);
        }

        let mut fds = vec![wake::readable(requests)];
        if let Some(session) = &session {
            fds.extend(
                session
                    .devices
                    .iter()
                    .map(|device| wake::readable(&device.file)),
            );
        }
        wake::poll(&mut fds, session.as_ref().map(CaptureSession::deadline));

        match latest_request(requests) {
            Ok(Some(true)) => {
                let now = Instant::now();
                session
                    .get_or_insert_with(|| CaptureSession::new(now))
                    .lease_end = now + lease;
            }
            Ok(Some(false)) => session = None,
            Ok(None) => {}
            Err(_) => return,
        }
        if let Some(session) = &mut session {
            session.read(&fds[1..], sender);
            emit_repeats(&mut session.devices, sender);
        }
    }
}

/// The newest pending request; an error means the requester is gone.
fn latest_request(mut requests: &UnixStream) -> io::Result<Option<bool>> {
    let mut latest = None;
    let mut buffer = [0_u8; 64];
    loop {
        match requests.read(&mut buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => latest = Some(buffer[count - 1] != 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(latest),
            Err(error) => return Err(error),
        }
    }
}

fn scan_controllers(devices: &mut Vec<ControllerDevice>, input: &InputPaths) {
    let known: HashSet<PathBuf> = devices.iter().map(|device| device.path.clone()).collect();
    let Ok(entries) = fs::read_dir(&input.sys) else {
        return;
    };
    for entry in entries.flatten() {
        let event_name = entry.file_name();
        if !event_name.to_string_lossy().starts_with("event") {
            continue;
        }
        let path = input.dev.join(&event_name);
        if known.contains(&path) {
            continue;
        }
        let class = classify_device(&entry.path());
        if class == DeviceClass::Ignore {
            continue;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let calibration = if class == DeviceClass::Controller {
            query_stick_calibration(file.as_raw_fd())
        } else {
            StickCalibration::default()
        };
        devices.push(ControllerDevice {
            path,
            file,
            class,
            grabbed: false,
            held: HashMap::new(),
            stick: StickState::default(),
            dropping: false,
            calibration,
        });
    }
}

fn classify_device(event_sysfs: &Path) -> DeviceClass {
    let device = event_sysfs.join("device");
    let properties = CapabilityBits::parse(&read_trimmed(device.join("properties")));
    let keys = CapabilityBits::parse(&read_trimmed(device.join("capabilities/key")));
    let vendor = read_hex_u16(device.join("id/vendor"));
    let product = read_hex_u16(device.join("id/product"));
    classify_capabilities(&properties, &keys, vendor, product)
}

fn classify_capabilities(
    properties: &CapabilityBits,
    keys: &CapabilityBits,
    vendor: Option<u16>,
    product: Option<u16>,
) -> DeviceClass {
    if properties.contains(INPUT_PROP_ACCELEROMETER) {
        return DeviceClass::Ignore;
    }
    let has_gamepad_button = GAMEPAD_BUTTONS.iter().any(|button| keys.contains(*button));
    if has_gamepad_button {
        if vendor == Some(STEAM_VENDOR) && product == Some(STEAM_VIRTUAL_GAMEPAD) {
            DeviceClass::GrabOnly
        } else {
            DeviceClass::Controller
        }
    } else {
        DeviceClass::Ignore
    }
}

fn read_trimmed(path: PathBuf) -> String {
    fs::read_to_string(path)
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn read_hex_u16(path: PathBuf) -> Option<u16> {
    u16::from_str_radix(&read_trimmed(path), 16).ok()
}

const fn eviocgabs(axis: u16) -> libc::c_ulong {
    // `_IOC_NR` occupies the low eight bits; the ioctl type (`'E'`) is the
    // next byte. Advancing an ABS code therefore increments the request
    // number directly rather than shifting into the type field.
    EVIOCGABS_BASE + axis as libc::c_ulong
}

fn read_abs_info(fd: libc::c_int, axis: u16) -> io::Result<InputAbsInfo> {
    let mut info = InputAbsInfo::default();
    // SAFETY: `info` is a writable input_absinfo-compatible buffer and `fd`
    // remains owned by the ControllerDevice for this call.
    let result = unsafe { libc::ioctl(fd, eviocgabs(axis), &mut info) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn query_stick_calibration_with<F>(mut read_axis: F) -> StickCalibration
where
    F: FnMut(u16) -> io::Result<InputAbsInfo>,
{
    fn query_axis<F>(axis: u16, read_axis: &mut F) -> Option<AxisRange>
    where
        F: FnMut(u16) -> io::Result<InputAbsInfo>,
    {
        match read_axis(axis) {
            Ok(info) => match AxisRange::new(info.minimum, info.maximum) {
                Some(range) => Some(range),
                None => {
                    tracing::warn!(
                        axis,
                        minimum = info.minimum,
                        maximum = info.maximum,
                        "ignoring malformed controller ABS range"
                    );
                    None
                }
            },
            Err(error) => {
                tracing::debug!(%error, axis, "controller ABS range is unavailable");
                None
            }
        }
    }

    StickCalibration {
        x: query_axis(ABS_X, &mut read_axis),
        y: query_axis(ABS_Y, &mut read_axis),
    }
}

fn query_stick_calibration(fd: libc::c_int) -> StickCalibration {
    query_stick_calibration_with(|axis| read_abs_info(fd, axis))
}

/// Take exclusive input. Closing the device gives it back.
fn grab(device: &mut ControllerDevice) {
    // SAFETY: EVIOCGRAB accepts an integer value and the fd remains owned by
    // `device.file` for the duration of this call.
    device.grabbed = unsafe { libc::ioctl(device.file.as_raw_fd(), EVIOCGRAB, 1) } == 0;
    let path = device.path.display();
    if device.grabbed {
        tracing::info!(%path, class = ?device.class, "controller captured");
    } else {
        let error = io::Error::last_os_error();
        tracing::warn!(%path, %error, "controller exclusive capture failed");
    }
}

fn read_device(
    device: &mut ControllerDevice,
    sender: &SyncSender<ControllerAction>,
) -> io::Result<()> {
    let mut bytes = [0_u8; EVENT_BYTES * 32];
    loop {
        let count = match device.file.read(&mut bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        };
        if !device.grabbed || device.class != DeviceClass::Controller {
            continue;
        }
        for event in bytes[..count].chunks_exact(EVENT_BYTES) {
            let (event_type, code, value) = decode_event(event);
            handle_controller_event(device, event_type, code, value, sender);
        }
    }
}

fn handle_controller_event(
    device: &mut ControllerDevice,
    event_type: u16,
    code: u16,
    value: i32,
    sender: &SyncSender<ControllerAction>,
) {
    if device.dropping {
        device.dropping = !(event_type == EV_SYN && code == SYN_REPORT);
        return;
    }
    match event_type {
        // The kernel overflowed this client's buffer, so a release may be
        // lost; forget held directions rather than repeat them indefinitely,
        // and discard the incomplete frame up to the next SYN_REPORT.
        EV_SYN if code == SYN_DROPPED => {
            device.held.clear();
            device.stick = StickState::default();
            device.dropping = true;
        }
        EV_KEY => {
            let action = match code {
                BTN_SOUTH => Some(ControllerAction::Accept),
                BTN_EAST => Some(ControllerAction::Back),
                BTN_DPAD_UP => Some(ControllerAction::Up),
                BTN_DPAD_DOWN => Some(ControllerAction::Down),
                BTN_DPAD_LEFT => Some(ControllerAction::Left),
                BTN_DPAD_RIGHT => Some(ControllerAction::Right),
                _ => None,
            };
            let Some(action) = action else {
                return;
            };
            if value == 1 {
                emit_press(device, action, sender);
            } else if value == 0 {
                device.held.remove(&action);
            }
        }
        EV_ABS if code == ABS_X || code == ABS_Y => {
            if code == ABS_X {
                device.stick.x = device.calibration.normalize_x(value);
            } else {
                device.stick.y = device.calibration.normalize_y(value);
            }
            apply_stick_direction(device, sender);
        }
        EV_ABS if code == ABS_HAT0X => {
            device.held.remove(&ControllerAction::Left);
            device.held.remove(&ControllerAction::Right);
            if value < 0 {
                emit_press(device, ControllerAction::Left, sender);
            } else if value > 0 {
                emit_press(device, ControllerAction::Right, sender);
            }
        }
        EV_ABS if code == ABS_HAT0Y => {
            device.held.remove(&ControllerAction::Up);
            device.held.remove(&ControllerAction::Down);
            if value < 0 {
                emit_press(device, ControllerAction::Up, sender);
            } else if value > 0 {
                emit_press(device, ControllerAction::Down, sender);
            }
        }
        _ => {}
    }
}

/// Map left-stick axes to a single digital direction with deadzone hysteresis.
/// Dominant-axis selection prevents diagonals from alternating Left/Up.
fn stick_direction(x: i32, y: i32, current: Option<ControllerAction>) -> Option<ControllerAction> {
    let ax = x.saturating_abs();
    let ay = y.saturating_abs();
    let dominant = |horizontal: bool| -> Option<ControllerAction> {
        if horizontal {
            if x < 0 {
                Some(ControllerAction::Left)
            } else if x > 0 {
                Some(ControllerAction::Right)
            } else {
                None
            }
        } else if y < 0 {
            Some(ControllerAction::Up)
        } else if y > 0 {
            Some(ControllerAction::Down)
        } else {
            None
        }
    };

    match current {
        None => {
            if ax < STICK_ENGAGE && ay < STICK_ENGAGE {
                None
            } else if ax >= ay {
                dominant(true)
            } else {
                dominant(false)
            }
        }
        Some(held) => {
            let held_horizontal = matches!(held, ControllerAction::Left | ControllerAction::Right);
            let other_dominates = if held_horizontal {
                ay > ax && ay >= STICK_ENGAGE
            } else {
                ax > ay && ax >= STICK_ENGAGE
            };
            if other_dominates {
                return if ax >= ay {
                    dominant(true)
                } else {
                    dominant(false)
                };
            }

            let held_aligned = match held {
                ControllerAction::Left => x < 0,
                ControllerAction::Right => x > 0,
                ControllerAction::Up => y < 0,
                ControllerAction::Down => y > 0,
                ControllerAction::Accept | ControllerAction::Back => false,
            };
            let held_mag = if held_horizontal { ax } else { ay };
            if held_aligned && held_mag >= STICK_RELEASE {
                Some(held)
            } else if ax >= STICK_ENGAGE || ay >= STICK_ENGAGE {
                if ax >= ay {
                    dominant(true)
                } else {
                    dominant(false)
                }
            } else {
                None
            }
        }
    }
}

fn apply_stick_direction(device: &mut ControllerDevice, sender: &SyncSender<ControllerAction>) {
    let next = stick_direction(device.stick.x, device.stick.y, device.stick.direction);
    if next == device.stick.direction {
        return;
    }
    if let Some(previous) = device.stick.direction {
        device.held.remove(&previous);
    }
    device.stick.direction = next;
    if let Some(action) = next {
        emit_press(device, action, sender);
    }
}

fn emit_press(
    device: &mut ControllerDevice,
    action: ControllerAction,
    sender: &SyncSender<ControllerAction>,
) {
    let _ = sender.try_send(action);
    wake::notify();
    if matches!(
        action,
        ControllerAction::Up
            | ControllerAction::Down
            | ControllerAction::Left
            | ControllerAction::Right
    ) {
        device.held.insert(action, Instant::now() + REPEAT_INITIAL);
    }
}

fn emit_repeats(devices: &mut [ControllerDevice], sender: &SyncSender<ControllerAction>) {
    let now = Instant::now();
    for device in devices {
        for (action, deadline) in &mut device.held {
            if now >= *deadline {
                let _ = sender.try_send(*action);
                wake::notify();
                *deadline = now + REPEAT_INTERVAL;
            }
        }
    }
}

/// Split one `EVENT_BYTES` input_event into (type, code, value).
fn decode_event(event: &[u8]) -> (u16, u16, i32) {
    let offset = std::mem::size_of::<libc::timeval>();
    (
        u16::from_ne_bytes(event[offset..offset + 2].try_into().unwrap()),
        u16::from_ne_bytes(event[offset + 2..offset + 4].try_into().unwrap()),
        i32::from_ne_bytes(event[offset + 4..offset + 8].try_into().unwrap()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_behavior_covers_deadzone_hysteresis_and_axis_switching() {
        assert_eq!(stick_direction(0, 0, None), None);
        assert_eq!(stick_direction(STICK_ENGAGE - 1, 0, None), None);
        assert_eq!(
            stick_direction(STICK_ENGAGE, 0, None),
            Some(ControllerAction::Right)
        );
        assert_eq!(
            stick_direction(0, -STICK_ENGAGE, None),
            Some(ControllerAction::Up)
        );
        assert_eq!(
            stick_direction(STICK_RELEASE, 0, Some(ControllerAction::Right)),
            Some(ControllerAction::Right)
        );
        assert_eq!(
            stick_direction(STICK_RELEASE - 1, 0, Some(ControllerAction::Right)),
            None
        );
        assert_eq!(
            stick_direction(20_000, 10_000, None),
            Some(ControllerAction::Right)
        );
        assert_eq!(
            stick_direction(10_000, -20_000, None),
            Some(ControllerAction::Up)
        );
        assert_eq!(
            stick_direction(-20_000, 20_000, None),
            Some(ControllerAction::Left)
        );
        assert_eq!(
            stick_direction(5_000, -20_000, Some(ControllerAction::Right)),
            Some(ControllerAction::Up)
        );
        assert_eq!(
            stick_direction(-20_000, 5_000, Some(ControllerAction::Down)),
            Some(ControllerAction::Left)
        );
    }

    #[test]
    fn parses_kernel_capability_bitmaps_from_high_words_first() {
        let bits = CapabilityBits::parse("100000000 00000000 00000001");
        assert!(bits.contains(0));
        assert!(bits.contains(160));
        assert!(!bits.contains(159));
    }

    #[test]
    fn capture_requests_coalesce_to_the_latest_and_report_a_closed_peer() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        assert_eq!(latest_request(&receiver).unwrap(), None);
        (&sender).write_all(&[1, 0]).unwrap();
        assert_eq!(latest_request(&receiver).unwrap(), Some(false));
        assert_eq!(latest_request(&receiver).unwrap(), None);
        drop(sender);
        assert!(latest_request(&receiver).is_err());
    }

    fn controller(grabbed: bool) -> ControllerDevice {
        let range = AxisRange::new(-10, 10);
        ControllerDevice {
            path: PathBuf::from("/dev/null"),
            file: File::open("/dev/null").unwrap(),
            class: DeviceClass::Controller,
            grabbed,
            held: HashMap::new(),
            stick: StickState::default(),
            dropping: false,
            calibration: StickCalibration { x: range, y: range },
        }
    }

    #[test]
    fn steam_is_blocked_only_while_every_controller_is_held() {
        assert!(!fully_grabbed(&[]));
        assert!(fully_grabbed(&[controller(true)]));
        assert!(!fully_grabbed(&[controller(true), controller(false)]));
    }

    #[test]
    fn session_wakes_for_a_held_direction_before_its_next_scan() {
        let now = Instant::now();
        let mut session = CaptureSession::new(now);
        session.lease_end = now + CAPTURE_LEASE;
        session.next_scan = now + SCAN_INTERVAL;
        assert_eq!(session.deadline(), now + SCAN_INTERVAL);
        session.devices.push(controller(true));
        session.devices[0]
            .held
            .insert(ControllerAction::Up, now + REPEAT_INITIAL);
        assert_eq!(session.deadline(), now + REPEAT_INITIAL);
    }

    /// Fake input tree with one gamepad whose event node is a FIFO: opening it
    /// for writing succeeds only while the capture thread holds it open.
    struct FakeGamepad(PathBuf);

    impl FakeGamepad {
        fn new(name: &str) -> Self {
            use std::os::unix::ffi::OsStrExt;
            let root = std::env::temp_dir().join(format!("z13-{name}-{}", std::process::id()));
            let device = root.join("sys/event7/device");
            fs::create_dir_all(device.join("capabilities")).unwrap();
            fs::create_dir_all(root.join("dev")).unwrap();
            // BTN_SOUTH is bit 304, so bit 48 of the fifth 64-bit word.
            fs::write(device.join("capabilities/key"), "1000000000000 0 0 0 0").unwrap();
            let node = root.join("dev/event7");
            let node = std::ffi::CString::new(node.as_os_str().as_bytes()).unwrap();
            // SAFETY: `node` is a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(node.as_ptr(), 0o600) }, 0);
            Self(root)
        }

        fn paths(&self) -> InputPaths {
            InputPaths {
                sys: self.0.join("sys"),
                dev: self.0.join("dev"),
            }
        }

        fn becomes_open(&self, expected: bool, within: Duration) -> bool {
            let deadline = Instant::now() + within;
            loop {
                let open = OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(self.0.join("dev/event7"))
                    .is_ok();
                if open == expected || Instant::now() >= deadline {
                    return open == expected;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for FakeGamepad {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn controllers_are_open_only_during_a_live_lease() {
        const SOON: Duration = Duration::from_secs(5);
        let gamepad = FakeGamepad::new("lease");
        let (sender, _actions) = std::sync::mpsc::sync_channel(1);
        let lease = Duration::from_millis(300);
        let capture = ControllerCapture::start_at(sender, gamepad.paths(), lease).unwrap();
        // Idle: nothing is opened, so games' input never wakes the daemon.
        assert!(!gamepad.becomes_open(true, Duration::from_millis(50)));

        capture.request(true);
        assert!(gamepad.becomes_open(true, SOON));
        capture.request(false);
        assert!(gamepad.becomes_open(false, SOON));

        // Renewals outlast one lease; without them it expires on its own.
        for _ in 0..5 {
            capture.request(true);
            std::thread::sleep(lease / 3);
        }
        assert!(gamepad.becomes_open(true, Duration::ZERO));
        assert!(gamepad.becomes_open(false, SOON));

        capture.request(true);
        assert!(gamepad.becomes_open(true, SOON));
        drop(capture);
        assert!(gamepad.becomes_open(false, SOON));
    }

    #[test]
    fn only_a_button_press_toggles_the_gui() {
        let event = |event_type: u16, code: u16, value: i32| {
            let mut bytes = vec![0_u8; std::mem::size_of::<libc::timeval>()];
            bytes.extend(event_type.to_ne_bytes());
            bytes.extend(code.to_ne_bytes());
            bytes.extend(value.to_ne_bytes());
            bytes
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(8);
        let events = [
            event(EV_KEY, KEY_PROG3 + 1, 1),
            event(EV_KEY, KEY_PROG3, 1),
            event(EV_KEY, KEY_PROG3, 0),
            event(EV_SYN, SYN_REPORT, 0),
        ]
        .concat();
        assert!(watch_button(events.as_slice(), &sender).is_err());
        assert_eq!(receiver.try_iter().count(), 1);
    }

    fn fake_abs_info(minimum: i32, maximum: i32) -> InputAbsInfo {
        InputAbsInfo {
            minimum,
            maximum,
            ..InputAbsInfo::default()
        }
    }

    #[test]
    fn normalizes_asymmetric_ranges_and_clamps_ioctl_values() {
        let range = AxisRange::new(100, 500).unwrap();
        assert_eq!(range.normalize(100), -32_768);
        assert_eq!(range.normalize(300), 0);
        assert_eq!(range.normalize(500), 32_767);
        assert_eq!(range.normalize(i32::MIN), -32_768);
        assert_eq!(range.normalize(i32::MAX), 32_767);

        let calibration = StickCalibration {
            x: Some(range),
            y: Some(AxisRange::new(-20, 30).unwrap()),
        };
        assert_eq!(calibration.normalize_x(300), 0);
        assert_eq!(calibration.normalize_y(-20), -32_768);
    }

    #[test]
    fn rejects_degenerate_or_reversed_abs_ranges_without_disabling_other_axis() {
        assert_eq!(AxisRange::new(7, 7), None);
        assert_eq!(AxisRange::new(8, 7), None);

        // The reported value is only a snapshot and normalize clamps it, so it
        // must not cost the axis its calibration.
        let value_outside_range = query_stick_calibration_with(|_| {
            Ok(InputAbsInfo {
                value: 256,
                minimum: 0,
                maximum: 255,
                fuzz: -1,
                ..InputAbsInfo::default()
            })
        });
        assert_eq!(value_outside_range.x, AxisRange::new(0, 255));
        assert_eq!(value_outside_range.normalize_y(256), 32_767);

        let calibration = query_stick_calibration_with(|axis| {
            if axis == ABS_X {
                Ok(fake_abs_info(7, 7))
            } else {
                Ok(fake_abs_info(-10, 10))
            }
        });
        assert_eq!(calibration.x, None);
        assert_eq!(calibration.y, Some(AxisRange::new(-10, 10).unwrap()));
        assert_eq!(calibration.normalize_x(i32::MAX), 0);
        assert_eq!(calibration.normalize_y(10), 32_767);
    }

    #[test]
    fn ioctl_errors_are_isolated_per_axis_and_hotplug_queries_are_fresh() {
        let unavailable = query_stick_calibration_with(|axis| {
            if axis == ABS_X {
                Err(io::Error::from(io::ErrorKind::NotFound))
            } else {
                Ok(fake_abs_info(0, 255))
            }
        });
        assert_eq!(unavailable.x, None);
        assert_eq!(unavailable.y, Some(AxisRange::new(0, 255).unwrap()));

        // A newly opened event node gets a new ioctl query rather than
        // inheriting the range of the device that used the path before it.
        let first = query_stick_calibration_with(|_| Ok(fake_abs_info(0, 255)));
        let replacement = query_stick_calibration_with(|_| Ok(fake_abs_info(-1_000, 1_000)));
        assert_ne!(first, replacement);
        assert_eq!(replacement.x.unwrap().minimum, -1_000);
        assert_eq!(replacement.y.unwrap().maximum, 1_000);
    }

    #[test]
    fn dropped_events_release_held_directions_and_stick_state() {
        let (sender, _receiver) = std::sync::mpsc::sync_channel(8);
        let mut device = controller(true);
        handle_controller_event(&mut device, EV_ABS, ABS_HAT0Y, -1, &sender);
        handle_controller_event(&mut device, EV_ABS, ABS_X, -10, &sender);
        assert_eq!(device.held.len(), 2);
        // The release may be among the events lost to the buffer overflow.
        handle_controller_event(&mut device, EV_SYN, SYN_DROPPED, 0, &sender);
        assert!(device.held.is_empty());
        assert_eq!(device.stick, StickState::default());
        // Events up to and including the next SYN_REPORT are incomplete.
        handle_controller_event(&mut device, EV_ABS, ABS_HAT0Y, -1, &sender);
        handle_controller_event(&mut device, EV_SYN, SYN_REPORT, 0, &sender);
        assert!(device.held.is_empty());
        handle_controller_event(&mut device, EV_ABS, ABS_HAT0Y, -1, &sender);
        assert!(device.held.contains_key(&ControllerAction::Up));
    }

    #[test]
    fn linux_input_constants_and_ioctl_match_abi() {
        assert_eq!(EV_KEY, 1);
        assert_eq!(KEY_PROG3, 202);
        assert_eq!(ABS_X, 0);
        assert_eq!(ABS_Y, 1);
        assert_eq!(BTN_SOUTH, 0x130);
        assert_eq!(BTN_EAST, 0x131);
        assert_eq!(std::mem::size_of::<InputAbsInfo>(), 24);
        assert_eq!(eviocgabs(ABS_X), 0x8018_4540);
        assert_eq!(eviocgabs(ABS_Y), 0x8018_4541);
    }

    #[test]
    fn classifies_controllers_without_grabbing_the_touchscreen() {
        let mut gamepad_keys = CapabilityBits::default();
        gamepad_keys.0.resize(5, 0);
        gamepad_keys.0[BTN_SOUTH as usize / 64] |= 1 << (BTN_SOUTH as usize % 64);
        assert_eq!(
            classify_capabilities(&CapabilityBits::default(), &gamepad_keys, None, None,),
            DeviceClass::Controller
        );

        // Input nodes without actual gamepad buttons must remain available;
        // this includes the detachable keyboard touchpad and the touchscreen.
        assert_eq!(
            classify_capabilities(
                &CapabilityBits::default(),
                &CapabilityBits::default(),
                None,
                None
            ),
            DeviceClass::Ignore
        );
        assert_eq!(
            classify_capabilities(
                &CapabilityBits::default(),
                &gamepad_keys,
                Some(STEAM_VENDOR),
                Some(STEAM_VIRTUAL_GAMEPAD),
            ),
            DeviceClass::GrabOnly
        );
    }
}
