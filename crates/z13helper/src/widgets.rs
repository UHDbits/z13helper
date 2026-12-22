//! Small widget helpers shared by the windows.

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;

/// Vertical box with the standard 12 px outer margins.
pub fn padded_box(spacing: i32) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, spacing);
    set_margins(&content, 12);
    content
}

pub fn set_margins(widget: &impl IsA<gtk::Widget>, margin: i32) {
    widget.set_margin_top(margin);
    widget.set_margin_bottom(margin);
    widget.set_margin_start(margin);
    widget.set_margin_end(margin);
}

/// Full-width slider over whole numbers, with its value on the right.
pub fn value_scale(min: i32, max: i32) -> gtk::Scale {
    let scale = gtk::Scale::with_range(
        gtk::Orientation::Horizontal,
        f64::from(min),
        f64::from(max),
        1.0,
    );
    scale.set_draw_value(true);
    scale.set_value_pos(gtk::PositionType::Right);
    scale.set_digits(0);
    scale.set_hexpand(true);
    scale
}

pub fn on_escape(window: &impl IsA<gtk::Widget>, action: impl Fn() + 'static) {
    let key = gtk::EventControllerKey::new();
    key.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            action();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(key);
}

/// Ask before an action that discards settings or lifts a safety limit.
pub fn confirm(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    body: &str,
    action: &str,
    confirmed: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("confirm", action);
    dialog.set_close_response("cancel");
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.connect_response(Some("confirm"), move |_, _| confirmed());
    dialog.present(Some(parent));
}
