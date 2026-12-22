//! Replacements for dropdowns under gamescope, which does not show their
//! popovers. The dropdown stays the model; these mirror and change it.

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;

/// Every choice as a button, `columns` to a row.
pub fn grid(selection: &gtk::DropDown, labels: &[&str], columns: usize) -> gtk::Grid {
    let grid = gtk::Grid::builder()
        .column_spacing(4)
        .row_spacing(4)
        .column_homogeneous(true)
        .build();
    grid.add_css_class("gamescope-choice-grid");
    let mut buttons = Vec::<gtk::ToggleButton>::new();
    for (index, label) in labels.iter().enumerate() {
        let button = gtk::ToggleButton::with_label(label);
        button.add_css_class("gamescope-choice");
        button.set_group(buttons.first());
        button.set_active(selection.selected() == index as u32);
        let selection = selection.clone();
        button.connect_toggled(move |button| {
            if button.is_active() {
                selection.set_selected(index as u32);
            }
        });
        grid.attach(
            &button,
            (index % columns) as i32,
            (index / columns) as i32,
            1,
            1,
        );
        buttons.push(button);
    }
    selection.connect_selected_notify(move |selection| {
        for (index, button) in buttons.iter().enumerate() {
            button.set_active(selection.selected() == index as u32);
        }
    });
    grid
}

/// Button showing the current choice; activating it opens a list of them.
pub fn dropdown_button(dropdown: &gtk::DropDown, title: &'static str) -> gtk::Button {
    let button = gtk::Button::new();
    button.set_hexpand(true);
    let label = {
        let button = button.clone();
        move |dropdown: &gtk::DropDown| {
            button.set_label(&format!(
                "{title}: {}",
                item_label(dropdown.selected_item())
            ));
        }
    };
    label(dropdown);
    dropdown.connect_selected_notify(label.clone());
    dropdown.connect_model_notify(label);
    let dropdown = dropdown.clone();
    button.connect_clicked(move |button| {
        let target = dropdown.clone();
        choose(
            button,
            title,
            dropdown.model(),
            dropdown.selected(),
            move |index| target.set_selected(index),
        );
    });
    button
}

/// The same for a combo row, as a row of its own.
pub fn combo_row(combo: &adw::ComboRow, title: &'static str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).build();
    let button = gtk::Button::new();
    let label = {
        let button = button.clone();
        move |combo: &adw::ComboRow| button.set_label(&item_label(combo.selected_item()))
    };
    label(combo);
    combo.connect_selected_notify(label.clone());
    combo.connect_model_notify(label);
    row.add_suffix(&button);
    row.set_activatable_widget(Some(&button));
    combo
        .bind_property("sensitive", &row, "sensitive")
        .sync_create()
        .build();
    let combo = combo.clone();
    button.connect_clicked(move |button| {
        let target = combo.clone();
        choose(
            button,
            title,
            combo.model(),
            combo.selected(),
            move |index| target.set_selected(index),
        );
    });
    row
}

fn item_label(item: Option<glib::Object>) -> glib::GString {
    item.and_downcast::<gtk::StringObject>()
        .map_or_else(|| "None".into(), |item| item.string())
}

fn choose(
    parent: &gtk::Button,
    title: &str,
    model: Option<gio::ListModel>,
    selected: u32,
    chosen: impl Fn(u32) + 'static,
) {
    let Some(model) = model else {
        return;
    };
    let dialog = adw::AlertDialog::new(Some(title), Some("Choose a selection"));
    dialog.add_response("cancel", "Cancel");
    dialog.set_close_response("cancel");
    for index in 0..model.n_items() {
        let response = format!("choice-{index}");
        dialog.add_response(&response, &item_label(model.item(index)));
        if selected == index {
            dialog.set_response_appearance(&response, adw::ResponseAppearance::Suggested);
        }
    }
    dialog.connect_response(None, move |_, response| {
        if let Some(index) = response
            .strip_prefix("choice-")
            .and_then(|index| index.parse().ok())
        {
            chosen(index);
        }
    });
    dialog.present(Some(parent));
}
