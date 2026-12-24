use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
use z13helper_core::error::ErrorCode;
use z13helper_core::protocol::{
    COMMAND_TIMEOUT, Command, DaemonEvent, DaemonEventKind, EventTopic, MAX_FRAME_BYTES,
    PROTOCOL_VERSION, RequestId, RequestOutcome, WireResponse,
};
use z13helperd::ec::{EcMailbox, LinuxPortIo};
use z13helperd::executor::{
    BackendExecutor, CommandSubmission, ExecutorEvent, OutcomeKey, peer_alive,
};
use z13helperd::hotplug::HidrawWatch;
use z13helperd::input::{ControllerCapture, spawn_button_watcher};
use z13helperd::protocol::{parse_request, validate_subscription};
use z13helperd::resume::{SleepEvent, spawn_resume_watcher};
use z13helperd::service::{Controller, MODEL};
use z13helperd::wake;

mod logging;

const DMI_PRODUCT_NAME: &str = "/sys/class/dmi/id/product_name";
const SOCKET_PATH: &str = "/run/z13helper/z13helperd.sock";
const LOCK_PATH: &str = "/run/z13helper/z13helperd.lock";
const MAX_ACTIVE_CLIENTS: usize = 64;
const REQUEST_READ_BUDGET: Duration = Duration::from_secs(2);
const MAX_ACCEPTS_PER_PUMP: usize = 8;
const MAX_SUBSCRIBERS: usize = 64;
const BUTTON_EVENT_CAPACITY: usize = 8;
const CONTROLLER_ACTION_CAPACITY: usize = 32;
const SLEEP_EVENT_CAPACITY: usize = 4;
/// Lets a re-attached keyboard finish initializing before it is relit, and
/// covers all of its hidraw nodes at once.
const HOTPLUG_SETTLE: Duration = Duration::from_secs(1);

struct Subscriber {
    events: Vec<EventTopic>,
    stream: UnixStream,
}

/// State the pump shares with client threads.
struct Shared {
    executor: BackendExecutor,
    capture: ControllerCapture,
    lifecycle: Mutex<Lifecycle>,
    subscribers: Mutex<Vec<Subscriber>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lifecycle {
    Active,
    Suspended,
    ShuttingDown,
}

struct SingletonLock {
    _file: File,
}

impl SingletonLock {
    fn acquire(path: &Path) -> Result<Self> {
        let parent = path.parent().context("daemon lock has no parent")?;
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("open daemon lock {}", path.display()))?;
        // SAFETY: `file` owns a valid open file descriptor for the lock file.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                bail!("another z13helperd instance owns {}", path.display());
            }
            return Err(error).with_context(|| format!("acquire daemon lock {}", path.display()));
        }
        Ok(Self { _file: file })
    }
}

fn verify_model() -> Result<()> {
    let model = fs::read_to_string(DMI_PRODUCT_NAME)
        .with_context(|| format!("read DMI product name from {DMI_PRODUCT_NAME}"))?;
    if !model.to_ascii_uppercase().contains(MODEL) {
        bail!(
            "unsupported DMI product {:?}; expected a {MODEL} model",
            model.trim()
        );
    }
    Ok(())
}

fn bind_socket(path: &Path, _singleton: &SingletonLock) -> Result<(UnixListener, OwnedSocket)> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() {
            bail!("refusing to replace non-socket {}", path.display());
        }
        fs::remove_file(path).with_context(|| format!("remove stale socket {}", path.display()))?;
    }
    let parent = path.parent().context("daemon socket has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("stat bound socket {}", path.display()))?;
    if !metadata.file_type().is_socket() {
        bail!("bound path {} is not a socket", path.display());
    }
    // From here on, any error unlinks the socket we just bound.
    let owner = OwnedSocket {
        path: path.to_owned(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))
        .with_context(|| format!("chmod {}", path.display()))?;
    listener.set_nonblocking(true)?;
    Ok((listener, owner))
}

/// Unlinks the socket path on drop, unless it now names a replacement.
struct OwnedSocket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn encode_frame(response: &WireResponse) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(response)?;
    if body.len() + 1 > MAX_FRAME_BYTES {
        bail!("encoded response exceeds {MAX_FRAME_BYTES} bytes");
    }
    let mut frame = body;
    frame.push(b'\n');
    Ok(frame)
}

fn write_response(stream: &mut UnixStream, response: &WireResponse) -> Result<()> {
    stream.write_all(&encode_frame(response)?)?;
    Ok(())
}

/// Bounds the whole request frame, not each read(): a client trickling one
/// byte per second must not hold a client slot for hours.
struct DeadlineReader<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        (&*self.stream).read(buf)
    }
}

fn read_request_frame(reader: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    let read = reader
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_line(&mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') || line.len() > MAX_FRAME_BYTES {
        bail!("request exceeds {MAX_FRAME_BYTES} bytes or was not newline terminated");
    }
    Ok(Some(line))
}

/// Serve the one request a connection carries.
fn handle_client(mut stream: UnixStream, shared: &Shared) -> Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(DeadlineReader {
        stream: &stream,
        deadline: Instant::now() + REQUEST_READ_BUDGET,
    });
    let Some(line) = read_request_frame(&mut reader)? else {
        return Ok(());
    };
    let request = match parse_request(line.trim_end()) {
        Ok(request) => request,
        Err(response) => return write_response(&mut stream, &response),
    };
    let request_id = request.request_id;
    let rejected =
        |message: &str| WireResponse::failure(Some(request_id), ErrorCode::Rejected, message);
    let response = match request.command {
        _ if !lifecycle_is_active(&shared.lifecycle) => {
            rejected("daemon is suspended or shutting down")
        }
        Command::SetControllerCapture { enabled } => {
            shared.capture.request(enabled);
            WireResponse::success(request_id)
        }
        Command::GetOutcome {
            target_client_id,
            target_request_id,
        } => shared
            .executor
            .lookup_outcome(
                OutcomeKey::new(target_client_id, target_request_id),
                request_id,
            )
            .unwrap_or_else(|| {
                rejected("request outcome is unknown or has expired from the bounded cache")
            }),
        Command::Subscribe { events } => match validate_subscription(&events) {
            Ok(()) => return subscribe(stream, request_id, events, &shared.subscribers),
            Err(message) => rejected(&message),
        },
        command => {
            let key = OutcomeKey::new(request.client_id, request_id);
            return run_command(stream, key, command, &shared.executor);
        }
    };
    write_response(&mut stream, &response)
}

fn subscribe(
    mut stream: UnixStream,
    request_id: RequestId,
    events: Vec<EventTopic>,
    subscribers: &Mutex<Vec<Subscriber>>,
) -> Result<()> {
    // Acknowledge under the lock, so no event is lost before registration. This
    // is the socket's first write, so it fits the empty buffer without blocking.
    let mut subscribers = subscribers.lock().unwrap();
    if subscribers.len() >= MAX_SUBSCRIBERS {
        let response = WireResponse::failure(
            Some(request_id),
            ErrorCode::Rejected,
            "too many active subscriptions",
        );
        return write_response(&mut stream, &response);
    }
    write_response(&mut stream, &WireResponse::success(request_id))?;
    stream.set_nonblocking(true)?;
    subscribers.push(Subscriber { events, stream });
    Ok(())
}

/// Queue `command` for the hardware owner and relay its progress.
fn run_command(
    mut stream: UnixStream,
    key: OutcomeKey,
    command: Command,
    executor: &BackendExecutor,
) -> Result<()> {
    let request_id = key.request_id;
    let peer = stream.try_clone().context("duplicate client stream")?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let receiver = match executor.submit_command(key, command, peer, deadline) {
        Ok(CommandSubmission::Accepted(receiver)) => receiver,
        Ok(CommandSubmission::Existing(response)) => {
            return write_response(&mut stream, &response);
        }
        Err(error) => {
            let response =
                WireResponse::failure(Some(request_id), ErrorCode::Rejected, error.message());
            return write_response(&mut stream, &response);
        }
    };
    let queued = WireResponse::progress(request_id, RequestOutcome::Queued);
    write_response(&mut stream, &queued)?;
    loop {
        let response = match receiver.recv_timeout(COMMAND_TIMEOUT) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(
                    %error,
                    request_id = request_id.get(),
                    "no backend response; request outcome is unknown"
                );
                return Ok(());
            }
        };
        // The owner publishes state changes before the completed response, so
        // a failed write here cannot hide a commit.
        write_response(&mut stream, &response)?;
        if !matches!(
            response.outcome,
            RequestOutcome::Queued | RequestOutcome::Started
        ) {
            return Ok(());
        }
    }
}

fn reserve_slot(count: &AtomicUsize, limit: usize) -> bool {
    count
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            (current < limit).then_some(current + 1)
        })
        .is_ok()
}

/// Send `event` to its subscribers, dropping the ones that cannot take it.
fn broadcast(subscribers: &Mutex<Vec<Subscriber>>, event: DaemonEvent) {
    let kind = event.kind;
    let body = match encode_frame(&WireResponse::event(event)) {
        Ok(body) => body,
        Err(error) => {
            tracing::error!(%error, "event response exceeds protocol frame limit");
            return;
        }
    };
    subscribers.lock().unwrap().retain_mut(|subscriber| {
        !subscriber.events.contains(&kind)
            || subscriber
                .stream
                .write(&body)
                .is_ok_and(|written| written == body.len())
    });
}

fn event(kind: DaemonEventKind) -> DaemonEvent {
    DaemonEvent {
        kind,
        action: None,
        on_battery: None,
    }
}

struct ClientSlot(Arc<AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lifecycle_is_active(lifecycle: &Mutex<Lifecycle>) -> bool {
    *lifecycle.lock().unwrap() == Lifecycle::Active
}

fn reconcile_failed_suspend(lifecycle: &Mutex<Lifecycle>) {
    let mut lifecycle = lifecycle.lock().unwrap();
    if *lifecycle == Lifecycle::Suspended {
        *lifecycle = Lifecycle::Active;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Barrier {
    Suspend,
    Resume,
}

/// Every logind signal (`finished: None`) and every finished barrier
/// (`finished: Some(resumed)`) routes through here. Only the latest logind
/// intent counts, so a signal that lands while a barrier is in flight is
/// honoured when that barrier finishes.
fn next_barrier(
    lifecycle: &Mutex<Lifecycle>,
    awake_wanted: bool,
    finished: Option<bool>,
) -> Option<Barrier> {
    let mut lifecycle = lifecycle.lock().unwrap();
    match (finished, awake_wanted, *lifecycle) {
        (None, false, Lifecycle::Active) => {
            *lifecycle = Lifecycle::Suspended;
            Some(Barrier::Suspend)
        }
        // Refused while a barrier is in flight; its completion retries.
        (None, true, Lifecycle::Suspended) | (Some(false), true, _) => Some(Barrier::Resume),
        (Some(true), true, _) => {
            *lifecycle = Lifecycle::Active;
            None
        }
        // Sleep arrived during restore_volatile: release direct EC again.
        (Some(true), false, _) => Some(Barrier::Suspend),
        _ => None,
    }
}

fn release_ec_only(_singleton: &SingletonLock) -> Result<()> {
    verify_model()?;
    let io = LinuxPortIo::acquire().context("acquire EC mailbox ports")?;
    let mut controller = Controller::new(EcMailbox::new(io));
    controller
        .release()
        .map_err(anyhow::Error::msg)
        .context("release EC automatic mode")
}

fn main() -> Result<()> {
    logging::init();
    let singleton = SingletonLock::acquire(Path::new(LOCK_PATH))?;
    if std::env::args().any(|argument| argument == "--release-ec") {
        return release_ec_only(&singleton);
    }
    verify_model()?;
    let (listener, socket_owner) = bind_socket(Path::new(SOCKET_PATH), &singleton)?;
    // Watch before the backend first lights the devices, so none is missed.
    let hidraw_watch = HidrawWatch::new(Path::new("/dev"))
        .inspect_err(|error| tracing::warn!(%error, "re-attached keyboards will not be relit"))
        .ok();
    let (controller_tx, controller_rx) = mpsc::sync_channel(CONTROLLER_ACTION_CAPACITY);
    let shared = Arc::new(Shared {
        capture: ControllerCapture::start(controller_tx)?,
        executor: BackendExecutor::start().map_err(anyhow::Error::msg)?,
        lifecycle: Mutex::new(Lifecycle::Active),
        subscribers: Mutex::new(Vec::new()),
    });
    let active_clients = Arc::new(AtomicUsize::new(0));
    let terminate = Arc::new(AtomicBool::new(false));
    let (wake_reader, signal_waker) = wake::install()?;
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&terminate))?;
        signal_hook::low_level::pipe::register(signal, signal_waker.try_clone()?)?;
    }

    let (event_tx, event_rx) = mpsc::sync_channel(BUTTON_EVENT_CAPACITY);
    spawn_button_watcher(event_tx);
    let (sleep_tx, sleep_rx) = mpsc::sync_channel(SLEEP_EVENT_CAPACITY);
    spawn_resume_watcher(sleep_tx);
    let mut relight_at = None::<Instant>;
    let mut awake_wanted = true;
    let mut sleep_lock = None;
    tracing::info!(
        socket = SOCKET_PATH,
        protocol = PROTOCOL_VERSION,
        "z13helperd ready"
    );

    while !terminate.load(Ordering::Relaxed) {
        for _ in 0..MAX_ACCEPTS_PER_PUMP {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if !reserve_slot(&active_clients, MAX_ACTIVE_CLIENTS) {
                        tracing::warn!("active client limit reached; rejecting connection");
                        let _ = write_response(
                            &mut stream,
                            &WireResponse::failure(
                                None,
                                ErrorCode::Rejected,
                                "too many active clients",
                            ),
                        );
                        continue;
                    }
                    // Moves into the handler; a failed spawn drops it with the closure.
                    let slot = ClientSlot(Arc::clone(&active_clients));
                    let shared = Arc::clone(&shared);
                    let spawn = thread::Builder::new()
                        .name("z13helper-client".into())
                        .spawn(move || {
                            let _slot = slot;
                            if let Err(error) = handle_client(stream, &shared) {
                                tracing::warn!(%error, "client request failed");
                            }
                        });
                    if let Err(error) = spawn {
                        tracing::warn!(%error, "could not start bounded client handler");
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    tracing::error!(%error, "socket accept failed");
                    break;
                }
            }
        }
        shared
            .subscribers
            .lock()
            .unwrap()
            .retain(|subscriber| peer_alive(&subscriber.stream));
        let now = Instant::now();
        if hidraw_watch.as_ref().is_some_and(HidrawWatch::node_created) {
            relight_at = Some(now + HOTPLUG_SETTLE);
        }
        if relight_at.is_some_and(|due| due <= now) {
            // Refused around suspend; keep trying until the backend takes it.
            relight_at = shared
                .executor
                .try_hotplug()
                .err()
                .map(|_| now + HOTPLUG_SETTLE);
        }
        while let Ok(kind) = event_rx.try_recv() {
            broadcast(&shared.subscribers, event(kind));
        }
        while let Ok(action) = controller_rx.try_recv() {
            let event = DaemonEvent {
                action: Some(action),
                ..event(DaemonEventKind::ControllerAction)
            };
            broadcast(&shared.subscribers, event);
        }
        let start_barrier = |barrier| match barrier {
            Barrier::Suspend => {
                if let Err(error) = shared.executor.begin_suspend() {
                    tracing::warn!(?error, "could not enqueue suspend barrier");
                    // Admission closes before this call so clients cannot
                    // observe a half-suspended state. If the barrier itself
                    // cannot be admitted, reconcile the external lifecycle
                    // state with the active backend immediately.
                    reconcile_failed_suspend(&shared.lifecycle);
                }
            }
            Barrier::Resume => {
                if let Err(error) = shared.executor.begin_resume() {
                    tracing::debug!(?error, "resume waits for in-flight barrier");
                }
            }
        };
        while let Ok(event) = sleep_rx.try_recv() {
            awake_wanted = matches!(event, SleepEvent::Resumed);
            sleep_lock = match event {
                SleepEvent::Sleeping(lock) => lock,
                SleepEvent::Resumed => None,
            };
            let Some(barrier) = next_barrier(&shared.lifecycle, awake_wanted, None) else {
                continue;
            };
            if barrier == Barrier::Suspend {
                shared.capture.request(false);
            }
            start_barrier(barrier);
        }
        for finished in shared.executor.drain_events() {
            let resumed = match finished {
                ExecutorEvent::StateChanged => {
                    broadcast(&shared.subscribers, event(DaemonEventKind::StateChanged));
                    continue;
                }
                ExecutorEvent::Suspended => {
                    // Fans are back under firmware control: let logind suspend.
                    drop(sleep_lock.take());
                    false
                }
                ExecutorEvent::Resumed(on_battery) => {
                    if on_battery.is_some() {
                        let event = DaemonEvent {
                            on_battery,
                            ..event(DaemonEventKind::PowerSourceChanged)
                        };
                        broadcast(&shared.subscribers, event);
                    }
                    true
                }
            };
            if let Some(barrier) = next_barrier(&shared.lifecycle, awake_wanted, Some(resumed)) {
                start_barrier(barrier);
            }
        }
        if lifecycle_is_active(&shared.lifecycle) {
            // No suspend is being prepared, or preparing it failed.
            drop(sleep_lock.take());
        }
        let mut fds = vec![wake::readable(&listener), wake::readable(&wake_reader)];
        fds.extend(hidraw_watch.as_ref().map(wake::readable));
        wake::poll(&mut fds, relight_at);
        wake::drain(&wake_reader);
    }

    *shared.lifecycle.lock().unwrap() = Lifecycle::ShuttingDown;
    shared.capture.request(false);
    shared.executor.shutdown();
    drop(listener);
    drop(socket_owner);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEST_ID: AtomicUsize = AtomicUsize::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let counter = NEXT_TEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "z13helperd-main-test-{}-{timestamp}-{counter}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn client_budget_is_a_hard_cap() {
        let clients = AtomicUsize::new(MAX_ACTIVE_CLIENTS - 1);
        assert!(reserve_slot(&clients, MAX_ACTIVE_CLIENTS));
        assert!(!reserve_slot(&clients, MAX_ACTIVE_CLIENTS));
    }

    #[test]
    fn request_frame_boundary_is_exact_and_overflow_is_rejected() {
        let mut exact = vec![b'x'; MAX_FRAME_BYTES - 1];
        exact.push(b'\n');
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(exact));
        assert_eq!(
            read_request_frame(&mut reader).unwrap().unwrap().len(),
            MAX_FRAME_BYTES
        );

        let mut oversized = vec![b'x'; MAX_FRAME_BYTES];
        oversized.push(b'\n');
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(oversized));
        assert!(read_request_frame(&mut reader).is_err());

        let mut unterminated =
            std::io::BufReader::new(std::io::Cursor::new(vec![b'x'; MAX_FRAME_BYTES - 1]));
        assert!(read_request_frame(&mut unterminated).is_err());
        let response = WireResponse::failure(None, ErrorCode::Rejected, "");
        let empty_len = serde_json::to_vec(&response).unwrap().len();
        let exact = WireResponse::failure(
            None,
            ErrorCode::Rejected,
            "x".repeat(MAX_FRAME_BYTES - 1 - empty_len),
        );
        assert_eq!(encode_frame(&exact).unwrap().len(), MAX_FRAME_BYTES);

        let oversized = WireResponse::failure(
            None,
            ErrorCode::Rejected,
            "x".repeat(MAX_FRAME_BYTES - empty_len),
        );
        assert!(encode_frame(&oversized).is_err());
    }

    #[test]
    fn request_frame_read_has_one_absolute_deadline() {
        use std::io::Write;
        let (mut client, server) = UnixStream::pair().unwrap();
        // A trickling client keeps every individual read() well inside the
        // budget; only an absolute deadline ends the frame read early.
        let writer = std::thread::spawn(move || {
            for _ in 0..20 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let started = Instant::now();
        let mut reader = std::io::BufReader::new(DeadlineReader {
            stream: &server,
            deadline: started + Duration::from_millis(200),
        });
        assert!(read_request_frame(&mut reader).is_err());
        assert!(started.elapsed() < Duration::from_millis(800));
        drop(reader);
        drop(server);
        writer.join().unwrap();
    }

    #[test]
    fn lifecycle_only_allows_hardware_requests_when_active() {
        let lifecycle = Mutex::new(Lifecycle::Suspended);
        assert!(!lifecycle_is_active(&lifecycle));
        *lifecycle.lock().unwrap() = Lifecycle::Active;
        assert!(lifecycle_is_active(&lifecycle));
        *lifecycle.lock().unwrap() = Lifecycle::ShuttingDown;
        assert!(!lifecycle_is_active(&lifecycle));
    }

    #[test]
    fn failed_suspend_admission_reconciles_external_state_to_active() {
        let lifecycle = Mutex::new(Lifecycle::Suspended);
        reconcile_failed_suspend(&lifecycle);
        assert_eq!(*lifecycle.lock().unwrap(), Lifecycle::Active);
    }

    #[test]
    fn sleep_during_in_flight_resume_suspends_again() {
        let lifecycle = Mutex::new(Lifecycle::Active);
        assert_eq!(
            next_barrier(&lifecycle, false, None),
            Some(Barrier::Suspend)
        );
        assert_eq!(next_barrier(&lifecycle, false, Some(false)), None);
        assert_eq!(next_barrier(&lifecycle, true, None), Some(Barrier::Resume));
        // logind sleeps again before restore_volatile finishes.
        assert_eq!(next_barrier(&lifecycle, false, None), None);
        assert_eq!(
            next_barrier(&lifecycle, false, Some(true)),
            Some(Barrier::Suspend)
        );
        assert_eq!(*lifecycle.lock().unwrap(), Lifecycle::Suspended);
        assert_eq!(next_barrier(&lifecycle, false, Some(false)), None);
        // Awake again: a resume deferred behind the suspend barrier reopens.
        assert_eq!(next_barrier(&lifecycle, true, None), Some(Barrier::Resume));
        assert_eq!(next_barrier(&lifecycle, true, Some(true)), None);
        assert_eq!(*lifecycle.lock().unwrap(), Lifecycle::Active);
    }

    #[test]
    fn subscriptions_are_acknowledged_first_and_capped() {
        let subscribers = Mutex::new(Vec::new());
        let request_id = RequestId::new(1).unwrap();
        let mut peers = Vec::new();
        for index in 0..=MAX_SUBSCRIBERS {
            let (peer, stream) = UnixStream::pair().unwrap();
            subscribe(
                stream,
                request_id,
                vec![EventTopic::GuiToggle],
                &subscribers,
            )
            .unwrap();
            let mut ack = String::new();
            BufReader::new(&peer).read_line(&mut ack).unwrap();
            assert_eq!(ack.contains("\"ok\":true"), index < MAX_SUBSCRIBERS);
            peers.push(peer);
        }
        assert_eq!(subscribers.lock().unwrap().len(), MAX_SUBSCRIBERS);

        peers[0].set_nonblocking(true).unwrap();
        broadcast(&subscribers, event(DaemonEventKind::StateChanged));
        let mut byte = [0_u8; 1];
        assert!((&peers[0]).read(&mut byte).is_err(), "topic not subscribed");
        broadcast(&subscribers, event(DaemonEventKind::GuiToggle));
        assert!((&peers[0]).read(&mut byte).is_ok());

        peers.truncate(1);
        broadcast(&subscribers, event(DaemonEventKind::GuiToggle));
        assert_eq!(subscribers.lock().unwrap().len(), 1);
    }

    #[test]
    fn live_owner_keeps_socket_from_being_unlinked_by_contender() {
        let directory = TestDir::new();
        let lock_path = directory.path("z13helperd.lock");
        let socket_path = directory.path("z13helperd.sock");
        let owner = SingletonLock::acquire(&lock_path).unwrap();
        let bound = bind_socket(&socket_path, &owner).unwrap();

        assert!(SingletonLock::acquire(&lock_path).is_err());
        assert!(socket_path.exists());

        drop(bound);
        drop(owner);
    }

    #[test]
    fn stale_socket_is_replaced_after_lock_acquisition() {
        let directory = TestDir::new();
        let lock_path = directory.path("z13helperd.lock");
        let socket_path = directory.path("z13helperd.sock");
        let stale_listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        drop(stale_listener);
        assert!(socket_path.exists());

        let owner = SingletonLock::acquire(&lock_path).unwrap();
        let (listener, socket_owner) = bind_socket(&socket_path, &owner).unwrap();
        assert!(listener.local_addr().is_ok());

        drop(listener);
        drop(socket_owner);
        drop(owner);
    }

    #[test]
    fn startup_cleanup_removes_our_socket_but_not_a_replacement() {
        let directory = TestDir::new();
        let socket_path = directory.path("z13helperd.sock");
        let owner = SingletonLock::acquire(&directory.path("z13helperd.lock")).unwrap();

        let (listener, socket_owner) = bind_socket(&socket_path, &owner).unwrap();
        drop(listener);
        drop(socket_owner);
        assert!(!socket_path.exists());

        let (listener, socket_owner) = bind_socket(&socket_path, &owner).unwrap();
        let replacement_path = directory.path("replacement.sock");
        let replacement = UnixListener::bind(&replacement_path).unwrap();
        fs::rename(&replacement_path, &socket_path).unwrap();
        drop(socket_owner);
        assert!(socket_path.exists());
        drop(listener);
        drop(replacement);
    }

    #[test]
    fn system_unit_starts_after_tuned_without_a_boot_cycle() {
        let unit = include_str!("../../../contrib/systemd/z13helperd.service");
        let after: Vec<_> = unit
            .lines()
            .filter_map(|line| line.strip_prefix("After="))
            .flat_map(str::split_whitespace)
            .collect();
        assert!(after.contains(&"tuned.service"));
        assert!(after.contains(&"tuned-ppd.service"));
        // It starts after multi-user.target, which wants this unit.
        assert!(!after.contains(&"power-profiles-daemon.service"));
    }

    #[test]
    fn system_unit_grants_only_required_bpf_capabilities() {
        let unit = include_str!("../../../contrib/systemd/z13helperd.service");
        assert!(unit.contains("CAP_SYS_RAWIO CAP_BPF CAP_PERFMON"));
        assert!(unit.contains("DeviceAllow=char-hidraw rw"));
        assert!(unit.contains("LimitMEMLOCK=infinity"));
        assert!(unit.contains("MemoryDenyWriteExecute=no"));
        assert!(
            !unit
                .lines()
                .any(|line| line.starts_with("ProtectProc=") || line.starts_with("ProcSubset="))
        );
    }
}
