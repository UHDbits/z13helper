//! Power-source detection: UPower D-Bus primary, sysfs while UPower is down.
//!
//! Debounced transitions apply the remembered per-source profile and show the HUD.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gio::prelude::*;
use z13helper_core::debounce::{
    ConfirmationTimer, DebounceAction, PowerDebouncer, PowerObservation,
};

use crate::app::AppState;
use crate::{hud, worker};

/// How often sysfs is sampled while UPower, the only change notifier, is away.
const SYSFS_SAMPLE_SECONDS: u32 = 15;

/// Start watching the power source. Returns the debouncer that [`on_resume`]
/// must share.
pub fn start(state: &Rc<AppState>) -> Rc<RefCell<PowerDebouncer>> {
    let debouncer = Rc::new(RefCell::new(PowerDebouncer::new(
        state.config.borrow().power_source_debounce_ms,
    )));
    let watch = Rc::new(PowerWatch {
        state: state.clone(),
        debouncer: debouncer.clone(),
        sampling: RefCell::new(None),
    });
    glib::spawn_future_local(async move {
        let upower = gio::DBusProxy::for_bus_future(
            gio::BusType::System,
            gio::DBusProxyFlags::GET_INVALIDATED_PROPERTIES,
            None,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )
        .await;
        let upower = match upower {
            Ok(upower) => upower,
            Err(error) => {
                tracing::warn!(%error, "no system bus; reading the power source from sysfs");
                watch.sample_sysfs();
                return;
            }
        };
        // GIO ends the process with its bus connection unless told otherwise.
        upower.connection().set_exit_on_close(false);
        // The owner changes when UPower exits, and again once it is back and
        // its properties are loaded.
        for signal in ["g-properties-changed", "notify::g-name-owner"] {
            let watch = watch.clone();
            upower.connect_local(signal, false, move |values| {
                watch.read_upower(&values[0].get().expect("signal emitter"));
                None
            });
        }
        watch.read_upower(&upower);
        // The proxy delivers changes for as long as the UI runs.
        std::future::pending::<()>().await;
    });
    debouncer
}

struct PowerWatch {
    state: Rc<AppState>,
    debouncer: Rc<RefCell<PowerDebouncer>>,
    /// Runs only while UPower is away.
    sampling: RefCell<Option<glib::SourceId>>,
}

impl PowerWatch {
    fn read_upower(self: &Rc<Self>, upower: &gio::DBusProxy) {
        let on_battery = upower
            .cached_property("OnBattery")
            .and_then(|value| value.get::<bool>());
        if let Some(on_battery) = on_battery {
            if let Some(timer) = self.sampling.take() {
                timer.remove();
            }
            self.observe(PowerObservation::Known(on_battery));
        } else if self.sampling.borrow().is_none() {
            tracing::warn!("UPower unavailable; using sysfs until it returns");
            self.sample_sysfs();
        }
    }

    fn sample_sysfs(self: &Rc<Self>) {
        let watch = self.clone();
        let sample = move || {
            let watch = watch.clone();
            worker::blocking(sysfs_on_battery, move |on_battery| {
                // UPower may have returned while sysfs was being read.
                if watch.sampling.borrow().is_some() {
                    watch.observe(
                        on_battery.map_or(PowerObservation::Unknown, PowerObservation::Known),
                    );
                }
            });
        };
        sample();
        let timer = glib::timeout_add_seconds_local(SYSFS_SAMPLE_SECONDS, move || {
            sample();
            glib::ControlFlow::Continue
        });
        self.sampling.replace(Some(timer));
    }

    fn observe(&self, observation: PowerObservation) {
        self.debouncer
            .borrow_mut()
            .set_delay(self.state.config.borrow().power_source_debounce_ms);
        if let PowerObservation::Known(on_battery) = observation {
            // Keep manual profile selections associated with the currently
            // observed source even while auto-switch debounce is pending.
            self.state.on_battery.set(on_battery);
        } else {
            tracing::debug!("power source is temporarily unknown");
        }
        let action = self
            .debouncer
            .borrow_mut()
            .observe(observation, monotonic_millis());
        handle_debounce_action(&self.state, &self.debouncer, action);
    }
}

fn handle_debounce_action(
    state: &Rc<AppState>,
    debouncer: &Rc<RefCell<PowerDebouncer>>,
    action: DebounceAction,
) {
    match action {
        DebounceAction::Ignored => {}
        DebounceAction::Confirmed(on_battery) => {
            on_confirmed_transition(state, on_battery);
        }
        DebounceAction::Wait(timer) => {
            schedule_confirmation(state, debouncer, timer);
        }
    }
}

fn schedule_confirmation(
    state: &Rc<AppState>,
    debouncer: &Rc<RefCell<PowerDebouncer>>,
    timer: ConfirmationTimer,
) {
    let delay = timer.deadline_ms.saturating_sub(monotonic_millis());
    let state = state.clone();
    let debouncer = debouncer.clone();
    glib::timeout_add_local_once(Duration::from_millis(delay), move || {
        let action = debouncer.borrow_mut().on_timer(timer, monotonic_millis());
        handle_debounce_action(&state, &debouncer, action);
    });
}

fn monotonic_millis() -> u64 {
    glib::monotonic_time() as u64 / 1000
}

fn on_confirmed_transition(state: &Rc<AppState>, on_battery: bool) {
    state.on_battery.set(on_battery);
    state.apply_panel_overdrive_policy();
    let id = {
        let config = state.config.borrow();
        if on_battery {
            config.last_profile_on_battery.clone()
        } else {
            config.last_profile_on_ac.clone()
        }
    };
    if !state.config.borrow().auto_switch_on_power_source || state.active_profile_id() == id {
        // Nothing to switch, but the first confirmation after startup is
        // also when a daemon that lost its state is noticed and repaired.
        state.reapply_if_daemon_differs();
        return;
    }
    let name = state
        .config
        .borrow()
        .find(&id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| id.clone());
    tracing::info!(%id, on_battery, "applying remembered power-source profile");
    // Power-source automation changes only the active profile.  The profile
    // editor's explicit target remains untouched.
    select_profile(state, &id);
    if state.config.borrow().show_hud {
        hud::show(state, &name, on_battery);
    }
}

/// Make `id` the active profile and, if that changed anything, apply it as
/// soon as the selection settles.
pub fn select_profile(state: &Rc<AppState>, id: &str) {
    if state.activate_profile(id) {
        state.apply_active_soon();
    }
}

/// The daemon has sampled the source on both sides of suspend. Treat its
/// post-resume value as already debounced so source-specific profile and panel
/// policies are repaired immediately instead of waiting for the event owner.
pub fn on_resume(state: &Rc<AppState>, debouncer: &Rc<RefCell<PowerDebouncer>>, on_battery: bool) {
    tracing::info!(on_battery, "power source changed during suspend");
    let action = debouncer.borrow_mut().force_confirm(on_battery);
    handle_debounce_action(state, debouncer, action);
}

fn sysfs_on_battery() -> Option<bool> {
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
        return None;
    };
    let mut supplies = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        supplies.push(SupplyReading {
            kind: std::fs::read_to_string(path.join("type")).ok(),
            online: std::fs::read_to_string(path.join("online")).ok(),
            status: std::fs::read_to_string(path.join("status")).ok(),
            scope: std::fs::read_to_string(path.join("scope")).ok(),
        });
    }
    classify_supplies(&supplies)
}

#[derive(Debug, Eq, PartialEq)]
struct SupplyReading {
    kind: Option<String>,
    online: Option<String>,
    status: Option<String>,
    scope: Option<String>,
}

/// Entries can vanish mid-scan, so a missing `online`/`status` file skips
/// that supply instead of making the whole sample unknown.
fn classify_supplies(supplies: &[SupplyReading]) -> Option<bool> {
    fn field(value: &Option<String>) -> Option<&str> {
        value.as_deref().map(str::trim)
    }
    let mut found_adapter = false;
    for supply in supplies {
        if field(&supply.kind) != Some("Mains") {
            continue;
        }
        match field(&supply.online) {
            Some("1") => return Some(false),
            Some("0") => found_adapter = true,
            None => {}
            _ => return None,
        }
    }
    if found_adapter {
        return Some(true);
    }

    let mut saw_known = false;
    for supply in supplies {
        // Peripheral (HID) batteries report scope "Device", not the system.
        if field(&supply.kind) != Some("Battery") || field(&supply.scope) == Some("Device") {
            continue;
        }
        match field(&supply.status) {
            Some("Discharging") => return Some(true),
            Some("Charging" | "Full" | "Not charging") => saw_known = true,
            None => {}
            _ => return None,
        }
    }
    saw_known.then_some(false)
}

#[cfg(test)]
mod tests {
    use super::{SupplyReading, classify_supplies};

    fn supply(kind: &str, online: Option<&str>, status: Option<&str>) -> SupplyReading {
        SupplyReading {
            kind: Some(kind.into()),
            online: online.map(str::to_owned),
            status: status.map(str::to_owned),
            scope: None,
        }
    }

    #[test]
    fn classify_supplies_ignores_peripherals_and_needs_a_definite_state() {
        let mut stylus = supply("Battery", None, Some("Discharging"));
        stylus.scope = Some("Device\n".into());
        let cases = [
            // Peripheral batteries and vanished entries are skipped.
            (
                vec![stylus, supply("Battery", None, Some("Charging"))],
                Some(false),
            ),
            (
                vec![
                    supply("Mains", None, None),
                    supply("Battery", None, None),
                    supply("Battery", None, Some("Discharging")),
                ],
                Some(true),
            ),
            // Any online line-power supply means AC.
            (
                vec![
                    supply("Mains", Some("0"), None),
                    supply("Mains", Some("1"), None),
                    supply("Battery", None, Some("Charging")),
                ],
                Some(false),
            ),
            (
                vec![
                    supply("Mains", Some("0"), None),
                    supply("Mains", Some("0"), None),
                ],
                Some(true),
            ),
            // Missing or malformed state is unknown, not a guess.
            (vec![], None),
            (vec![supply("Mains", Some("wat"), None)], None),
            (vec![supply("Battery", None, Some("Unknown"))], None),
        ];
        for (supplies, on_battery) in cases {
            assert_eq!(classify_supplies(&supplies), on_battery, "{supplies:?}");
        }
    }
}
