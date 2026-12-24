# Architecture

## Boundaries

The Cargo workspace has five crates:

| Crate | Boundary |
|---|---|
| `z13helper-core` | Pure profiles, v3 protocol, errors, config, curve math, safety policy, apply planning |
| `z13helper-client` | Versioned NDJSON Unix-socket transport |
| `z13helper` | GTK application, controllers, section views, and background UI services |
| `z13helperd` | Privileged hardware ownership, persistence, lifecycle, and event dispatch |
| `z13helperctl` | Stateless diagnostic and scripting client |

Core and client remain separate intentionally. Core contains no sockets, GTK,
D-Bus, sysfs, or hardware I/O and is shared by all binaries. Client contains
only transport and timeout/error mapping and is shared by the GUI and CLI.

```mermaid
flowchart LR
  GUI["z13helper GTK"] --> CLIENT["z13helper-client"]
  CLI["z13helperctl"] --> CLIENT
  GUI --> CORE["z13helper-core"]
  CLI --> CORE
  CLIENT --> CORE
  CLIENT -->|"v3 NDJSON / AF_UNIX"| DAEMON["z13helperd"]
  DAEMON --> CORE
  DAEMON --> HW["sysfs · D-Bus · hidraw · input · SMU · EC"]
```

Only `z13helperd` writes hardware or opens hidraw, input, SMU, or raw I/O;
the GTK process additionally reads `/sys/class/power_supply` read-only as a
UPower fallback. The socket is `/run/z13helper/z13helperd.sock`, owned by
`root:z13helper`. Requests carry a protocol version and stable wire error codes;
the client and daemon use bounded socket I/O timeouts, and the daemon enforces a
bounded request line size. The daemon must acknowledge a command within
10 seconds; an acknowledged one then has 45 seconds, enough for an apply whose
PPT writes are retried and rolled back.
Complete applies are serialized so the last successful request wins.

## State ownership

User-facing profile names and UI preferences live in the fresh schema-version-1
file `$XDG_CONFIG_HOME/z13helper/config.json`. There are no schema migrations.
Unknown schema versions are preserved and rejected.

The daemon atomically persists the last desired `ApplyRequest` alongside its
flattened machine state at `/var/lib/z13helper/state.json`. On first boot
without that file, it observes the PPD-selected policy and leaves direct EC
mode released. On every confirmed power-source transition, including the first
after GUI startup, the GUI re-applies its active profile if the daemon is
running a different request, so a lost state file is repaired. Startup and resume
restore fan protection before high power, followed by undervolt, the persistent
battery policy, panel overdrive, and lighting. The daemon holds a logind delay
lock, so suspend waits until direct fan control is released. It records the
pre-sleep power source, reapplies the complete request on resume, and
notifies the GUI when AC/battery changed so source-specific profile and panel
policies are reconciled immediately. The stored battery
limit remains the normal slider value; a separate one-time flag temporarily
writes 100% and is cleared only after the normal limit is restored at full
charge.

## Apply transaction

The daemon prevalidates the entire request before the first hardware mutation.
For an ordinary or lower-power apply:

1. Select PPD. Missing PPD produces a visible warning; an unknown
   advertised selection is rejected.
2. Lower/write optional PPT before relaxing prior high-power fan protection.
   PPT goes to asus-armoury (clamped to its firmware range), then exactly to
   the SMU, and the PM table must show the new limits.
3. Install firmware fan control, then reassert PPT: ASUS fan-mode WMI writes
   make the BIOS reapply its own PPT table. Direct mode writes only the EC, so
   there step 2 is the only PPT write. After the last write, the PM-table limits
   must hold for 1.5 s, since the BIOS applies armoury writes asynchronously
   and may overwrite them.
4. Restore the requested 80–99°C APU thermal limit through paired Strix Halo
   Tctl/cHTC SMU commands and verify the effective PM-table value.
5. Restore the requested undervolt offset last.

When raising PL1 to 80 W or above, step 3 moves before the power write. A fan-setup
failure abandons the power increase. If a later step fails, the daemon attempts
rollback without dropping safety fan protection; incomplete rollback sets
`degraded` and records warnings in `DaemonState`.

### SMU traffic

`ryzen_smu`, amdgpu, and the BIOS all use the SMU without a common lock, and a
hung SMU takes the GPU and then the whole machine down with it. Rapid profile
switching has been followed by such a hang, so the daemon keeps overlap low:

- A platform-profile change waits until 3 s after the previous one, the time the
  BIOS spends rewriting limits. This covers applies, rollbacks, and factory
  fan-curve queries, which end on the running profile to save one change.
- Each PM-table read is an SMU mailbox command, so verification reads every
  100 ms until the limits appear and every 250 ms while they must hold.
- Every apply is logged before its first write and again when it succeeds.

The GUI applies a newly selected profile 300 ms after the last selection.

## Fan policy

Profiles carry two authored eight-point curves, directional hysteresis, and
select firmware or direct mode. Direct mode needs a custom curve, so the editor
switches the two together.

- At 80 W and above, unless the confirmed Advanced override is enabled, a temporary
  hardware copy locks point 7 to 80°C and at least 80% PWM and point 8 to 90°C
  and 100%. Firmware mode verifies both ASUS `pwm_enable` interfaces.
- Direct mode samples native-resolution temperature on a 250 ms control path and
  shares the latest sample with the slower telemetry path. It averages recent
  samples before interpolating the effective curve into raw 0–255 PWM duty. The
  per-profile averaging window defaults to 6 seconds and can be set from 0–15
  seconds; 0 disables averaging. Its per-profile 1–5 speed-up and slow-down
  hysteresis applies only to direction reversals and defaults to 3/3. A fresh
  direct-mode install establishes the curve target immediately; subsequent duty
  changes ramp up within one second and down over roughly 2.5 seconds. RPM is
  separate on-demand telemetry, and unchanged PWM duties are not rewritten.
- Below 80 W endpoint protection is inactive.
- No temperature-only 96°C full-speed override exists. CPU and firmware thermal
  throttling remain the final authority.

The systemd unit waits for tuned and tuned-ppd, when they are used, and then 5 s
more, so the boot restore does not overlap their platform-profile change.

EC automatic-mode release is the first startup action and occurs before suspend,
on sensor failure, repeated EC errors, failed restore, normal shutdown, and the
restricted systemd `ExecStopPost` recovery path. Release builds abort on panic,
so a crashed thread takes that path and is restarted too.

## Hardware adapters

The daemon owns adapters for:

- effective five-value PPT state;
- power-profiles-daemon profiles/current selection over D-Bus;
- both firmware fan interfaces and direct EC mailbox control;
- serialized factory fan-curve retrieval through ASUS WMI mode 3, with PPD and
  the previous desired machine state restored after each query;
- a single startup `ryzen_smu` MP1 `0x4C` availability probe and cached result;
- persistent keyboard/lightbar hidraw handles, relit one second after inotify
  reports a new hidraw node in `/dev`;
- battery thresholds 40–100, a persistent one-time 100% override that restores
  the normal threshold at full charge, full-versus-design battery health
  telemetry, and panel overdrive;
- non-exclusive `KEY_PROG3` monitoring with reconnect and `gui-toggle` events;
- temperature and two calibrated fan RPM readings.

The user config owns the panel-overdrive policy (`Plugged in` or `Always`). The
GTK power-source watcher resolves that policy after each confirmed transition
and asks the daemon to persist and write the flattened effective hardware value. This policy is independent of profile auto-switching.

Tests use injectable fake roots for sysfs/hwmon/SMU/hidraw/input behavior.

## Idle behavior

Nothing polls while there is nothing to do. Every daemon thread blocks on a
request, D-Bus signal, input event, or inotify event, with these exceptions:

- direct fan mode samples temperature every 250 ms;
- a one-time charge or direct fan mode has the daemon observe hardware every
  10 seconds; otherwise telemetry is read only when a client asks for state, and
  a reading younger than 900 ms is reused;
- controller capture wakes only during a lease;
- a missing hotkey device or system bus is looked for every one to two seconds.

The GUI requests state once per second while the main or Fans + Power window is
visible, and once immediately when either is shown; one reading feeds both.
Hidden, it waits for daemon and UPower events only. While the daemon is away it
retries at most every 15 seconds, and while UPower is away it samples sysfs
every 15 seconds.

## GTK threading and views

The GTK crate separates application orchestration, background services, and UI
sections. Named views expose reconciliation behavior and share one depth-based
`SyncGuard`, so daemon refreshes cannot trigger write callbacks. Socket calls
run through `worker::blocking`, and D-Bus uses GIO's asynchronous calls; GTK
widgets are touched only after the result returns to the GLib main context.
Edits in Fans + Power change the config at once and are saved and applied
200 ms after the last one.

`tracing` events go to GLib's log: warnings and errors reach the journal or the
terminal, and `G_MESSAGES_DEBUG=all` shows the rest.

The 368-pixel-wide, non-resizable main window derives its height from the
compact controls, keeping Silent, Balanced, Turbo, and Fans + Power fully
visible without empty space below the footer. Custom profiles stay in Fans +
Power instead of adding rows to the main window. Fans + Power uses a full-width
profile toolbar, dual balanced charts, adaptive wide/stacked content,
full-width equal-allocation scales, and one persistent bottom action bar. Main
content remains vertically scrollable when the
compositor must fit the window to a shorter display. Profile choices expose
grouped toggle semantics, persistent states use banners, and operation results
use toasts. Fan charts inherit theme colors and font scaling and expose their
selected points to assistive technology. Outer/section/row/compact spacing is
12/12/8/6 px.

GTK rules retained from field testing: never use CSS `hexpand`,
`Scale::add_mark`, or animated box shadows, and keep custom chart drawing
theme-aware. X11 is forced only when a real gamescope Wayland socket exists
inside `XDG_RUNTIME_DIR`. The app uses advertised display variables when they
are available. In gamescope sessions without that handoff, it accepts exactly
one `gamescope-N` runtime socket and exactly one X11 root advertising
`GAMESCOPE_XWAYLAND_SERVER_ID=0`; ambiguous discovery leaves the backend
unchanged. In that mode interactive toplevels use gamescope's `STEAM_OVERLAY` and
`STEAM_INPUT_FOCUS` properties, while click-through HUDs use
`GAMESCOPE_EXTERNAL_OVERLAY`. Exactly one interactive toplevel has nonzero
opacity and input focus; hidden windows remain mapped to avoid Xwayland surface
lifecycle loss, and input focus is cleared before opacity. Resolution-derived
CSS and panel sizing default to about 1.5x on the native Z13 panel and accept a
clamped `Z13HELPER_GAMESCOPE_SCALE` override. The main panel is clamped to 320
logical pixels and centered over a transparent, full-screen backdrop. Because
Gamescope does not reliably composite GTK popup surfaces, its selectors use
in-surface button groups or embedded dialogs and its color chooser is a page in
the main window stack.

Controller capture follows the hardware-access boundary: only `z13helperd`
opens controller evdev nodes and issues `EVIOCGRAB`; the GUI receives normalized
protocol-v3 D-pad, left-stick, and A/B actions and touches widgets only on
GLib's main context.
The GUI renews a three-second capture lease once per second while the Gamescope
overlay is visible. Hiding or closing waits 200 ms to consume the dismiss
release before relinquishing capture, and lease expiry provides crash recovery.
Touchscreen and touchpad nodes without gamepad buttons are excluded; Steam's
known virtual gamepad is capture-only. Direction holds repeat after 400 ms at
120 ms intervals. The capture thread blocks in `poll(2)` on a private request
socket. Only during a lease does it also hold controller fds and wake for input,
repeat deadlines, lease expiry, and a two-second hotplug scan; otherwise no
controller node is open.

While every controller is grabbed, the daemon attaches a small BPF LSM program
using `CAP_BPF` and `CAP_PERFMON`. It blocks only the daemon-derived Steam
process tree from reading hidraw device nodes, which prevents duplicate
PlayStation/Nintendo input without pausing Steam or granting capabilities to the
GUI. The hidraw major is read from `/proc/devices`, and the BPF program uses the
kernel `i_rdev` major encoding (`dev >> 20`). When capture ends for any reason,
the controllers are closed first and the BPF program is detached immediately
after, so it costs nothing outside the overlay. The system unit therefore keeps
`/proc` visible enough to discover Steam and leaves `MemoryDenyWriteExecute` off
so libbpf can load the LSM program.

GTK accessibility remains enabled for screen readers and other assistive
technology. Ctrl+W closes the active auxiliary window or hides the main window.
Ctrl+Q closes auxiliary windows and hides the main window without terminating
the resident UI process, allowing the hardware button to present it again. The
main title-bar close button follows the same hide behavior. Auxiliary windows
are registered with the GTK application and the gamescope window stack so these
accelerators and active-window routing apply consistently. Window headers expose
close controls without minimize controls. Icon-only and profile action buttons
expose explicit accessible names and tooltips.

On KDE, the process consumes the legacy GTK dark-theme preference before
libadwaita initializes and transfers it to `AdwStyleManager::PreferDark`. This
preserves Plasma's dark appearance without using libadwaita's unsupported
`gtk-application-prefer-dark-theme` path or modifying the user's GTK settings.

## Lifecycle and packaging

The user service optionally loads `%t/gamescope-environment`; gamescope-session
implementations can use that file to export display variables to background
user services. Some implementations keep those variables inside the session
process instead. The GUI's constrained runtime-socket and X11-root discovery
supports that case without trusting a stale desktop display.

The systemd unit uses `RuntimeDirectory=z13helper`,
`StateDirectory=z13helper`, AF_UNIX-only networking, `ProtectSystem=strict`,
explicit writable hardware paths, `CAP_SYS_RAWIO`, and the narrowly scoped
`CAP_BPF`/`CAP_PERFMON` pair required to attach the hidraw blocker. The
installed application ID is `com.ashtonantila.z13helper`.

No compatibility aliases, predecessor-path discovery, or automatic removal
actions are shipped.
