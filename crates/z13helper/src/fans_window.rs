//! Fans + Power window: profile editor, power limits, undervolt, fan curves.

use std::rc::Rc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use z13helper_core::curve::pwm_to_percent;
use z13helper_core::{
    ApplyRequest, Command, DaemonError, FanControlMode, MAX_CPU_TEMP_LIMIT_C, MAX_FAN_HYSTERESIS,
    MAX_FAN_TEMPERATURE_AVERAGE_SECONDS, MAX_FPPT_WATTS, MAX_PPT_WATTS, MAX_UNDERVOLT,
    MIN_CPU_TEMP_LIMIT_C, MIN_FAN_HYSTERESIS, MIN_PPT_WATTS, MIN_UNDERVOLT, Profile, WireStatus,
    fan_protection_required, stock_fan_curves, stock_ppt,
};

use crate::app::AppState;
use crate::curve_editor::CurveEditor;
use crate::profile_edit::ProfileEdit;
use crate::widgets::{confirm, on_escape, padded_box, set_margins, value_scale};
use crate::{gamescope_choice, power, worker};

/// PPD row entry for a profile that leaves the power profile alone.
const NO_PPD: &str = "disabled";

pub struct FansWindow {
    window: adw::Window,
    toasts: adw::ToastOverlay,
    edit: ProfileEdit,
    profiles: ProfileBar,
    restore: gtk::Button,
    fans: FanControls,
    power: PowerControls,
    advanced: AdvancedControls,
}

/// Open the window on the active profile. It is built once and then reused.
pub fn present(state: &Rc<AppState>, parent: &impl IsA<gtk::Window>) {
    if let Some(fans) = state.fans_window.get() {
        if state.editing_profile_id() != state.active_profile_id() {
            fans.show_profile(&state.active_profile_id());
        }
        state.set_fans_window_visible(true);
        state.present_existing_auxiliary(fans.window.upcast_ref());
    } else {
        let fans = state
            .fans_window
            .get_or_init(|| FansWindow::build(state, parent));
        state.set_fans_window_visible(true);
        state.present_auxiliary(&fans.window);
    }
}

impl FansWindow {
    fn build(state: &Rc<AppState>, parent: &impl IsA<gtk::Window>) -> Rc<Self> {
        let in_gamescope = state.gamescope.is_some();
        let (width, height) = state
            .gamescope
            .as_ref()
            .map_or((920, 720), |gamescope| gamescope.panel_size(920, 720));
        let window = adw::Window::builder()
            .application(&state.app)
            .transient_for(parent)
            .title("Fans + Power")
            .default_width(width)
            .default_height(height)
            .build();
        let (profile_bar, profiles) = ProfileBar::new(in_gamescope);
        let (power_page, power) = PowerControls::new(in_gamescope);
        let (advanced_page, advanced) = AdvancedControls::new();
        let (fans_page, fans) = FanControls::new();
        let restore = gtk::Button::with_label("Restore Factory Defaults");
        restore.set_tooltip_text(Some(
            "Reset Silent, Balanced, Turbo (or the selected custom) to stock power, fans, APU temperature, and undervolt.",
        ));

        let this = Rc::new(Self {
            window,
            toasts: adw::ToastOverlay::new(),
            edit: ProfileEdit::new(state),
            profiles,
            restore,
            fans,
            power,
            advanced,
        });
        this.lay_out(&profile_bar, &power_page, &advanced_page, &fans_page);

        state.select_editing_profile(&state.active_profile_id());
        this.sync_profile_names();
        this.reload();

        this.connect_window();
        this.connect_profiles();
        this.connect_power();
        this.connect_fans();
        this.connect_advanced();
        state.set_fans_toasts(&this.toasts);
        let status = this.clone();
        state.add_status_listener(move |result| status.show_status(result));
        this
    }

    fn lay_out(
        &self,
        profile_bar: &gtk::Box,
        power_page: &gtk::Box,
        advanced_page: &gtk::Box,
        fans_page: &gtk::Box,
    ) {
        let header = adw::HeaderBar::new();
        header.set_show_start_title_buttons(false);
        header.set_show_end_title_buttons(false);
        header.set_title_widget(Some(&gtk::Label::new(Some("Fans + Power"))));
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_tooltip_text(Some("Close Fans + Power"));
        close.update_property(&[gtk::accessible::Property::Label("Close Fans + Power")]);
        let closing = self.window.clone();
        close.connect_clicked(move |_| closing.close());
        header.pack_end(&close);

        let stack = gtk::Stack::new();
        stack.set_vhomogeneous(false);
        stack.add_titled(power_page, Some("cpu"), "CPU");
        stack.add_titled(advanced_page, Some("advanced"), "Advanced");
        let switcher = gtk::StackSwitcher::new();
        switcher.set_stack(Some(&stack));
        switcher.set_margin_top(12);
        switcher.set_margin_start(12);
        switcher.set_margin_end(12);
        let left = padded_box(8);
        left.add_css_class("card");
        left.append(&switcher);
        left.append(&stack);

        let split_view = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(
                &vertical_scroller(&left),
                "Power & Undervolt",
            ))
            .content(&adw::NavigationPage::new(
                &vertical_scroller(fans_page),
                "Fan Curves & Controls",
            ))
            .min_sidebar_width(300.0)
            .max_sidebar_width(380.0)
            .sidebar_width_fraction(0.36)
            .vexpand(true)
            .build();
        split_view.add_css_class("fans-split-view");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.append(&self.restore);

        let root = padded_box(12);
        root.append(profile_bar);
        root.append(&split_view);
        root.append(&actions);
        self.toasts.set_child(Some(&root));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&self.toasts));
        if let Some(gamescope) = self.edit.state.gamescope.as_ref() {
            self.window.add_css_class("gamescope-overlay-window");
            self.window.set_decorated(false);
            self.window.fullscreen();
            let closing = self.window.clone();
            let wrapper = gamescope.wrap_panel(&toolbar, 920, Some(720), move || closing.close());
            self.window.set_content(Some(&wrapper));
        } else {
            self.window.set_content(Some(&toolbar));
        }
    }

    /// Edit another profile, committing what the previous one is still owed.
    fn show_profile(&self, id: &str) {
        self.edit.flush();
        self.edit.state.select_editing_profile(id);
        self.reload();
    }

    /// Fill every control from the edited profile.
    pub fn reload(&self) {
        let id = self.edit.state.editing_profile_id();
        let (index, profile) = {
            let config = self.edit.state.config.borrow();
            let Some(index) = config.profiles.iter().position(|p| p.id == id) else {
                return;
            };
            (index, config.profiles[index].clone())
        };
        self.edit.loading.run(|| {
            self.profiles.selector.set_selected(index as u32);
            self.fans.load(&profile);
            self.power.load(&profile);
            self.advanced.load(&profile);
        });
        self.profiles.rename.set_sensitive(!profile.builtin);
        self.profiles.remove.set_sensitive(!profile.builtin);
        self.sync_protection();
    }

    fn sync_profile_names(&self) {
        let config = self.edit.state.config.borrow();
        let names: Vec<&str> = config.profiles.iter().map(|p| p.name.as_str()).collect();
        self.edit.loading.run(|| {
            self.profiles
                .selector
                .set_model(Some(&gtk::StringList::new(&names)));
        });
    }

    /// Show whether the daemon will lock the final two curve points.
    fn sync_protection(&self) {
        let state = &self.edit.state;
        let (disabled, protected) = {
            let config = state.config.borrow();
            let disabled = config.disable_high_power_fan_protection;
            let protected = config
                .find(&state.editing_profile_id())
                .is_some_and(|profile| high_power_protection(profile, disabled));
            (disabled, protected)
        };
        for curve in &self.fans.curves {
            curve.set_high_power_protection(protected);
        }
        self.power.protection_warning.set_visible(protected);
        self.edit
            .loading
            .run(|| self.advanced.disable_protection.set_active(disabled));
    }

    fn show_status(&self, result: &Result<WireStatus, DaemonError>) {
        let temperature = result
            .as_ref()
            .ok()
            .and_then(|status| status.telemetry.temperature_c);
        for curve in &self.fans.curves {
            curve.set_temperature(temperature);
        }
        let status = match result {
            Ok(status) => status,
            Err(error) => {
                self.power.ppd.set_sensitive(false);
                self.advanced.set_available(None);
                self.fans.direct.set_sensitive(false);
                self.fans.sync_direct();
                self.fans
                    .status
                    .set_label(&format!("z13helperd unavailable: {error}"));
                return;
            }
        };
        self.sync_ppd_choices(&status.capabilities.ppd_profiles);
        self.advanced
            .set_available(Some(status.capabilities.undervolt));
        self.fans
            .direct
            .set_sensitive(status.capabilities.direct_fans);
        self.fans.sync_direct();
        self.fans.status.set_label(&fan_status_label(status));
    }

    /// Replaces the choices only when they changed: the row may be open.
    fn sync_ppd_choices(&self, available: &[String]) {
        let choices: Vec<&str> = available
            .iter()
            .map(String::as_str)
            .chain([NO_PPD])
            .collect();
        let row = &self.power.ppd;
        if string_items(row.model()) != choices {
            let state = &self.edit.state;
            let selected = state
                .config
                .borrow()
                .find(&state.editing_profile_id())
                .and_then(|profile| profile.ppd_profile.clone());
            self.edit.loading.run(|| {
                row.set_model(Some(&gtk::StringList::new(&choices)));
                self.power.select_ppd(selected.as_deref());
            });
        }
        row.set_sensitive(!available.is_empty());
    }

    fn connect_window(self: &Rc<Self>) {
        let closing = self.window.clone();
        on_escape(&self.window, move || closing.close());
        let this = self.clone();
        self.window.connect_close_request(move |window| {
            this.edit.flush();
            this.edit.state.hide_auxiliary(window.upcast_ref());
            this.edit.state.set_fans_window_visible(false);
            glib::Propagation::Stop
        });
        let this = self.clone();
        self.restore.connect_clicked(move |_| {
            let restore = this.clone();
            confirm(
                &this.window,
                "Restore Factory Defaults?",
                &format!(
                    "Reset “{}” power, fan, APU temperature, and undervolt settings?",
                    this.edited_name()
                ),
                "Restore",
                move || restore.restore_factory_defaults(),
            );
        });
    }

    fn connect_profiles(self: &Rc<Self>) {
        // Selecting a profile here also makes it the active one.
        let this = self.clone();
        self.profiles
            .selector
            .connect_selected_notify(move |selector| {
                let state = &this.edit.state;
                let id = state
                    .config
                    .borrow()
                    .profiles
                    .get(selector.selected() as usize)
                    .map(|profile| profile.id.clone());
                if let Some(id) = id.filter(|_| !this.edit.loading.active()) {
                    this.show_profile(&id);
                    power::select_profile(state, &id);
                }
            });

        let this = self.clone();
        self.profiles.add.connect_clicked(move |_| {
            let state = &this.edit.state;
            let id = state.add_custom_profile();
            this.sync_profile_names();
            this.show_profile(&id);
            state.save_config();
            state.apply_active();
        });

        let this = self.clone();
        self.profiles.rename.connect_clicked(move |_| this.rename());

        let this = self.clone();
        self.profiles.remove.connect_clicked(move |_| {
            let remove = this.clone();
            confirm(
                &this.window,
                "Remove Profile?",
                &format!("Permanently remove “{}”?", this.edited_name()),
                "Remove",
                move || remove.remove_edited(),
            );
        });
    }

    fn edited_name(&self) -> String {
        let state = &self.edit.state;
        state
            .config
            .borrow()
            .find(&state.editing_profile_id())
            .map(|profile| profile.name.clone())
            .unwrap_or_default()
    }

    fn rename(self: &Rc<Self>) {
        let id = self.edit.state.editing_profile_id();
        let entry = gtk::Entry::new();
        entry.set_text(&self.edited_name());
        entry.set_activates_default(true);
        set_margins(&entry, 12);
        let dialog = adw::AlertDialog::new(Some("Rename Profile"), None);
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("rename", "Rename");
        dialog.set_default_response(Some("rename"));
        dialog.set_extra_child(Some(&entry));
        let this = self.clone();
        dialog.connect_response(Some("rename"), move |_, _| {
            let state = &this.edit.state;
            let name = entry.text();
            let name = name.trim();
            if !name.is_empty() && state.rename_profile(&id, name) {
                state.save_config();
                this.sync_profile_names();
                this.reload();
            }
        });
        dialog.present(Some(&self.window));
    }

    fn remove_edited(&self) {
        let state = &self.edit.state;
        let was_active = state.active_profile_id();
        if !state.remove_profile(&state.editing_profile_id()) {
            return;
        }
        let active = state.active_profile_id();
        self.sync_profile_names();
        self.show_profile(&active);
        state.save_config();
        if active != was_active {
            state.apply_active();
        }
        self.toasts.add_toast(adw::Toast::new("Profile removed"));
    }

    fn restore_factory_defaults(self: &Rc<Self>) {
        let state = &self.edit.state;
        let id = state.editing_profile_id();
        let defaults = state
            .config
            .borrow()
            .find(&id)
            .map(Profile::factory_defaults);
        let Some(mut restored) = defaults else {
            return;
        };
        let Some(token) = state.begin_profile_operation(&id) else {
            return;
        };
        // Only the active profile drives hardware. Applying it first also
        // lowers PL1 below the daemon's factory-curve read limit.
        let request = (id == state.active_profile_id()).then(|| {
            ApplyRequest::from_profile(
                &restored,
                state.config.borrow().disable_high_power_fan_protection,
            )
        });
        let client = state.client.clone();
        let this = self.clone();
        worker::blocking(
            move || {
                let mut warnings = match request {
                    Some(request) => client.apply(request)?.warnings,
                    None => Vec::new(),
                };
                if let Some(ppd) = restored.ppd_profile.clone() {
                    match client.factory_fan_curves(vec![ppd.clone()]) {
                        Ok(curves) => match curves.get(&ppd) {
                            Some(curves) => {
                                restored.fan_curves = *curves;
                                restored.factory_fan_curves_loaded = true;
                            }
                            None => warnings.push(format!(
                                "firmware returned no factory fan curves for {ppd}"
                            )),
                        },
                        Err(error) => warnings.push(format!(
                            "firmware factory fan curves were unavailable; using bundled defaults: {error}"
                        )),
                    }
                }
                Ok::<_, DaemonError>((restored, warnings))
            },
            move |result| {
                let state = &this.edit.state;
                let (restored, warnings) = match result {
                    Ok(done) => done,
                    Err(error) => {
                        state.report_error(&format!("Could not restore factory defaults: {error}"));
                        return;
                    }
                };
                let editing = state.operation_is_current_editor(&token);
                if state.replace_profile_if_current(&token, restored) {
                    if editing {
                        this.reload();
                    }
                    state.save_config();
                    this.toasts
                        .add_toast(adw::Toast::new("Factory defaults restored"));
                }
                // A stale restore the daemon already finished is never
                // cancelled; either way converge to the current active profile.
                if state.active_profile_id() == token.id {
                    state.apply_active();
                }
                if !warnings.is_empty() {
                    state.report_error(&warnings.join(" · "));
                }
            },
        );
    }

    fn connect_power(self: &Rc<Self>) {
        let this = self.clone();
        self.power.ppd.connect_selected_notify(move |row| {
            if this.edit.loading.active() {
                return;
            }
            let selected = row
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|item| item.string().to_string())
                .filter(|choice| choice != NO_PPD);
            this.edit.apply(|profile| {
                if profile.ppd_profile == selected {
                    return;
                }
                profile.ppd_profile = selected;
                profile.factory_fan_curves_loaded = false;
                let ppd = profile.ppd_profile.as_deref();
                if !profile.apply_fan_curve {
                    profile.fan_curves = stock_fan_curves(ppd);
                }
                if !profile.apply_power_limits {
                    (profile.pl1_spl, profile.pl2_sppt, profile.fppt) = stock_ppt(ppd);
                }
            });
            this.reload();
        });

        let this = self.clone();
        self.power.enabled.connect_toggled(move |_| {
            this.power.sync_enabled();
            this.edit_power_limits();
        });
        for limit in self.power.limits() {
            let this = self.clone();
            limit.connect_value_changed(move |_| this.edit_power_limits());
        }
    }

    fn edit_power_limits(&self) {
        let power = &self.power;
        if self.edit.loading.active() {
            return;
        }
        self.edit.loading.run(|| power.order_limits());
        self.edit.apply(|profile| {
            profile.apply_power_limits = power.enabled.is_active();
            profile.pl1_spl = power.spl.value() as u32;
            profile.pl2_sppt = power.sppt.value() as u32;
            profile.fppt = power.fppt.value() as u32;
        });
        self.sync_protection();
    }

    fn connect_fans(self: &Rc<Self>) {
        // Direct mode runs the custom curve and is invalid without one, so
        // each switch takes the other along.
        let this = self.clone();
        self.fans.enabled.connect_toggled(move |toggle| {
            if !toggle.is_active() {
                this.fans.direct.set_active(false);
            }
            this.fans.sync_curves();
            this.edit
                .apply(|profile| profile.apply_fan_curve = toggle.is_active());
        });
        let this = self.clone();
        self.fans.unified.connect_toggled(move |toggle| {
            this.fans.sync_curves();
            this.edit
                .apply(|profile| profile.unified_fan_control = toggle.is_active());
        });
        let this = self.clone();
        self.fans.direct.connect_toggled(move |toggle| {
            if toggle.is_active() {
                this.fans.enabled.set_active(true);
            }
            this.fans.sync_direct();
            this.edit.apply(|profile| {
                profile.fan_control_mode = if toggle.is_active() {
                    FanControlMode::Direct
                } else {
                    FanControlMode::Firmware
                };
            });
        });
        self.connect_scale(&self.fans.hysteresis_up, |profile, value| {
            profile.fan_hysteresis_up = value;
        });
        self.connect_scale(&self.fans.hysteresis_down, |profile, value| {
            profile.fan_hysteresis_down = value;
        });
        self.connect_scale(&self.fans.temperature_average, |profile, value| {
            profile.fan_temperature_average_seconds = value;
        });
        for (index, editor) in self.fans.curves.iter().enumerate() {
            let edit = self.edit.clone();
            editor.set_changed(move |curve| {
                edit.apply(|profile| profile.fan_curves[index] = curve);
            });
        }
    }

    fn connect_scale(&self, scale: &gtk::Scale, set: fn(&mut Profile, u8)) {
        let edit = self.edit.clone();
        scale.connect_value_changed(move |scale| {
            edit.apply(|profile| set(profile, scale.value() as u8));
        });
    }

    fn connect_advanced(self: &Rc<Self>) {
        self.connect_scale(&self.advanced.cpu_temp_limit, |profile, value| {
            profile.cpu_temp_limit = value;
        });

        let this = self.clone();
        self.advanced.undervolt.connect_value_changed(move |scale| {
            let change = |profile: &mut Profile| profile.cpu_co = scale.value() as i32;
            if this.advanced.auto_apply.is_active() {
                this.edit.apply(change);
            } else {
                this.edit.save(change);
            }
        });
        let edit = self.edit.clone();
        self.advanced.auto_apply.connect_toggled(move |toggle| {
            edit.apply(|profile| profile.apply_undervolt = toggle.is_active());
        });
        let this = self.clone();
        self.advanced
            .apply_once
            .connect_clicked(move |_| this.apply_undervolt_once());

        let this = self.clone();
        self.advanced
            .disable_protection
            .connect_toggled(move |toggle| {
                if this.edit.loading.active() {
                    return;
                }
                if !toggle.is_active() {
                    this.set_protection_disabled(false);
                    return;
                }
                // Unchecked again until the dialog is confirmed.
                this.sync_protection();
                let disable = this.clone();
                confirm(
                    &this.window,
                    "Disable High-Power Fan Protection?",
                    "This allows fan curves below the protected 80°C / 80% and 90°C / 100% \
                     endpoints while PL1 is 80 W or above. This can increase thermal risk.",
                    "Disable Protection",
                    move || disable.set_protection_disabled(true),
                );
            });
    }

    fn set_protection_disabled(&self, disabled: bool) {
        let state = &self.edit.state;
        state.config.borrow_mut().disable_high_power_fan_protection = disabled;
        self.sync_protection();
        self.edit.schedule(Some(state.active_profile_id()));
    }

    fn apply_undervolt_once(self: &Rc<Self>) {
        let offset = self.advanced.undervolt.value() as i32;
        let client = self.edit.state.client.clone();
        self.advanced.apply_once.set_sensitive(false);
        let this = self.clone();
        worker::blocking(
            move || client.send(Command::ApplyUndervoltOnce { offset }),
            move |result| {
                let advanced = &this.advanced;
                advanced
                    .apply_once
                    .set_sensitive(advanced.undervolt.is_sensitive());
                if let Err(error) = result {
                    this.edit
                        .state
                        .report_error(&format!("Manual undervolt apply failed: {error}"));
                }
            },
        );
    }
}

struct ProfileBar {
    selector: gtk::DropDown,
    add: gtk::Button,
    rename: gtk::Button,
    remove: gtk::Button,
}

impl ProfileBar {
    fn new(in_gamescope: bool) -> (gtk::Box, Self) {
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let selector = gtk::DropDown::from_strings(&[]);
        selector.set_hexpand(true);
        if in_gamescope {
            bar.append(&gamescope_choice::dropdown_button(&selector, "Profile"));
        } else {
            bar.append(&selector);
        }
        let button = |label, description| {
            let button = gtk::Button::with_label(label);
            button.set_tooltip_text(Some(description));
            button.update_property(&[gtk::accessible::Property::Label(description)]);
            bar.append(&button);
            button
        };
        let add = button("Add", "Add profile");
        let rename = button("Rename", "Rename selected profile");
        let remove = button("Remove", "Remove selected profile");
        let view = Self {
            selector,
            add,
            rename,
            remove,
        };
        (bar, view)
    }
}

struct FanControls {
    curves: [CurveEditor; 2],
    curve_labels: [gtk::Label; 2],
    enabled: gtk::CheckButton,
    unified: gtk::CheckButton,
    direct: gtk::CheckButton,
    /// Everything that matters only in direct mode.
    direct_only: gtk::Box,
    hysteresis_up: gtk::Scale,
    hysteresis_down: gtk::Scale,
    temperature_average: gtk::Scale,
    status: gtk::Label,
}

impl FanControls {
    fn new() -> (gtk::Box, Self) {
        let page = padded_box(8);
        page.set_hexpand(true);
        let enabled = gtk::CheckButton::with_label("Apply custom fan curve");
        let unified = gtk::CheckButton::with_label("Unified fan control");
        unified.set_tooltip_text(Some(
            "Use the Fan 1 graph to control both fans with the same curve.",
        ));
        let direct = gtk::CheckButton::with_label("Direct EC control");
        direct.set_sensitive(false);
        direct.set_tooltip_text(Some("Handled by the privileged z13helperd system backend."));
        page.append(&enabled);
        page.append(&unified);
        page.append(&direct);

        let direct_only = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let warning = gtk::Label::new(Some(
            "Direct mode bypasses the firmware fan-curve algorithm. z13helperd returns control \
             to firmware on sensor or EC errors.",
        ));
        warning.add_css_class("warning");
        warning.set_wrap(true);
        warning.set_xalign(0.0);
        let tuning = adw::PreferencesGroup::builder()
            .title("Direct EC Hysteresis")
            .build();
        let hysteresis = (i32::from(MIN_FAN_HYSTERESIS), i32::from(MAX_FAN_HYSTERESIS));
        let average = (0, i32::from(MAX_FAN_TEMPERATURE_AVERAGE_SECONDS));
        let hysteresis_up = add_slider(&tuning, "Fan speed-up hysteresis", hysteresis, 12);
        let hysteresis_down = add_slider(&tuning, "Fan slow-down hysteresis", hysteresis, 12);
        let temperature_average =
            add_slider(&tuning, "Temperature averaging (seconds)", average, 12);
        direct_only.append(&warning);
        direct_only.append(&tuning);
        page.append(&direct_only);

        let dim_label = |text| {
            let label = gtk::Label::new(Some(text));
            label.add_css_class("dim-label");
            label.set_xalign(0.0);
            page.append(&label);
            label
        };
        let status = dim_label("Fan control: checking…");
        // A long daemon error must not widen the window.
        status.set_wrap(true);
        // `load` fills the curves before the window is shown.
        let [first, second] = stock_fan_curves(None);
        let first_label = dim_label("");
        let first = CurveEditor::new(first, "Fan 1 curve");
        page.append(first.widget());
        let second_label = dim_label("Fan 2 Curve — % vs °C");
        let second = CurveEditor::new(second, "Fan 2 curve");
        page.append(second.widget());

        let view = Self {
            curves: [first, second],
            curve_labels: [first_label, second_label],
            enabled,
            unified,
            direct,
            direct_only,
            hysteresis_up,
            hysteresis_down,
            temperature_average,
            status,
        };
        (page, view)
    }

    fn load(&self, profile: &Profile) {
        for (editor, curve) in self.curves.iter().zip(profile.fan_curves) {
            editor.set_curve(curve);
        }
        self.enabled.set_active(profile.apply_fan_curve);
        self.unified.set_active(profile.unified_fan_control);
        self.sync_curves();
        self.direct
            .set_active(profile.fan_control_mode == FanControlMode::Direct);
        self.hysteresis_up
            .set_value(f64::from(profile.fan_hysteresis_up));
        self.hysteresis_down
            .set_value(f64::from(profile.fan_hysteresis_down));
        self.temperature_average
            .set_value(f64::from(profile.fan_temperature_average_seconds));
        self.sync_direct();
    }

    fn sync_curves(&self) {
        let editable = self.enabled.is_active();
        let unified = self.unified.is_active();
        for editor in &self.curves {
            editor.set_muted(!editable);
            editor.set_editable(editable);
        }
        self.curve_labels[0].set_label(if unified {
            "Unified Fan Curve — % vs °C"
        } else {
            "Fan 1 Curve — % vs °C"
        });
        self.curve_labels[1].set_visible(!unified);
        self.curves[1].widget().set_visible(!unified);
    }

    fn sync_direct(&self) {
        self.direct_only.set_visible(self.direct.is_active());
        self.direct_only.set_sensitive(self.direct.is_sensitive());
    }
}

struct PowerControls {
    ppd: adw::ComboRow,
    spl: gtk::Scale,
    sppt: gtk::Scale,
    fppt: gtk::Scale,
    enabled: gtk::CheckButton,
    protection_warning: gtk::Label,
}

impl PowerControls {
    fn new(in_gamescope: bool) -> (gtk::Box, Self) {
        let page = padded_box(12);
        let ppd_group = adw::PreferencesGroup::builder()
            .title("Power Profile")
            .build();
        // Standard names until the daemon reports the available ones.
        let ppd = adw::ComboRow::builder()
            .title("PPD Profile")
            .model(&gtk::StringList::new(&[
                "power-saver",
                "balanced",
                "performance",
                NO_PPD,
            ]))
            .build();
        if in_gamescope {
            ppd_group.add(&gamescope_choice::combo_row(&ppd, "PPD Profile"));
        } else {
            ppd_group.add(&ppd);
        }
        page.append(&ppd_group);

        let limits = adw::PreferencesGroup::builder()
            .title("Power Limits")
            .build();
        let ppt = (MIN_PPT_WATTS, MAX_PPT_WATTS);
        let spl = add_slider(&limits, "SPL (CPU sustained)", ppt, 4);
        let sppt = add_slider(&limits, "sPPT (CPU long boost)", ppt, 4);
        let fppt = add_slider(
            &limits,
            "fPPT (CPU short boost)",
            (ppt.0, MAX_FPPT_WATTS),
            4,
        );
        let enabled = gtk::CheckButton::with_label("Apply power limits");
        limits.add(&enabled);
        page.append(&limits);

        let protection_warning = gtk::Label::new(Some(
            "At 80 W and above, the final points are protected at 80°C / at least 80% and 90°C / 100%.",
        ));
        protection_warning.add_css_class("warning");
        protection_warning.set_wrap(true);
        page.append(&protection_warning);

        let view = Self {
            ppd,
            spl,
            sppt,
            fppt,
            enabled,
            protection_warning,
        };
        (page, view)
    }

    fn limits(&self) -> [&gtk::Scale; 3] {
        [&self.spl, &self.sppt, &self.fppt]
    }

    fn load(&self, profile: &Profile) {
        self.select_ppd(profile.ppd_profile.as_deref());
        self.spl.set_value(f64::from(profile.pl1_spl));
        self.sppt.set_value(f64::from(profile.pl2_sppt));
        self.fppt.set_value(f64::from(profile.fppt));
        self.enabled.set_active(profile.apply_power_limits);
        self.sync_enabled();
    }

    /// A profile this system does not offer shows as the last row, disabled.
    fn select_ppd(&self, ppd: Option<&str>) {
        let choices = string_items(self.ppd.model());
        let index = choices
            .iter()
            .position(|choice| Some(choice.as_str()) == ppd)
            .unwrap_or(choices.len().saturating_sub(1));
        self.ppd.set_selected(index as u32);
    }

    fn sync_enabled(&self) {
        for limit in self.limits() {
            limit.set_sensitive(self.enabled.is_active());
        }
    }

    /// Keep SPL ≤ sPPT ≤ fPPT: a raised limit pushes the later ones up, and
    /// none can be dragged below an earlier one.
    fn order_limits(&self) {
        self.sppt.set_value(self.sppt.value().max(self.spl.value()));
        self.fppt
            .set_value(self.fppt.value().max(self.sppt.value()));
    }
}

struct AdvancedControls {
    undervolt: gtk::Scale,
    auto_apply: gtk::CheckButton,
    apply_once: gtk::Button,
    unavailable_note: gtk::Label,
    cpu_temp_limit: gtk::Scale,
    disable_protection: gtk::CheckButton,
}

impl AdvancedControls {
    fn new() -> (gtk::Box, Self) {
        let page = padded_box(6);
        let undervolt = value_scale(MIN_UNDERVOLT, MAX_UNDERVOLT);
        undervolt.add_css_class("undervolt-scale");
        page.append(
            &adw::PreferencesGroup::builder()
                .title("CPU Undervolt (Curve Optimizer)")
                .build(),
        );
        page.append(&undervolt);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_margin_start(12);
        actions.set_margin_end(12);
        actions.set_homogeneous(true);
        let apply_once = gtk::Button::with_label("Apply");
        apply_once.set_halign(gtk::Align::Start);
        apply_once.set_tooltip_text(Some(
            "Test this Curve Optimizer offset once without enabling Auto Apply.",
        ));
        apply_once.update_property(&[gtk::accessible::Property::Label("Apply undervolt once")]);
        let auto_apply = gtk::CheckButton::with_label("Auto Apply");
        auto_apply.set_halign(gtk::Align::End);
        actions.append(&apply_once);
        actions.append(&auto_apply);
        page.append(&actions);

        let unavailable_note = gtk::Label::new(Some("Disabled because ryzen_smu is not loaded."));
        unavailable_note.set_wrap(true);
        unavailable_note.set_xalign(0.0);
        page.append(&unavailable_note);

        let cpu_temp_limit = value_scale(
            i32::from(MIN_CPU_TEMP_LIMIT_C),
            i32::from(MAX_CPU_TEMP_LIMIT_C),
        );
        cpu_temp_limit.add_css_class("undervolt-scale");
        page.append(
            &adw::PreferencesGroup::builder()
                .title("APU Temperature Limit")
                .build(),
        );
        page.append(&cpu_temp_limit);

        let protection = adw::PreferencesGroup::builder()
            .title("High-Power Fan Protection")
            .description(
                "At 80 W and above, the fan is locked at higher speeds at 80°C or above. \
                 Disabling this removes that safety constraint.",
            )
            .build();
        let disable_protection = gtk::CheckButton::with_label("Disable high-power fan protection");
        protection.add(&disable_protection);
        page.append(&protection);

        let view = Self {
            undervolt,
            auto_apply,
            apply_once,
            unavailable_note,
            cpu_temp_limit,
            disable_protection,
        };
        view.set_available(None);
        (page, view)
    }

    fn load(&self, profile: &Profile) {
        self.undervolt.set_value(f64::from(profile.cpu_co));
        self.auto_apply.set_active(profile.apply_undervolt);
        self.cpu_temp_limit
            .set_value(f64::from(profile.cpu_temp_limit));
    }

    /// `None` means the daemon is unreachable, so ryzen_smu is not blamed.
    fn set_available(&self, available: Option<bool>) {
        let enabled = available == Some(true);
        // Unchanged since the last status: a running one-time apply keeps its
        // button disabled.
        if self.undervolt.is_sensitive() != enabled {
            self.apply_once.set_sensitive(enabled);
        }
        self.undervolt.set_sensitive(enabled);
        self.auto_apply.set_sensitive(enabled);
        self.cpu_temp_limit.set_sensitive(enabled);
        self.unavailable_note.set_visible(available == Some(false));
    }
}

/// Labelled slider row over an inclusive range; `load` sets the value.
fn add_slider(
    group: &adw::PreferencesGroup,
    title: &str,
    (min, max): (i32, i32),
    margin: i32,
) -> gtk::Scale {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 6);
    row.set_margin_start(margin);
    row.set_margin_end(margin);
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    let scale = value_scale(min, max);
    row.append(&label);
    row.append(&scale);
    group.add(&row);
    scale
}

fn vertical_scroller(child: &gtk::Box) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .child(child)
        .build()
}

fn string_items(model: Option<gio::ListModel>) -> Vec<String> {
    model
        .and_downcast::<gtk::StringList>()
        .map(|model| {
            (0..model.n_items())
                .filter_map(|index| model.string(index))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn fan_status_label(status: &WireStatus) -> String {
    let [first, second] = status.telemetry.fan_rpms;
    if !status.capabilities.direct_fans {
        "Direct EC control is unavailable".into()
    } else if status.fan_control_mode == FanControlMode::Direct {
        let [left, right] = status
            .direct_fan_duties
            .map(|duty| pwm_to_percent(i32::from(duty)));
        format!("Direct EC PWM: {left}% / {right}% · RPM {first} / {second}")
    } else {
        format!("Firmware fan control · RPM {first} / {second}")
    }
}

/// Whether the daemon locks the hardware copy's final two points for this
/// profile; the same predicate as `apply_request`. A request that leaves PPT
/// untouched is decided from the live PL1, which the editor cannot see.
fn high_power_protection(profile: &Profile, disabled: bool) -> bool {
    ApplyRequest::from_profile(profile, disabled)
        .effective_pl1()
        .is_some_and(|pl1| fan_protection_required(pl1, disabled))
}

#[cfg(test)]
mod tests {
    use super::high_power_protection;
    use z13helper_core::Profile;

    #[test]
    fn editor_lock_and_warning_follow_the_daemon_predicate() {
        let mut profile = Profile::builtin("turbo", "Turbo");
        profile.pl1_spl = 85;
        // Unapplied slider values never reach hardware: stock PPT stays below 80 W.
        assert!(!high_power_protection(&profile, false));
        profile.apply_power_limits = true;
        assert!(high_power_protection(&profile, false));
        assert!(!high_power_protection(&profile, true));
        profile.apply_power_limits = false;
        profile.ppd_profile = None;
        assert!(!high_power_protection(&profile, false));
    }
}
