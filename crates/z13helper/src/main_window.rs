//! Main window: compact G-Helper-style control panel.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use z13helper_core::label::mode_label;
use z13helper_core::{Command, DaemonError, LightingState, WireStatus};

use crate::app::AppState;
use crate::fans_window;
use crate::sync::SyncGuard;
use crate::widgets::{on_escape, padded_box};
use crate::{gamescope_choice, power, worker};

const MAIN_WINDOW_WIDTH: i32 = 368;
const GAMESCOPE_MAIN_WINDOW_WIDTH: i32 = 320;
const GAMESCOPE_COLOR_PICKER_HEIGHT: i32 = 500;

/// One lighting-mode dropdown row. Row 0 is Off, which is sent as
/// `enabled: false`; unknown daemon modes display as row 1 (Static).
struct LightingMode {
    label: &'static str,
    wire: &'static str,
    has_color: bool,
    has_speed: bool,
}

#[rustfmt::skip]
const LIGHTING_MODES: [LightingMode; 6] = [
    LightingMode { label: "Off", wire: "static", has_color: false, has_speed: false },
    LightingMode { label: "Static", wire: "static", has_color: true, has_speed: false },
    LightingMode { label: "Breathe", wire: "breathe", has_color: true, has_speed: true },
    LightingMode { label: "Cycle", wire: "cycle", has_color: false, has_speed: true },
    LightingMode { label: "Rainbow", wire: "rainbow", has_color: false, has_speed: true },
    LightingMode { label: "Strobe", wire: "strobe", has_color: true, has_speed: true },
];

/// Speed dropdown rows: (label, wire id). Unknown daemon speeds display as row 1.
const LIGHTING_SPEEDS: [(&str, &str); 3] =
    [("Slow", "slow"), ("Normal", "normal"), ("Fast", "fast")];

pub fn build(state: &Rc<AppState>) -> adw::ApplicationWindow {
    let window = adw::ApplicationWindow::builder()
        .application(&state.app)
        .title("z13helper")
        .default_width(MAIN_WINDOW_WIDTH)
        .resizable(false)
        .build();
    // Keep the UI process resident for the hardware toggle button. Closing the
    // main window only hides it; AppState retains it for the next presentation.
    let closing = state.clone();
    window.connect_close_request(move |_| {
        closing.hide_window();
        glib::Propagation::Stop
    });
    let escaping = state.clone();
    on_escape(&window, move || escaping.hide_window());

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    header.set_decoration_layout(Some(":close"));
    header.set_title_widget(Some(&gtk::Label::new(Some("z13helper"))));
    toolbar.add_top_bar(&header);
    let daemon_banner = adw::Banner::new("");
    toolbar.add_top_bar(&daemon_banner);
    let persistent_banner = adw::Banner::new("");
    toolbar.add_top_bar(&persistent_banner);
    *state.persistent_banner.borrow_mut() = Some(persistent_banner);

    let pages = state.gamescope.as_ref().map(|_| gamescope_pages());
    let controls = Controls {
        state: state.clone(),
        sync: SyncGuard::default(),
        pending_writes: Rc::default(),
    };
    let content = padded_box(16);
    let view = MainView {
        mode: ModeView::add_to(&content, &controls, &window),
        display: DisplayView::add_to(&content, &controls),
        lightbar: LightingView::add_to(
            &content,
            &controls,
            pages.as_ref(),
            "Lightbar",
            "display-brightness-symbolic",
            "lightbar",
        ),
        keyboard: LightingView::add_to(
            &content,
            &controls,
            pages.as_ref(),
            "Laptop Keyboard",
            "input-keyboard-symbolic",
            "keyboard",
        ),
        battery: BatteryView::add_to(&content, &controls),
        banner: daemon_banner,
        controls,
    };
    add_footer(&content, state);

    let pixels = |size| {
        state
            .gamescope
            .as_ref()
            .map_or(size, |gamescope| gamescope.pixels(size))
    };
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(pixels(600));
    clamp.set_tightening_threshold(pixels(500));
    clamp.set_child(Some(&content));
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&clamp)
        .build();
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&scroller));
    state.set_main_toasts(&toasts);
    toolbar.set_content(Some(&toasts));
    if let Some((gamescope, pages)) = state.gamescope.as_ref().zip(pages) {
        pages.add_named(&toolbar, Some("main"));
        let dismiss = state.clone();
        let wrapper = gamescope.wrap_panel(&pages, GAMESCOPE_MAIN_WINDOW_WIDTH, None, move || {
            dismiss.hide_window();
        });
        window.set_content(Some(&wrapper));
    } else {
        window.set_content(Some(&toolbar));
    }

    state.add_status_listener(move |status| view.show_status(status));
    window
}

/// Gamescope shows the color picker as a page of the panel, not as a window.
fn gamescope_pages() -> gtk::Stack {
    let pages = gtk::Stack::new();
    pages.set_transition_type(gtk::StackTransitionType::Crossfade);
    pages.set_transition_duration(120);
    pages.set_hhomogeneous(false);
    pages.set_vhomogeneous(false);
    pages.set_widget_name("gamescope-main-pages");
    pages
}

/// What every settings control needs to act on the daemon.
#[derive(Clone)]
struct Controls {
    state: Rc<AppState>,
    /// Active while controls are filled from daemon state.
    sync: SyncGuard,
    /// Setting writes on their way, or about to be. State read before them is
    /// older than the controls and must not move them back.
    pending_writes: Rc<Cell<u32>>,
}

impl Controls {
    fn hold(&self) {
        self.pending_writes.set(self.pending_writes.get() + 1);
    }

    fn release(&self) {
        self.pending_writes.set(self.pending_writes.get() - 1);
    }

    /// Send one setting; `name` starts the message if the daemon refuses it.
    fn send(&self, name: String, command: Command, failed: impl FnOnce() + 'static) {
        self.hold();
        let client = self.state.client.clone();
        let controls = self.clone();
        worker::blocking(
            move || client.send(command),
            move |result| {
                controls.release();
                if let Err(error) = result {
                    failed();
                    controls
                        .state
                        .report_error(&format!("{name} failed: {error}"));
                }
            },
        );
    }
}

struct MainView {
    mode: ModeView,
    display: DisplayView,
    lightbar: LightingView,
    keyboard: LightingView,
    battery: BatteryView,
    banner: adw::Banner,
    controls: Controls,
}

impl MainView {
    fn show_status(&self, status: &Result<WireStatus, DaemonError>) {
        match status {
            Ok(status) => {
                self.banner.set_revealed(false);
                self.sync_from(status);
            }
            Err(error) => {
                let message = error.to_string();
                if !self.banner.is_revealed() || self.banner.title() != message.as_str() {
                    tracing::warn!(%error, "z13helperd state unavailable");
                }
                self.banner.set_title(&message);
                self.banner.set_revealed(true);
            }
        }
    }

    fn sync_from(&self, daemon: &WireStatus) {
        self.controls.sync.run(|| {
            self.mode.sync_from(&self.controls.state, daemon);
            if self.controls.pending_writes.get() != 0 {
                return;
            }
            self.display.sync_from(
                self.controls
                    .state
                    .config
                    .borrow()
                    .panel_overdrive_always_on,
            );
            self.battery.sync_from(daemon);
            if let Some(lighting) = daemon.devices.get("lightbar") {
                self.lightbar.sync_from(lighting);
            }
            if let Some(lighting) = daemon.devices.get("keyboard") {
                self.keyboard.sync_from(lighting);
            }
        });
    }
}

#[derive(Clone)]
struct ModeView {
    label: gtk::Label,
    telemetry: gtk::Label,
    buttons: Rc<[(&'static str, gtk::ToggleButton)]>,
}

impl ModeView {
    fn add_to(content: &gtk::Box, controls: &Controls, window: &adw::ApplicationWindow) -> Self {
        let state = &controls.state;
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.add_css_class("title-4");
        let telemetry = gtk::Label::new(Some("APU: —°C  Fan: — RPM"));
        telemetry.add_css_class("dim-label");
        telemetry.set_xalign(1.0);
        header.append(&label);
        header.append(&telemetry);
        content.append(&header);

        // Keep quick mode switching focused on the three built-ins. Custom
        // profiles are created, selected, and edited in Fans + Power.
        let grid = gtk::Grid::builder()
            .column_spacing(8)
            .row_spacing(8)
            .column_homogeneous(true)
            .build();
        content.append(&grid);
        let buttons: Rc<[_]> = [
            ("Silent", "silent"),
            ("Balanced", "balanced"),
            ("Turbo", "turbo"),
        ]
        .into_iter()
        .zip(0..)
        .map(|((name, id), column)| {
            let button = gtk::ToggleButton::with_label(name);
            button.add_css_class("mode-button");
            button.add_css_class(id);
            button.set_hexpand(true);
            grid.attach(&button, column, 0, 1, 1);
            (id, button)
        })
        .collect();
        for (_, button) in &buttons[1..] {
            button.set_group(Some(&buttons[0].1));
        }
        for &(id, ref button) in buttons.iter() {
            let controls = controls.clone();
            button.connect_toggled(move |button| {
                if button.is_active() && !controls.sync.active() {
                    power::select_profile(&controls.state, id);
                }
            });
        }

        let fans = gtk::Button::with_label("Fans +\nPower");
        fans.add_css_class("editor-button");
        fans.set_hexpand(true);
        let parent = window.clone();
        let opener = state.clone();
        fans.connect_clicked(move |_| fans_window::present(&opener, &parent));
        grid.attach(&fans, 3, 0, 1, 1);

        let view = Self {
            label,
            telemetry,
            buttons,
        };
        controls.sync.run(|| view.sync_active_profile(state));
        // Daemon status lags behind an in-flight apply; the active profile is local.
        let active = view.clone();
        let sync = controls.sync.clone();
        state.set_active_profile_listener(Rc::new(move |state| {
            sync.run(|| active.sync_active_profile(state));
        }));
        view
    }

    fn sync_active_profile(&self, state: &AppState) {
        let config = state.config.borrow();
        let label = config
            .active()
            .map_or_else(|| "Mode: Balanced".into(), mode_label);
        self.label.set_label(&label);
        for (id, button) in self.buttons.iter() {
            button.set_active(*id == config.active_profile);
        }
    }

    fn sync_from(&self, state: &AppState, daemon: &WireStatus) {
        self.sync_active_profile(state);
        self.telemetry.set_label(&format!(
            "APU: {}°C  Fans: {} / {} RPM",
            daemon
                .telemetry
                .temperature_c
                .map_or_else(|| "—".into(), |value| value.to_string()),
            daemon.telemetry.fan_rpms[0],
            daemon.telemetry.fan_rpms[1]
        ));
    }
}

struct DisplayView {
    plugged_in: gtk::ToggleButton,
    always: gtk::ToggleButton,
}

impl DisplayView {
    fn add_to(content: &gtk::Box, controls: &Controls) -> Self {
        let (section, ..) = add_section(content, "Display", "computer-symbolic");
        let plugged_in = gtk::ToggleButton::with_label("Plugged in");
        let always = gtk::ToggleButton::with_label("Always");
        always.set_group(Some(&plugged_in));
        let choices = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        choices.add_css_class("linked");
        choices.append(&plugged_in);
        choices.append(&always);
        let title = gtk::Label::new(Some("Panel overdrive"));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        // Not a list row: that would take focus ahead of its buttons.
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("card");
        row.add_css_class("display-row");
        row.append(&title);
        row.append(&choices);
        section.append(&row);

        let view = Self { plugged_in, always };
        view.sync_from(controls.state.config.borrow().panel_overdrive_always_on);
        let controls = controls.clone();
        view.always.connect_toggled(move |always| {
            if controls.sync.active() {
                return;
            }
            let state = &controls.state;
            state.config.borrow_mut().panel_overdrive_always_on = always.is_active();
            state.save_config();
            state.apply_panel_overdrive_policy();
        });
        view
    }

    fn sync_from(&self, always_on: bool) {
        let choice = if always_on {
            &self.always
        } else {
            &self.plugged_in
        };
        choice.set_active(true);
    }
}

#[derive(Clone)]
struct BatteryView {
    title: gtk::Label,
    status: gtk::Label,
    limit: gtk::Scale,
    one_time: gtk::ToggleButton,
    charge: gtk::Label,
}

impl BatteryView {
    fn add_to(content: &gtk::Box, controls: &Controls) -> Self {
        let (section, header, title) = add_section(content, "", "z13helper-battery-limit-symbolic");
        let status = gtk::Label::new(Some("—"));
        status.add_css_class("dim-label");
        status.set_xalign(1.0);
        header.append(&status);

        let limit = gtk::Scale::with_range(gtk::Orientation::Horizontal, 40.0, 100.0, 5.0);
        limit.set_draw_value(false);
        limit.set_hexpand(true);
        // Preserve the visual left alignment without reducing GtkScale's
        // effective minimum width below the size required by its theme.
        limit.set_size_request(42, -1);
        limit.set_margin_start(-8);
        limit.set_digits(0);
        limit.set_round_digits(0);
        let one_time = gtk::ToggleButton::with_label("100%");
        one_time.set_valign(gtk::Align::Center);
        one_time.set_size_request(64, -1);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&limit);
        row.append(&one_time);
        section.append(&row);

        let charge = gtk::Label::new(Some("Charge: —%"));
        charge.add_css_class("dim-label");
        charge.set_halign(gtk::Align::End);
        section.append(&charge);

        let view = Self {
            title,
            status,
            limit,
            one_time,
            charge,
        };
        view.show_limit(false, None);
        view.connect_limit(controls);
        view.connect_one_time(controls);
        view
    }

    /// Send the limit once the slider rests, in the steps the scale shows.
    fn connect_limit(&self, controls: &Controls) {
        let view = self.clone();
        let controls = controls.clone();
        let debounce = Rc::new(Cell::new(None::<glib::SourceId>));
        self.limit.connect_value_changed(move |scale| {
            let limit = battery_limit_step(scale.value());
            if !view.one_time.is_active() {
                view.title
                    .set_label(&battery_limit_title(false, Some(limit)));
            }
            if controls.sync.active() {
                return;
            }
            controls.sync.run(|| scale.set_value(f64::from(limit)));
            // One hold spans every change until the write takes over.
            match debounce.take() {
                Some(timer) => timer.remove(),
                None => controls.hold(),
            }
            let settled = debounce.clone();
            let controls = controls.clone();
            debounce.set(Some(glib::timeout_add_local_once(
                std::time::Duration::from_millis(200),
                move || {
                    settled.set(None);
                    controls.send(
                        "Battery limit".into(),
                        Command::SetBatteryLimit { limit },
                        || {},
                    );
                    controls.release();
                },
            )));
        });
    }

    fn connect_one_time(&self, controls: &Controls) {
        let view = self.clone();
        let controls = controls.clone();
        self.one_time.connect_toggled(move |button| {
            if controls.sync.active() {
                return;
            }
            let enabled = button.is_active();
            let limit = Some(view.limit.value().round() as i32);
            view.show_limit(enabled, limit);
            let failed = view.clone();
            let sync = controls.sync.clone();
            controls.send(
                "One-time charge".into(),
                Command::SetBatteryOneTimeCharge { enabled },
                move || sync.run(|| failed.show_limit(!enabled, limit)),
            );
        });
    }

    fn show_limit(&self, one_time: bool, limit: Option<i32>) {
        self.one_time.set_active(one_time);
        if one_time {
            self.one_time.add_css_class("suggested-action");
            self.one_time
                .set_tooltip_text(Some("Cancel one-time charge"));
        } else {
            self.one_time.remove_css_class("suggested-action");
            self.one_time.set_tooltip_text(Some("Charge once to 100%"));
        }
        self.title.set_label(&battery_limit_title(one_time, limit));
    }

    fn sync_from(&self, daemon: &WireStatus) {
        if let Some(limit) = daemon.battery_limit {
            self.limit.set_value(f64::from(limit.clamp(40, 100)));
        }
        self.show_limit(daemon.battery_one_time_charge, daemon.battery_limit);
        let battery = &daemon.battery;
        self.charge.set_label(
            &battery
                .charge_percent
                .map_or_else(|| "Charge: —%".into(), |value| format!("Charge: {value}%")),
        );
        self.charge
            .set_tooltip_text(Some(&battery.health_percent.map_or_else(
                || "Battery health: unavailable".into(),
                |value| format!("Battery health: {value}%"),
            )));
        self.status.set_label(&battery_status_label(
            battery.status.as_deref(),
            battery.power_microwatts,
        ));
    }
}

#[derive(Clone)]
struct LightingView {
    modes: gtk::DropDown,
    color: gtk::ColorDialogButton,
    speed: gtk::DropDown,
    /// Last enabled daemon state; supplies the fields the GUI cannot edit.
    lit: Rc<RefCell<LightingState>>,
}

impl LightingView {
    fn add_to(
        content: &gtk::Box,
        controls: &Controls,
        pages: Option<&gtk::Stack>,
        title: &str,
        icon_name: &str,
        device: &'static str,
    ) -> Self {
        let state = &controls.state;
        let in_gamescope = state.gamescope.is_some();
        let (section, ..) = add_section(content, title, icon_name);
        let dropdown = |names: &[&str], tooltip| {
            let dropdown = gtk::DropDown::from_strings(names);
            dropdown.set_valign(gtk::Align::Center);
            dropdown.set_tooltip_text(Some(tooltip));
            let control: gtk::Widget = if in_gamescope {
                gamescope_choice::grid(&dropdown, names, 3).upcast()
            } else {
                dropdown.clone().upcast()
            };
            (dropdown, control)
        };
        let (modes, mode_control) =
            dropdown(&LIGHTING_MODES.map(|mode| mode.label), "Lighting mode");
        modes.set_hexpand(true);
        let (speed, speed_control) =
            dropdown(&LIGHTING_SPEEDS.map(|(label, _)| label), "Animation speed");
        let color = gtk::ColorDialogButton::new(Some(
            gtk::ColorDialog::builder()
                .title("Choose Lighting Color")
                .modal(true)
                .with_alpha(false)
                .build(),
        ));
        color.set_valign(gtk::Align::Center);
        color.set_size_request(64, -1);
        color.set_tooltip_text(Some("Lighting color"));
        install_color_chooser(state, &color, pages);

        if in_gamescope {
            section.append(&mode_control);
            let secondary = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            secondary.append(&color);
            secondary.append(&speed_control);
            section.append(&secondary);
        } else {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&mode_control);
            row.append(&color);
            row.append(&speed_control);
            section.append(&row);
        }

        let view = Self {
            modes,
            color,
            speed,
            lit: Rc::new(RefCell::new(LightingState {
                color2: "000000".into(),
                brightness: 3,
                ..LightingState::default()
            })),
        };
        // The first row, Off, has neither.
        view.color.set_visible(false);
        speed_control.set_visible(false);
        let color = view.color.clone();
        view.modes.connect_selected_notify(move |modes| {
            let mode = &LIGHTING_MODES[modes.selected() as usize];
            color.set_visible(mode.has_color);
            speed_control.set_visible(mode.has_speed);
        });
        let send = {
            let view = view.clone();
            let controls = controls.clone();
            move || {
                if !controls.sync.active() {
                    controls.send(
                        format!("{device} lighting"),
                        Command::SetLighting {
                            device: device.into(),
                            state: view.selected(),
                        },
                        || {},
                    );
                }
            }
        };
        let send_mode = send.clone();
        view.modes.connect_selected_notify(move |_| send_mode());
        let send_speed = send.clone();
        view.speed.connect_selected_notify(move |_| send_speed());
        view.color.connect_rgba_notify(move |_| send());
        view
    }

    fn selected(&self) -> LightingState {
        let mode = self.modes.selected() as usize;
        let (_, speed) = LIGHTING_SPEEDS[self.speed.selected() as usize];
        let rgba = self.color.rgba();
        let [red, green, blue] =
            [rgba.red(), rgba.green(), rgba.blue()].map(|channel| (channel * 255.0).round() as u8);
        LightingState {
            enabled: mode != 0,
            mode: LIGHTING_MODES[mode].wire.into(),
            color: format!("{red:02X}{green:02X}{blue:02X}"),
            speed: speed.into(),
            ..self.lit.borrow().clone()
        }
    }

    fn sync_from(&self, lighting: &LightingState) {
        if lighting.enabled {
            self.lit.replace(lighting.clone());
        }
        self.modes.set_selected(lighting_mode_index(lighting));
        if let Ok(color) =
            gtk::gdk::RGBA::parse(format!("#{}", lighting.color.trim_start_matches('#')))
        {
            self.color.set_rgba(&color);
        }
        self.speed
            .set_selected(lighting_speed_index(&lighting.speed));
    }
}

/// Add a section; returns it, its header row, and the heading in that row.
fn add_section(
    content: &gtk::Box,
    title: &str,
    icon_name: &str,
) -> (gtk::Box, gtk::Box, gtk::Label) {
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.append(&gtk::Image::from_icon_name(icon_name));
    header.append(&heading);
    let section = gtk::Box::new(gtk::Orientation::Vertical, 6);
    section.append(&header);
    content.append(&section);
    (section, header, heading)
}

fn add_footer(content: &gtk::Box, state: &Rc<AppState>) {
    let version = gtk::Label::new(Some(concat!("v", env!("CARGO_PKG_VERSION"))));
    version.add_css_class("dim-label");
    version.set_hexpand(true);
    version.set_valign(gtk::Align::End);
    version.set_xalign(0.0);
    let hide = gtk::Button::with_label("Hide");
    hide.set_tooltip_text(Some("Hide z13helper"));
    let hiding = state.clone();
    hide.connect_clicked(move |_| hiding.hide_window());
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.append(&version);
    footer.append(&hide);
    content.append(&footer);
}

fn lighting_mode_index(lighting: &LightingState) -> u32 {
    if !lighting.enabled {
        return 0;
    }
    LIGHTING_MODES
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, mode)| mode.wire == lighting.mode)
        .map_or(1, |(index, _)| index as u32)
}

fn lighting_speed_index(wire: &str) -> u32 {
    LIGHTING_SPEEDS
        .iter()
        .position(|&(_, speed)| speed == wire)
        .unwrap_or(1) as u32
}

fn battery_status_label(status: Option<&str>, power_microwatts: Option<u64>) -> String {
    let status = status.filter(|status| !status.is_empty()).unwrap_or("—");
    if status == "Full" {
        return status.into();
    }
    power_microwatts.map_or_else(
        || status.into(),
        |power| format!("{status}: {:.1} W", power as f64 / 1_000_000.0),
    )
}

/// Nearest limit the slider stops at.
fn battery_limit_step(value: f64) -> i32 {
    ((value / 5.0).round() as i32 * 5).clamp(40, 100)
}

fn battery_limit_title(one_time_charge: bool, normal_limit: Option<i32>) -> String {
    if one_time_charge {
        "Battery Charge Limit: One time to 100%".into()
    } else {
        normal_limit.map_or_else(
            || "Battery Charge Limit: —%".into(),
            |limit| format!("Battery Charge Limit: {limit}%"),
        )
    }
}

// GtkColorDialog intentionally does not expose its window or sizing. Gamescope
// keeps the chooser inside the existing overlay surface; desktop sessions use
// the application-owned transient below.
#[allow(deprecated)]
fn install_color_chooser(
    state: &Rc<AppState>,
    button: &gtk::ColorDialogButton,
    gamescope_pages: Option<&gtk::Stack>,
) {
    // GtkColorDialogButton runs its built-in activation before regular signal
    // handlers. Claim pointer activation during capture so only our
    // application-owned chooser is opened.
    let click = gtk::GestureClick::new();
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let color_button = button.clone();
    let gamescope_pages = gamescope_pages.cloned();
    let gamescope_picker_height = state.gamescope.as_ref().map(|gamescope| {
        gamescope
            .panel_size(GAMESCOPE_MAIN_WINDOW_WIDTH, GAMESCOPE_COLOR_PICKER_HEIGHT)
            .1
    });
    let chooser_state = state.clone();
    let open_chooser: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(pages) = gamescope_pages.as_ref() {
            present_inline_color_chooser(
                pages,
                &color_button,
                gamescope_picker_height.expect("gamescope picker height"),
            );
        } else {
            present_color_chooser(&chooser_state, &color_button);
        }
    });
    let in_gamescope = state.gamescope.is_some();
    let click_chooser = open_chooser.clone();
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        // Under gamescope/Xwayland the release is often dropped after a
        // capture-phase claim, so open immediately there. Desktop keeps the
        // normal press-claim / release-open sequence.
        if in_gamescope {
            click_chooser();
        }
    });
    if !in_gamescope {
        let click_chooser = open_chooser.clone();
        click.connect_released(move |gesture, _, x, y| {
            // Match ordinary button activation: releasing outside the widget
            // cancels the click.
            let Some(widget) = gesture.widget() else {
                return;
            };
            if x < 0.0 || y < 0.0 || x > f64::from(widget.width()) || y > f64::from(widget.height())
            {
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            click_chooser();
        });
    }
    button.add_controller(click);
    state.register_controller_activation(button, move || open_chooser());
}

#[allow(deprecated)]
fn present_inline_color_chooser(pages: &gtk::Stack, button: &gtk::ColorDialogButton, height: i32) {
    if let Some(previous) = pages.child_by_name("color-picker") {
        pages.remove(&previous);
    }

    let chooser = gtk::ColorChooserWidget::new();
    chooser.set_use_alpha(false);
    chooser.set_rgba(&button.rgba().with_alpha(1.0));
    chooser.set_hexpand(true);
    chooser.set_vexpand(true);

    let toolbar = adw::ToolbarView::new();
    toolbar.set_height_request(height);
    let header = adw::HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    header.set_title_widget(Some(&gtk::Label::new(Some("Choose Lighting Color"))));

    let back = gtk::Button::with_label("Back");
    back.set_tooltip_text(Some("Cancel color selection"));
    let pages_back = pages.clone();
    back.connect_clicked(move |_| pages_back.set_visible_child_name("main"));
    header.pack_start(&back);

    let apply = gtk::Button::with_label("Apply");
    apply.add_css_class("suggested-action");
    let pages_apply = pages.clone();
    let chooser_apply = chooser.clone();
    let color_button = button.clone();
    apply.connect_clicked(move |_| {
        color_button.set_rgba(&chooser_apply.rgba().with_alpha(1.0));
        pages_apply.set_visible_child_name("main");
    });
    header.pack_end(&apply);
    toolbar.add_top_bar(&header);

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .hexpand(true)
        .vexpand(true)
        .child(&chooser)
        .build();
    toolbar.set_content(Some(&scroller));
    pages.add_named(&toolbar, Some("color-picker"));
    pages.set_visible_child_name("color-picker");
}

#[allow(deprecated)]
fn present_color_chooser(state: &Rc<AppState>, button: &gtk::ColorDialogButton) {
    let Some(parent) = button.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::ColorChooserDialog::new(Some("Choose Lighting Color"), Some(&parent));
    dialog.set_modal(true);
    dialog.set_resizable(false);
    dialog.set_use_alpha(false);
    dialog.set_rgba(&button.rgba().with_alpha(1.0));
    connect_color_chooser_response(&dialog, button);

    // Wayland does not let clients reposition a mapped transient after its
    // contents resize. Remap the larger editor as a fresh transient instead;
    // KWin then centers both sizes independently.
    let color_button = button.clone();
    let editor_state = state.clone();
    dialog.connect_show_editor_notify(move |dialog| {
        if dialog.shows_editor() {
            let initial = dialog.rgba().with_alpha(1.0);
            dialog.close();
            present_custom_color_editor(&editor_state, &color_button, &initial);
        }
    });
    state.present_auxiliary(&dialog);
}

#[allow(deprecated)]
fn present_custom_color_editor(
    state: &Rc<AppState>,
    button: &gtk::ColorDialogButton,
    initial: &gtk::gdk::RGBA,
) {
    let Some(parent) = button.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::ColorChooserDialog::new(Some("Choose Lighting Color"), Some(&parent));
    dialog.set_modal(true);
    dialog.set_resizable(false);
    dialog.set_size_request(340, 420);
    dialog.set_use_alpha(false);
    dialog.set_rgba(initial);
    // Select the editor before mapping. Its reported natural size only covers
    // the scrollable viewport, so retain a compact minimum that fits all of
    // the editor controls without restoring the previous oversized panel.
    dialog.set_show_editor(true);
    connect_color_chooser_response(&dialog, button);
    state.present_auxiliary(&dialog);
}

#[allow(deprecated)]
fn connect_color_chooser_response(
    dialog: &gtk::ColorChooserDialog,
    button: &gtk::ColorDialogButton,
) {
    let color_button = button.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Ok {
            color_button.set_rgba(&dialog.rgba().with_alpha(1.0));
        }
        dialog.close();
    });
}

#[cfg(test)]
mod battery_tests {
    use super::{battery_limit_step, battery_limit_title, battery_status_label};

    #[test]
    fn formats_status_with_live_power() {
        assert_eq!(
            battery_status_label(Some("Charging"), Some(14_500_000)),
            "Charging: 14.5 W"
        );
        assert_eq!(battery_status_label(Some("Full"), Some(0)), "Full");
        assert_eq!(battery_status_label(Some("Full"), Some(12_300_000)), "Full");
        assert_eq!(battery_status_label(None, None), "—");
    }

    #[test]
    fn slider_stops_at_multiples_of_five_from_40_to_100() {
        let steps = [38.0, 42.0, 43.0, 77.4, 98.0, 103.0].map(battery_limit_step);
        assert_eq!(steps, [40, 40, 45, 75, 100, 100]);
    }

    #[test]
    fn formats_normal_and_one_time_charge_limits() {
        assert_eq!(
            battery_limit_title(false, Some(80)),
            "Battery Charge Limit: 80%"
        );
        assert_eq!(
            battery_limit_title(true, Some(80)),
            "Battery Charge Limit: One time to 100%"
        );
    }
}

#[cfg(test)]
mod lighting_tests {
    use super::{LIGHTING_MODES, LIGHTING_SPEEDS, lighting_mode_index, lighting_speed_index};
    use z13helper_core::LightingState;

    #[test]
    fn tables_keep_dropdown_order_and_map_daemon_state_to_rows() {
        let rows = LIGHTING_MODES.map(|m| (m.label, m.wire, m.has_color, m.has_speed));
        assert_eq!(rows[0], ("Off", "static", false, false));
        assert_eq!(rows[1], ("Static", "static", true, false));
        assert_eq!(rows[2], ("Breathe", "breathe", true, true));
        assert_eq!(rows[3], ("Cycle", "cycle", false, true));
        assert_eq!(rows[4], ("Rainbow", "rainbow", false, true));
        assert_eq!(rows[5], ("Strobe", "strobe", true, true));
        assert_eq!(
            LIGHTING_SPEEDS,
            [("Slow", "slow"), ("Normal", "normal"), ("Fast", "fast")]
        );

        let lit = |mode: &str, enabled| LightingState {
            enabled,
            mode: mode.into(),
            ..LightingState::default()
        };
        assert_eq!(lighting_mode_index(&lit("rainbow", false)), 0);
        assert_eq!(lighting_mode_index(&lit("static", true)), 1);
        assert_eq!(lighting_mode_index(&lit("unknown", true)), 1);
        assert_eq!(lighting_mode_index(&lit("breathe", true)), 2);
        assert_eq!(lighting_mode_index(&lit("strobe", true)), 5);
        assert_eq!(lighting_speed_index("slow"), 0);
        assert_eq!(lighting_speed_index("fast"), 2);
        assert_eq!(lighting_speed_index("bogus"), 1);
    }
}
