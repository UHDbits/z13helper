use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::AdwDialogExt;
use z13helper_client::{Client, DaemonError};
use z13helper_core::{ApplyRequest, Command, Config, ControllerAction, WireStatus};

use crate::controller::ControllerCapture;
use crate::css;
use crate::fans_window::FansWindow;
use crate::gamescope::Gamescope;
use crate::profile_coordinator::{ApplyToken, ProfileCoordinator, ProfileOperationToken};
use crate::{main_window, power, subscribe, worker};

type ControllerActivation = (glib::WeakRef<gtk4::Widget>, Rc<dyn Fn()>);
type ActiveProfileListener = Rc<dyn Fn(&AppState)>;
type StatusListener = Rc<dyn Fn(&Result<WireStatus, DaemonError>)>;

const SELECTION_SETTLE: Duration = Duration::from_millis(300);

/// UI-owned state. The client is cloneable; every daemon call is moved to a
/// worker thread by the individual views.
pub struct AppState {
    pub app: adw::Application,
    pub config: RefCell<Config>,
    pub config_path: PathBuf,
    /// Runtime-only profile identity/revision state. Never serialized.
    pub coordinator: RefCell<ProfileCoordinator>,
    config_writable: Cell<bool>,
    pub client: Client,
    pub on_battery: Cell<bool>,
    pub main_window: RefCell<Option<adw::ApplicationWindow>>,
    /// Built when first opened, then kept.
    pub fans_window: OnceCell<Rc<FansWindow>>,
    main_window_visible: Cell<bool>,
    fans_window_visible: Cell<bool>,
    /// Views fed from daemon state, every second while a window shows it.
    status_listeners: RefCell<Vec<StatusListener>>,
    status_timer: Cell<Option<glib::SourceId>>,
    /// Runs while a newly selected profile waits to be applied.
    selection_timer: Cell<Option<glib::SourceId>>,
    reading_status: Cell<bool>,
    last_status: RefCell<Option<Result<WireStatus, DaemonError>>>,
    pub gamescope: Option<Rc<Gamescope>>,
    controller_capture: Option<ControllerCapture>,
    controller_activations: RefCell<Vec<ControllerActivation>>,
    /// Refreshes views that show the active profile without a daemon round-trip.
    active_profile_listener: RefCell<Option<ActiveProfileListener>>,
    pub persistent_banner: RefCell<Option<adw::Banner>>,
    main_toasts: OnceCell<adw::ToastOverlay>,
    fans_toasts: OnceCell<adw::ToastOverlay>,
    pending_persistent_error: RefCell<Option<String>>,
    pending_toast: RefCell<Option<String>>,
}

impl AppState {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let gamescope = Gamescope::connect();
        if let Some(gamescope) = gamescope.as_ref() {
            css::install_gamescope_scale(gamescope.scale());
        }
        let config_path = Config::default_path();
        let client = Client::new();
        let controller_capture = gamescope
            .as_ref()
            .map(|_| ControllerCapture::start(client.clone()));
        let (config, pending_error, config_writable) = match Config::load_or_default(&config_path) {
            Ok(config) => (config, None, true),
            Err(error) => {
                tracing::error!(%error, "could not load config; using in-memory defaults");
                (
                    Config::default(),
                    Some(format!(
                        "Configuration was preserved and locked because it could not be loaded: {error}"
                    )),
                    false,
                )
            }
        };
        let profile_ids = config.profiles.iter().map(|profile| profile.id.clone());
        let coordinator = ProfileCoordinator::new(config.active_profile.clone(), profile_ids);
        Rc::new(Self {
            app: app.clone(),
            config: RefCell::new(config),
            config_path,
            coordinator: RefCell::new(coordinator),
            config_writable: Cell::new(config_writable),
            client,
            on_battery: Cell::new(false),
            main_window: RefCell::new(None),
            fans_window: OnceCell::new(),
            main_window_visible: Cell::new(false),
            fans_window_visible: Cell::new(false),
            status_listeners: RefCell::new(Vec::new()),
            status_timer: Cell::new(None),
            selection_timer: Cell::new(None),
            reading_status: Cell::new(false),
            last_status: RefCell::new(None),
            gamescope,
            controller_capture,
            controller_activations: RefCell::new(Vec::new()),
            active_profile_listener: RefCell::new(None),
            persistent_banner: RefCell::new(None),
            main_toasts: OnceCell::new(),
            fans_toasts: OnceCell::new(),
            pending_persistent_error: RefCell::new(pending_error),
            pending_toast: RefCell::new(None),
        })
    }

    pub fn active_profile_id(&self) -> String {
        self.coordinator.borrow().active_id().to_owned()
    }

    pub fn editing_profile_id(&self) -> String {
        self.coordinator.borrow().editing_id().to_owned()
    }

    pub fn activate_profile(&self, id: &str) -> bool {
        if self.config.borrow().find(id).is_none() {
            return false;
        }
        let changed = self.coordinator.borrow_mut().activate(id);
        if changed {
            self.config.borrow_mut().active_profile = id.into();
            self.notify_active_profile();
        }
        changed
    }

    pub fn set_active_profile_listener(&self, listener: ActiveProfileListener) {
        *self.active_profile_listener.borrow_mut() = Some(listener);
    }

    fn notify_active_profile(&self) {
        let listener = self.active_profile_listener.borrow().clone();
        if let Some(listener) = listener {
            listener(self);
        }
    }

    pub fn select_editing_profile(&self, id: &str) -> bool {
        if self.config.borrow().find(id).is_none() {
            return false;
        }
        self.coordinator.borrow_mut().select_editing(id)
    }

    /// Mutate one named profile and advance only that profile's runtime
    /// revision. All callers run on GTK's main thread.
    pub fn edit_profile<T>(
        &self,
        id: &str,
        edit: impl FnOnce(&mut z13helper_core::Profile) -> T,
    ) -> Option<T> {
        let result = self.config.borrow_mut().find_mut(id).map(edit);
        if result.is_some() {
            self.coordinator.borrow_mut().mark_profile_changed(id);
        }
        result
    }

    pub fn add_custom_profile(&self) -> String {
        let id = self.config.borrow_mut().add_custom().id.clone();
        let mut coordinator = self.coordinator.borrow_mut();
        coordinator.add_profile(&id);
        coordinator.activate(&id);
        coordinator.select_editing(&id);
        id
    }

    pub fn rename_profile(&self, id: &str, name: &str) -> bool {
        let renamed = self.config.borrow_mut().rename(id, name);
        if renamed {
            self.coordinator.borrow_mut().mark_profile_changed(id);
        }
        renamed
    }

    pub fn remove_profile(&self, id: &str) -> bool {
        let old_active = self.active_profile_id();
        let old_editing = self.editing_profile_id();
        if !self.config.borrow_mut().remove(id) {
            return false;
        }
        let config = self.config.borrow();
        let fallback_editing = if old_editing == id {
            config.active_profile.clone()
        } else {
            old_editing
        };
        let active = config.active_profile.clone();
        drop(config);
        self.coordinator
            .borrow_mut()
            .remove_profile(id, &active, &fallback_editing);
        debug_assert_eq!(old_active == id, self.active_profile_id() != old_active);
        if old_active == id {
            self.notify_active_profile();
        }
        true
    }

    pub fn begin_profile_operation(&self, id: &str) -> Option<ProfileOperationToken> {
        self.coordinator.borrow_mut().begin_operation(id)
    }

    pub fn operation_is_current(&self, token: &ProfileOperationToken) -> bool {
        self.coordinator.borrow().is_current_operation(token)
    }

    pub fn operation_is_current_editor(&self, token: &ProfileOperationToken) -> bool {
        self.coordinator.borrow().is_current_editor(token)
    }

    pub fn replace_profile_if_current(
        &self,
        token: &ProfileOperationToken,
        replacement: z13helper_core::Profile,
    ) -> bool {
        if !self.operation_is_current(token) {
            return false;
        }
        let replaced = self
            .config
            .borrow_mut()
            .find_mut(&token.id)
            .map(|profile| *profile = replacement)
            .is_some();
        if replaced {
            self.coordinator
                .borrow_mut()
                .mark_profile_changed(&token.id);
        }
        replaced
    }

    pub fn save_config(self: &Rc<Self>) {
        if !self.config_writable.get() {
            self.report_persistent_error(
                "Configuration changes cannot be saved until the unsupported file is moved away",
            );
            return;
        }
        let config = self.config.borrow().clone();
        let path = self.config_path.clone();
        let feedback = self.clone();
        worker::blocking(
            move || config.save(&path),
            move |result| {
                if let Err(error) = result {
                    feedback.report_error(&format!("Could not save config: {error}"));
                }
            },
        );
    }

    pub fn apply_panel_overdrive_policy(self: &Rc<Self>) {
        let enabled = self
            .config
            .borrow()
            .panel_overdrive_enabled(self.on_battery.get());
        let client = self.client.clone();
        let feedback = self.clone();
        worker::blocking(
            move || client.send(Command::SetPanelOverdrive { enabled }),
            move |result| {
                if let Err(error) = result {
                    feedback.report_error(&format!("Panel overdrive failed: {error}"));
                }
            },
        );
    }

    fn seed_factory_fan_curves(self: &Rc<Self>) {
        let targets: Vec<(ProfileOperationToken, String, String)> = self
            .config
            .borrow()
            .profiles
            .iter()
            .filter(|profile| {
                profile.builtin && !profile.factory_fan_curves_loaded && !profile.apply_fan_curve
            })
            .filter_map(|profile| {
                let ppd = profile.ppd_profile.clone()?;
                let token = self.begin_profile_operation(&profile.id)?;
                Some((token, profile.id.clone(), ppd))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let mut ppd_profiles: Vec<String> = targets.iter().map(|(_, _, ppd)| ppd.clone()).collect();
        ppd_profiles.sort();
        ppd_profiles.dedup();
        let client = self.client.clone();
        let done = self.clone();
        worker::blocking(
            move || client.factory_fan_curves(ppd_profiles),
            move |result| match result {
                Ok(curves) => {
                    let mut changed = false;
                    let mut changed_active = false;
                    for (token, id, ppd) in &targets {
                        if !done.operation_is_current(token) {
                            if done.active_profile_id() == *id {
                                changed_active = true;
                            }
                            continue;
                        }
                        let Some(curve) = curves.get(ppd) else {
                            continue;
                        };
                        let committed = done.edit_profile(id, |profile| {
                            if profile.builtin
                                && !profile.apply_fan_curve
                                && profile.ppd_profile.as_deref() == Some(ppd.as_str())
                            {
                                profile.fan_curves = *curve;
                                profile.factory_fan_curves_loaded = true;
                                true
                            } else {
                                false
                            }
                        });
                        if committed == Some(true) {
                            changed = true;
                            changed_active |= done.active_profile_id() == *id;
                            if let Some(fans) = done.fans_window.get()
                                && done.editing_profile_id() == *id
                            {
                                fans.reload();
                            }
                        }
                        if !done.operation_is_current(token) && done.active_profile_id() == *id {
                            // A stale read may have completed after an edit;
                            // converge hardware to the newest active intent.
                            changed_active = true;
                        }
                    }
                    if changed {
                        done.save_config();
                    }
                    if changed_active {
                        done.apply_active();
                    }
                }
                Err(error) => done.report_error(&format!(
                    "Could not read firmware factory fan curves; using bundled defaults: {error}"
                )),
            },
        );
    }

    /// Apply the active profile once the selection has settled, so clicking
    /// past a profile does not run it.
    pub fn apply_active_soon(self: &Rc<Self>) {
        let state = self.clone();
        let timer = glib::timeout_add_local_once(SELECTION_SETTLE, move || {
            state.selection_timer.take();
            state.apply_active();
        });
        if let Some(superseded) = self.selection_timer.replace(Some(timer)) {
            superseded.remove();
        }
    }

    /// Apply the active profile. Requests are serialized and the latest one is
    /// queued while an apply is in flight.
    pub fn apply_active(self: &Rc<Self>) {
        let active_id = self.active_profile_id();
        if self.config.borrow().find(&active_id).is_none() {
            return;
        }
        let request = self
            .coordinator
            .borrow_mut()
            .request_apply(self.on_battery.get());
        let Some(token) = request else {
            return;
        };
        self.start_apply(token);
    }

    /// Re-send the active profile when the daemon reports another one, as
    /// after a restart without its state file. Call only once the power
    /// source is confirmed: a completed apply is remembered for that source.
    pub fn reapply_if_daemon_differs(self: &Rc<Self>) {
        let client = self.client.clone();
        let state = self.clone();
        worker::blocking(
            move || client.get_state(),
            move |result| {
                let Ok(status) = result else {
                    return;
                };
                let active_id = state.active_profile_id();
                let expected = {
                    let config = state.config.borrow();
                    let Some(profile) = config.find(&active_id) else {
                        return;
                    };
                    ApplyRequest::from_profile(profile, config.disable_high_power_fan_protection)
                };
                // Compare the whole request: every customized profile shares
                // the `custom` label.
                if ApplyRequest::from_status(&status) != expected {
                    tracing::info!(
                        daemon = ?status.profile,
                        expected = expected.profile_label(),
                        "daemon is not running the active profile; reapplying"
                    );
                    state.apply_active();
                } else {
                    state.coordinator.borrow_mut().record_applied(&active_id);
                }
            },
        );
    }

    fn start_apply(self: &Rc<Self>, token: ApplyToken) {
        // This apply already carries the newest selection.
        if let Some(timer) = self.selection_timer.take() {
            timer.remove();
        }
        let profile = self.config.borrow().find(&token.id).cloned();
        let disable_high_power = self.config.borrow().disable_high_power_fan_protection;
        let client = self.client.clone();
        let done = self.clone();
        let worker_token = token.clone();
        worker::blocking(
            move || {
                profile.map(|profile| {
                    client.apply(ApplyRequest::from_profile(&profile, disable_high_power))
                })
            },
            move |result| {
                let on_battery = done.on_battery.get();
                let completion = done
                    .coordinator
                    .borrow_mut()
                    .complete_apply(&worker_token, on_battery);
                match result {
                    Some(Ok(response)) => {
                        done.coordinator
                            .borrow_mut()
                            .record_applied(&worker_token.id);
                        if completion.current {
                            done.config
                                .borrow_mut()
                                .set_active_for_power_source(&worker_token.id, on_battery);
                            done.save_config();
                        }
                        if !response.warnings.is_empty() {
                            done.report_error(&response.warnings.join(" · "));
                        }
                    }
                    Some(Err(error)) => {
                        done.report_error(&error.to_string());
                        done.revert_failed_apply(&worker_token, &error);
                    }
                    None => {}
                }
                if let Some(next) = completion.next {
                    done.start_apply(next);
                }
            },
        );
    }

    /// A refused apply leaves the daemon on the profile it was running, so
    /// show that profile as active instead of the one that failed. Skipped
    /// when the outcome is unknown and the apply may still have landed.
    fn revert_failed_apply(self: &Rc<Self>, token: &ApplyToken, error: &DaemonError) {
        if matches!(
            error,
            DaemonError::Timeout | DaemonError::OutcomeUnknown { .. }
        ) {
            return;
        }
        let Some(applied) = self.coordinator.borrow_mut().revert_failed_apply(token) else {
            return;
        };
        tracing::info!(failed = %token.id, %applied, "apply failed; returning to running profile");
        self.config.borrow_mut().active_profile = applied;
        self.save_config();
        self.notify_active_profile();
    }

    pub fn report_error(&self, message: &str) {
        tracing::error!(%message, "z13helper error");
        if let Some(overlay) = self.visible_toast_overlay() {
            overlay.add_toast(adw::Toast::new(message));
        } else {
            *self.pending_toast.borrow_mut() = Some(message.into());
        }
    }

    pub fn report_persistent_error(&self, message: &str) {
        if let Some(banner) = self.persistent_banner.borrow().as_ref() {
            banner.set_title(message);
            banner.set_revealed(true);
        } else {
            *self.pending_persistent_error.borrow_mut() = Some(message.into());
        }
    }

    pub fn set_main_toasts(&self, overlay: &adw::ToastOverlay) {
        let _ = self.main_toasts.set(overlay.clone());
    }

    pub fn set_fans_toasts(&self, overlay: &adw::ToastOverlay) {
        let _ = self.fans_toasts.set(overlay.clone());
    }

    fn visible_toast_overlay(&self) -> Option<&adw::ToastOverlay> {
        if self.fans_window_shows() {
            self.fans_toasts.get()
        } else if self.main_window_visible.get() {
            self.main_toasts.get()
        } else {
            None
        }
    }

    fn flush_pending_toast(&self) {
        if let Some(overlay) = self.visible_toast_overlay()
            && let Some(message) = self.pending_toast.borrow_mut().take()
        {
            overlay.add_toast(adw::Toast::new(&message));
        }
    }

    pub fn activate(self: &Rc<Self>, show: bool) {
        if self.main_window.borrow().is_some() {
            if show {
                self.show_window();
            }
            return;
        }
        let window = main_window::build(self);
        if let Some(message) = self.pending_persistent_error.borrow_mut().take() {
            self.report_persistent_error(&message);
        }
        *self.main_window.borrow_mut() = Some(window.clone());
        // Fill the views once even when starting hidden.
        self.refresh_status();
        subscribe::start(self, power::start(self));
        self.set_main_window_visible(show);
        if let Some(gamescope) = self.gamescope.as_ref() {
            gamescope.prepare_main(&window, show);
        } else if show {
            present_from_hardware_button(&window);
        } else {
            window.set_visible(false);
        }
        self.seed_factory_fan_curves();
        self.flush_pending_toast();
    }

    pub fn show_window(self: &Rc<Self>) {
        let Some(window) = self.main_window.borrow().clone() else {
            return;
        };
        self.set_main_window_visible(true);
        if let Some(gamescope) = self.gamescope.as_ref() {
            gamescope.show();
        } else {
            present_from_hardware_button(&window);
        }
        self.flush_pending_toast();
    }

    pub fn hide_window(self: &Rc<Self>) {
        let Some(window) = self.main_window.borrow().clone() else {
            return;
        };
        self.set_main_window_visible(false);
        if let Some(gamescope) = self.gamescope.as_ref() {
            // The overlay stays mapped while hidden; drop an open inline picker.
            if let Some(stack) = find_named_descendant(&window, "gamescope-main-pages")
                .and_then(|widget| widget.downcast::<gtk4::Stack>().ok())
            {
                stack.set_visible_child_name("main");
            }
            gamescope.hide();
        } else {
            window.set_visible(false);
        }
    }

    pub fn toggle_window(self: &Rc<Self>) {
        if self.main_window_visible.get() {
            self.hide_window();
        } else {
            self.show_window();
        }
    }

    fn set_main_window_visible(self: &Rc<Self>, visible: bool) {
        self.main_window_visible.set(visible);
        if let Some(capture) = self.controller_capture.as_ref() {
            capture.set_enabled(visible);
        }
        self.sync_status_timer();
    }

    pub fn set_fans_window_visible(self: &Rc<Self>, visible: bool) {
        self.fans_window_visible.set(visible);
        self.sync_status_timer();
    }

    /// Under gamescope, Fans + Power is hidden together with the main window.
    fn fans_window_shows(&self) -> bool {
        self.fans_window_visible.get()
            && (self.gamescope.is_none() || self.main_window_visible.get())
    }

    /// Call `listener` with the latest known state, then with every new one.
    pub fn add_status_listener(
        &self,
        listener: impl Fn(&Result<WireStatus, DaemonError>) + 'static,
    ) {
        if let Some(status) = self.last_status.borrow().as_ref() {
            listener(status);
        }
        self.status_listeners.borrow_mut().push(Rc::new(listener));
    }

    /// Poll daemon state only while a window shows it.
    fn sync_status_timer(self: &Rc<Self>) {
        if let Some(timer) = self.status_timer.take() {
            timer.remove();
        }
        if !self.main_window_visible.get() && !self.fans_window_shows() {
            return;
        }
        self.refresh_status();
        let state = self.clone();
        let timer = glib::timeout_add_seconds_local(1, move || {
            state.refresh_status();
            glib::ControlFlow::Continue
        });
        self.status_timer.set(Some(timer));
    }

    fn refresh_status(self: &Rc<Self>) {
        if self.reading_status.replace(true) {
            return;
        }
        let client = self.client.clone();
        let state = self.clone();
        worker::blocking(
            move || client.get_state(),
            move |status| {
                state.reading_status.set(false);
                let listeners = state.status_listeners.borrow().clone();
                for listener in listeners {
                    listener(&status);
                }
                state.last_status.replace(Some(status));
            },
        );
    }

    pub fn register_controller_activation(
        &self,
        widget: &impl IsA<gtk4::Widget>,
        activate: impl Fn() + 'static,
    ) {
        self.controller_activations
            .borrow_mut()
            .push((widget.as_ref().downgrade(), Rc::new(activate)));
    }

    /// Handle normalized daemon controller input on the GTK main thread.
    pub fn handle_controller_action(self: &Rc<Self>, action: ControllerAction) {
        if !self.main_window_visible.get() {
            return;
        }
        let Some(gamescope) = self.gamescope.as_ref() else {
            return;
        };
        let Some(window) = gamescope.current_window() else {
            return;
        };
        window.set_focus_visible(true);
        match action {
            ControllerAction::Up => focus_direction(&window, gtk4::DirectionType::Up),
            ControllerAction::Down => focus_direction(&window, gtk4::DirectionType::Down),
            ControllerAction::Left => focus_direction(&window, gtk4::DirectionType::Left),
            ControllerAction::Right => focus_direction(&window, gtk4::DirectionType::Right),
            ControllerAction::Accept => match window_focus(&window) {
                None => {
                    window.child_focus(gtk4::DirectionType::TabForward);
                }
                Some(focused) => {
                    if !self.activate_controller_override(&focused) {
                        focused.activate();
                    }
                }
            },
            ControllerAction::Back => self.controller_back(&window),
        }
    }

    fn activate_controller_override(&self, focused: &gtk4::Widget) -> bool {
        let mut activations = self.controller_activations.borrow_mut();
        activations.retain(|(widget, _)| widget.upgrade().is_some());
        let activation = activations.iter().find_map(|(widget, activate)| {
            widget
                .upgrade()
                .filter(|widget| widget == focused)
                .map(|_| activate.clone())
        });
        drop(activations);
        if let Some(activate) = activation {
            activate();
            true
        } else {
            false
        }
    }

    fn controller_back(self: &Rc<Self>, window: &gtk4::Window) {
        if let Some(dialog) = window_focus(window).and_then(|focused| {
            focused
                .ancestor(adw::Dialog::static_type())
                .and_then(|ancestor| ancestor.downcast::<adw::Dialog>().ok())
        }) {
            dialog.close();
            return;
        }

        let is_main = self
            .main_window
            .borrow()
            .as_ref()
            .is_some_and(|main| main.upcast_ref::<gtk4::Window>() == window);
        if !is_main {
            window.close();
            return;
        }

        if let Some(stack) = find_named_descendant(window, "gamescope-main-pages")
            .and_then(|widget| widget.downcast::<gtk4::Stack>().ok())
            && stack.visible_child_name().as_deref() != Some("main")
        {
            stack.set_visible_child_name("main");
            return;
        }
        self.hide_window();
    }

    pub fn present_auxiliary(&self, window: &impl IsA<gtk4::Window>) {
        if let Some(gamescope) = self.gamescope.as_ref() {
            gamescope.present_auxiliary(window);
        } else {
            window.present();
        }
        self.flush_pending_toast();
    }

    pub fn present_existing_auxiliary(&self, window: &gtk4::Window) {
        if let Some(gamescope) = self.gamescope.as_ref() {
            gamescope.show_auxiliary(window);
        } else {
            window.present();
        }
        self.flush_pending_toast();
    }

    pub fn hide_auxiliary(&self, window: &gtk4::Window) {
        if let Some(gamescope) = self.gamescope.as_ref() {
            gamescope.hide_auxiliary(window);
        } else {
            window.set_visible(false);
        }
    }
}

fn focus_direction(window: &gtk4::Window, direction: gtk4::DirectionType) {
    if window_focus(window).is_none() {
        window.child_focus(gtk4::DirectionType::TabForward);
    } else {
        window.child_focus(direction);
    }
}

fn window_focus(window: &gtk4::Window) -> Option<gtk4::Widget> {
    gtk4::prelude::GtkWindowExt::focus(window)
}

fn find_named_descendant(root: &impl IsA<gtk4::Widget>, name: &str) -> Option<gtk4::Widget> {
    let root = root.as_ref();
    if root.widget_name() == name {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = find_named_descendant(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn present_from_hardware_button(window: &adw::ApplicationWindow) {
    window.present();

    // The surface may not be mapped until the next main-loop iteration. Once
    // it exists, repeat the explicit toplevel focus request so an opened
    // window is raised instead of remaining underneath another application.
    let window = window.downgrade();
    glib::idle_add_local_once(move || {
        let Some(window) = window.upgrade() else {
            return;
        };
        let Some(surface) = window.surface() else {
            return;
        };
        let Ok(toplevel) = surface.downcast::<gdk4::Toplevel>() else {
            return;
        };
        toplevel.focus(gdk4::CURRENT_TIME);
    });
}
