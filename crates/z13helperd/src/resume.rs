use std::sync::mpsc::SyncSender;
use std::time::Duration;

use zbus::zvariant::OwnedFd;

#[derive(Debug)]
pub enum SleepEvent {
    /// Dropping the lock lets logind suspend; without one it does not wait.
    Sleeping(Option<OwnedFd>),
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
    let signals = proxy.receive_signal("PrepareForSleep")?;
    let mut lock = delay_sleep(&proxy);
    for message in signals {
        let Ok((sleeping,)) = message.body().deserialize::<(bool,)>() else {
            continue;
        };
        let event = if sleeping {
            SleepEvent::Sleeping(lock.take())
        } else {
            lock = delay_sleep(&proxy);
            SleepEvent::Resumed
        };
        if sender.send(event).is_err() {
            return Ok(());
        }
        crate::wake::notify();
    }
    Err(zbus::Error::Failure("system bus connection closed".into()))
}

/// Make logind wait, by default up to 5 s, before each suspend. Otherwise the
/// system could sleep before direct fan control is released.
fn delay_sleep(proxy: &zbus::blocking::Proxy) -> Option<OwnedFd> {
    proxy
        .call(
            "Inhibit",
            &(
                "sleep",
                "z13helper",
                "Releasing direct fan control",
                "delay",
            ),
        )
        .inspect_err(|error| tracing::warn!(%error, "suspend will not wait for fan release"))
        .ok()
}
