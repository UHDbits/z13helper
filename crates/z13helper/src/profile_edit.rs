//! Edits made in Fans + Power. The config changes at once; saving it and
//! applying the active profile wait until the edits pause.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use z13helper_core::Profile;

use crate::app::AppState;
use crate::sync::SyncGuard;

const SETTLE: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct ProfileEdit {
    pub state: Rc<AppState>,
    /// Active while controls are filled from a profile, so that they are not
    /// read back as edits.
    pub loading: SyncGuard,
    pending: Rc<RefCell<Option<Pending>>>,
}

struct Pending {
    timer: glib::SourceId,
    apply_to: Option<String>,
}

impl ProfileEdit {
    pub fn new(state: &Rc<AppState>) -> Self {
        Self {
            state: state.clone(),
            loading: SyncGuard::default(),
            pending: Rc::default(),
        }
    }

    /// Change the edited profile, and the hardware if that profile is active.
    pub fn apply(&self, change: impl FnOnce(&mut Profile)) {
        self.change(change, true);
    }

    /// Change the edited profile only.
    pub fn save(&self, change: impl FnOnce(&mut Profile)) {
        self.change(change, false);
    }

    fn change(&self, change: impl FnOnce(&mut Profile), apply: bool) {
        if self.loading.active() {
            return;
        }
        let id = self.state.editing_profile_id();
        if self.state.edit_profile(&id, change).is_some() {
            self.schedule(apply.then_some(id));
        }
    }

    /// Save soon, then apply if `apply_to` is the active profile.
    pub fn schedule(&self, apply_to: Option<String>) {
        let owed = self.pending.take().and_then(|pending| {
            pending.timer.remove();
            pending.apply_to
        });
        let apply_to = owed_apply(owed, apply_to, &self.state.active_profile_id());
        let edit = self.clone();
        let timer = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(pending) = edit.pending.take() {
                edit.commit(pending.apply_to);
            }
        });
        self.pending.replace(Some(Pending { timer, apply_to }));
    }

    /// Commit a pending edit now, before its profile stops being edited.
    pub fn flush(&self) {
        if let Some(pending) = self.pending.take() {
            pending.timer.remove();
            self.commit(pending.apply_to);
        }
    }

    fn commit(&self, apply_to: Option<String>) {
        self.state.save_config();
        if apply_to.is_some_and(|id| id == self.state.active_profile_id()) {
            self.state.apply_active();
        }
    }
}

/// An apply the active profile is still owed survives a later edit that needs
/// none, such as one to another profile.
fn owed_apply(owed: Option<String>, requested: Option<String>, active: &str) -> Option<String> {
    requested.filter(|id| id == active).or(owed)
}

#[cfg(test)]
mod tests {
    use super::owed_apply;

    #[test]
    fn later_edits_never_drop_an_apply_owed_to_the_active_profile() {
        let id = |id: &str| Some(id.to_owned());
        assert_eq!(owed_apply(None, id("turbo"), "turbo"), id("turbo"));
        assert_eq!(owed_apply(None, id("silent"), "turbo"), None);
        assert_eq!(owed_apply(None, None, "turbo"), None);
        assert_eq!(owed_apply(id("turbo"), None, "turbo"), id("turbo"));
        assert_eq!(owed_apply(id("turbo"), id("silent"), "turbo"), id("turbo"));
        assert_eq!(owed_apply(id("silent"), id("turbo"), "turbo"), id("turbo"));
    }
}
