use std::sync::mpsc::SyncSender;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepEvent {
    Sleeping,
    Resumed,
}

/// Forward logind sleep transitions until the receiver is gone. The thread
/// blocks on the bus and is left to process exit.
pub fn spawn_resume_watcher(sender: SyncSender<SleepEvent>) {
    std::thread::spawn(move || {
        loop {
            match watch_sleep(&sender) {
                Ok(()) => return,
                Err(error) => tracing::warn!(%error, "resume watcher reconnecting"),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

fn watch_sleep(sender: &SyncSender<SleepEvent>) -> zbus::Result<()> {
    let connection = zbus::blocking::Connection::system()?;
    let proxy = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    for message in proxy.receive_signal("PrepareForSleep")? {
        let Ok((sleeping,)) = message.body().deserialize::<(bool,)>() else {
            continue;
        };
        let event = if sleeping {
            SleepEvent::Sleeping
        } else {
            SleepEvent::Resumed
        };
        if sender.send(event).is_err() {
            return Ok(());
        }
        crate::wake::notify();
    }
    Err(zbus::Error::Failure("system bus connection closed".into()))
}
