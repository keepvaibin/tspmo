//! Performing GPU mode switches.
//!
//! **Eco ↔ Hybrid is live**, measured on a GU605MI under KWin 6.8:
//!
//! * *Hybrid → Eco* (~1 s): announce the removal of the dGPU's DRM devices so the compositor
//!   drops them (KWin handles a secondary GPU going away without disturbing the session), wait
//!   until nothing holds them, stop NVIDIA's helper daemons, unload the driver with `rmmod`
//!   (`modprobe -r` also tries to remove shared dependencies such as `video` and reports a
//!   failure), then `dgpu_disable=1`: the firmware cuts power and removes the device from PCI.
//! * *Eco → Hybrid* (~8 s, almost all inside the firmware call): `dgpu_disable=0`, PCI rescan,
//!   load the driver, restart the helpers. The compositor hot-adds the GPU from the kernel event.
//!
//! Switches run on their own thread: the firmware call blocks for seconds and the D-Bus API
//! (KDE's battery applet, the GUI) must stay responsive. Errors a user can act on ("an app is
//! using the GPU") are found by a fast [`precheck`] and returned immediately.
//!
//! **Ultimate (MUX) needs a reboot:** the panel is physically rewired. We write
//! `gpu_mux_mode`; the firmware applies it at the next boot.

use crate::dbus::{Shared, emit_changed};
use crate::quiet;
use std::process::Command;
use std::time::{Duration, Instant};
use tspmo_core::gpu::{self, Mode, Policy, Status, Switcher};
use tspmo_sys::{SysRoot, fwattr};

/// Kernel modules of the NVIDIA driver stack, in unload order.
const NVIDIA_MODULES: &[&str] = &["nvidia_drm", "nvidia_modeset", "nvidia_uvm", "nvidia"];

/// Shown when the running desktop still has NVIDIA's EGL driver loaded (it was started before
/// tspmo's compositor settings existed). Happens once, right after installing tspmo.
pub const NEEDS_FRESH_SESSION: &str = "The desktop holds the NVIDIA driver. Log out and in once.";

/// Shown when a GPU change is asked for before the boot has settled (see `boot.rs`).
pub const STILL_STARTING: &str = "Still starting. Try again in a minute.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_eco_switch_touches_nothing() {
        let dir = std::env::temp_dir().join(format!("tspmod-gpu-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dev = dir.join("sys/bus/pci/devices/0000:01:00.0");
        std::fs::create_dir_all(dev.join("drm/card1")).unwrap();
        std::fs::create_dir_all(dev.join("power")).unwrap();
        for (f, c) in [
            ("class", "0x030200\n"),
            ("vendor", "0x10de\n"),
            ("power/runtime_status", "active\n"),
            ("drm/card1/uevent", "untouched\n"),
        ] {
            std::fs::write(dev.join(f), c).unwrap();
        }
        crate::boot::TEST_ALLOWED.with(|c| c.set(true));
        let root = SysRoot::new(&dir);
        let st = Status {
            switcher: Switcher::Asus {
                fw_attrs: true,
                has_mux: false,
            },
            mode: Mode::Hybrid,
            pending: None,
            dgpu: Some("0000:01:00.0".into()),
            dgpu_asleep: false,
        };
        // Cancelled from the first look: no wait, no desktop announcement, no unload.
        let t = Instant::now();
        let r = switch(&root, &st, Mode::Eco, &|| true);
        assert_eq!(r.unwrap_err(), quiet::CANCELLED);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(
            std::fs::read_to_string(dev.join("drm/card1/uevent")).unwrap(),
            "untouched\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eco_plus_forces_eco_and_leaving_it_restores_the_policy() {
        for policy in [
            Policy::Optimized,
            Policy::Fixed(Mode::Hybrid),
            Policy::Fixed(Mode::Eco),
        ] {
            for battery in [true, false] {
                assert_eq!(wanted_mode(policy, battery, true), Mode::Eco);
                assert_eq!(wanted_mode(policy, battery, false), policy.target(battery));
            }
        }
        // Optimized on AC is Hybrid again once Eco+ ends.
        assert_eq!(wanted_mode(Policy::Optimized, false, false), Mode::Hybrid);
        // Ultimate is a reboot-only choice that Eco+ leaves alone.
        assert_eq!(
            wanted_mode(Policy::Fixed(Mode::Ultimate), true, true),
            Mode::Ultimate
        );
    }
}

#[derive(Debug)]
pub enum Outcome {
    Done(String),
    NeedsReboot(String),
}

impl Outcome {
    pub fn message(&self) -> &str {
        match self {
            Self::Done(m) | Self::NeedsReboot(m) => m,
        }
    }
}

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, crate::state::Daemon> {
    s.lock().unwrap_or_else(|p| p.into_inner())
}

fn set_asus(root: &SysRoot, fw_attrs: bool, name: &str, value: &str) -> Result<(), String> {
    if fw_attrs {
        let attr =
            fwattr::read(root, gpu::ASUS_FW, name).ok_or_else(|| format!("{name} is not available"))?;
        attr.set(root, value).map_err(|e| format!("{name}: {e}"))
    } else {
        root.write(format!("{}/{name}", gpu::ASUS_LEGACY), value)
            .map_err(|e| format!("{name}: {e}"))
    }
}

fn run(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cond()
}

/// Processes holding the dGPU, minus NVIDIA's own helper daemons (we stop those ourselves).
pub fn blocking_users(root: &SysRoot) -> Vec<gpu::User> {
    let addr = gpu::dgpu(root).map(|g| g.address);
    gpu::users(root, addr.as_deref())
        .into_iter()
        .filter(|u| !gpu::NVIDIA_SERVICES.iter().any(|(comm, _)| u.name == *comm))
        .collect()
}

/// The dGPU's DRM nodes (`card0`, `renderD129`, ...).
fn drm_nodes(root: &SysRoot, addr: &str) -> Vec<String> {
    root.list(format!("{}/{addr}/drm", tspmo_sys::pci::DEVICES))
        .into_iter()
        .filter(|n| n.starts_with("card") || n.starts_with("renderD"))
        .collect()
}

/// Tell compositors the dGPU's display devices are going away (or back).
fn announce(root: &SysRoot, addr: &str, action: &str) {
    for n in drm_nodes(root, addr) {
        let _ = root.write(
            format!("{}/{addr}/drm/{n}/uevent", tspmo_sys::pci::DEVICES),
            action,
        );
    }
}

/// While the dGPU is added or removed, the firmware sends ACPI video "output changed"
/// notifications, which the kernel turns into a display-switch key press (KEY_SWITCHVIDEOMODE):
/// KDE then pops up its "which screens?" chooser. Mute only those events for the duration of a
/// switch (plus a settle time for late notifications); brightness events are untouched.
struct MuteDisplaySwitchKey {
    root: SysRoot,
}

const VIDEO_KEY_EVENTS: &str = "/sys/module/video/parameters/report_key_events";

/// Overlapping switches share one mute: the original value is saved by the first and restored
/// by the last.
static MUTE: std::sync::Mutex<(u32, Option<String>)> = std::sync::Mutex::new((0, None));

impl MuteDisplaySwitchKey {
    fn new(root: &SysRoot) -> Self {
        let mut m = MUTE.lock().unwrap_or_else(|p| p.into_inner());
        if m.0 == 0 {
            m.1 = root.read_opt(VIDEO_KEY_EVENTS);
            if let Some(prev) = &m.1 {
                // Bit 0 = output-switch events, bit 1 = brightness events; -1 means "all".
                let v: i32 = prev.trim().parse().unwrap_or(-1);
                let all = if v < 0 { 3 } else { v };
                let _ = root.write(VIDEO_KEY_EVENTS, &(all & !1).to_string());
            }
        }
        m.0 += 1;
        Self { root: root.clone() }
    }
}

impl Drop for MuteDisplaySwitchKey {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_secs(3));
        let mut m = MUTE.lock().unwrap_or_else(|p| p.into_inner());
        m.0 = m.0.saturating_sub(1);
        if m.0 == 0 {
            if let Some(prev) = m.1.take() {
                let _ = self.root.write(VIDEO_KEY_EVENTS, &prev);
            }
        }
    }
}

/// Why a switch can't start: the message, and the apps behind it when apps are the reason.
pub struct Refusal {
    pub text: String,
    /// Apps using the dGPU (`Firefox`, ...), empty for any other reason.
    pub apps: Vec<String>,
    /// The processes behind `apps`.
    pub users: Vec<gpu::User>,
}

impl From<String> for Refusal {
    fn from(text: String) -> Self {
        Self {
            text,
            apps: Vec::new(),
            users: Vec::new(),
        }
    }
}

/// Fast checks for problems the user can act on, before any slow work starts.
pub fn precheck(root: &SysRoot, st: &Status, target: Mode) -> Result<(), String> {
    check(root, st, target).map_err(|r| r.text)
}

pub fn check(root: &SysRoot, st: &Status, target: Mode) -> Result<(), Refusal> {
    if restart_required(root) {
        return Err(String::from(gpu::RESTART_REQUIRED).into());
    }
    if !crate::boot::allowed() {
        return Err(String::from(STILL_STARTING).into());
    }
    match st.switcher {
        Switcher::None if target != Mode::Hybrid => {
            return Err(String::from("this laptop has no firmware GPU switch").into());
        }
        Switcher::Asus { has_mux: false, .. } if target == Mode::Ultimate => {
            return Err(String::from("no MUX switch: no Ultimate mode").into());
        }
        _ => {}
    }
    if target == Mode::Eco && st.mode == Mode::Hybrid && st.dgpu.is_some() {
        let users = blocking_users(root);
        let apps = gpu::render_apps(&users);
        if !apps.is_empty() {
            return Err(Refusal {
                text: gpu::using_text(&apps),
                apps,
                users: users
                    .into_iter()
                    .filter(|u| u.kind == gpu::UseKind::Render)
                    .collect(),
            });
        }
        if users.iter().any(|u| u.driver_handles) {
            return Err(String::from(NEEDS_FRESH_SESSION).into());
        }
    }
    Ok(())
}

/// Remember, until the next boot (`/run`), that the driver unload hung.
fn mark_restart_required(root: &SysRoot) {
    let _ = tspmo_sys::write_atomic(&root.path(gpu::RESTART_MARKER), "rmmod hung\n");
}

/// A driver unload hung earlier: nothing about the NVIDIA GPU can be changed any more.
pub fn restart_required(root: &SysRoot) -> bool {
    root.exists(gpu::RESTART_MARKER)
}

/// Power the dGPU off, live. Any failure rolls back to Hybrid exactly as it was. `cancelled` is
/// asked at every wait step and right before the first unload: once it says yes, nothing more is
/// touched (what was already moved is put back) and `Err(quiet::CANCELLED)` comes back.
fn power_off(root: &SysRoot, fw_attrs: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    let Some(addr) = gpu::dgpu(root).map(|g| g.address) else {
        return Ok(()); // already off the bus
    };

    // The EC notifies the driver after every thermal-mode write: let that settle before the
    // switch touches anything (normally no wait: Eco+ switches the GPU first, see `apply`).
    quiet::wait_thermal(&quiet::Real, &quiet::last_profile_write, cancelled)?;

    // 1. The desktop lets go of the GPU's display devices.
    announce(root, &addr, "remove");
    if !wait_for(Duration::from_secs(4), || blocking_users(root).is_empty()) {
        announce(root, &addr, "add");
        let left: Vec<String> = blocking_users(root).iter().map(|u| u.name.clone()).collect();
        return Err(format!(
            "{} didn't release the NVIDIA GPU; staying in Hybrid",
            left.join(", ")
        ));
    }

    // 2. NVIDIA's helpers and driver.
    let mut stopped = Vec::new();
    for (_, unit) in gpu::NVIDIA_SERVICES {
        if run("systemctl", &["is-active", "--quiet", unit]) && run("systemctl", &["stop", unit]) {
            stopped.push(*unit);
        }
    }
    let rollback = |msg: String| {
        run("modprobe", &["nvidia_drm"]);
        for unit in &stopped {
            run("systemctl", &["start", unit]);
        }
        announce(root, &addr, "add");
        Err(msg)
    };
    // Unloading `nvidia` deadlocks against a pending firmware (NVPCF) notification, see
    // `quiet.rs`: unload only while the GPU is suspended, at once when it is, and never wait
    // on `rmmod` for more than a few seconds. Only `nvidia` itself tears down the ACPI notify
    // handler; the modules on top of it unload straight away. Each unload wakes the GPU and the
    // driver lets it sleep again only after about 20 s, so waiting before every module (as 0.9.x
    // did) made a switch take 45-50 s; one wait, right before `nvidia`, makes it about 23 s.
    let mut first = true;
    for m in NVIDIA_MODULES {
        if !root.exists(format!("/sys/module/{m}")) {
            continue;
        }
        if *m == "nvidia" {
            if let Err(e) =
                quiet::wait_quiet(root, &addr, &quiet::Real, &quiet::last_profile_write, cancelled)
            {
                return rollback(e);
            }
        }
        // The last look before the point of no return.
        if first && cancelled() {
            return rollback(quiet::CANCELLED.into());
        }
        first = false;
        match quiet::run_watchdog("rmmod", &[m], quiet::RMMOD_LIMIT) {
            quiet::Ran::Exited(true) => {}
            quiet::Ran::Exited(false) => {
                return rollback(format!(
                    "couldn't unload {m}: something still uses the NVIDIA driver"
                ));
            }
            quiet::Ran::Hung => {
                // The kernel task cannot be killed and the driver is half unloaded: no
                // rollback is possible. Refuse GPU switches until the next boot.
                eprintln!("tspmod: gpu: `rmmod {m}` is stuck in the kernel; restart required");
                mark_restart_required(root);
                return Err(gpu::RESTART_REQUIRED.into());
            }
        }
    }

    // 3. Cut the power.
    if let Err(e) = set_asus(root, fw_attrs, "dgpu_disable", "1") {
        return rollback(e);
    }
    if !wait_for(Duration::from_secs(5), || gpu::dgpu(root).is_none()) {
        eprintln!("tspmod: gpu: dgpu_disable=1 written but the device is still on the bus");
    }
    Ok(())
}

fn power_on(root: &SysRoot, fw_attrs: bool) -> Result<(), String> {
    // The firmware powers the GPU up and re-enumerates it; this call takes several seconds.
    set_asus(root, fw_attrs, "dgpu_disable", "0")?;
    if gpu::dgpu(root).is_none() {
        let _ = root.write("/sys/bus/pci/rescan", "1");
    }
    if !wait_for(Duration::from_secs(10), || gpu::dgpu(root).is_some()) {
        return Err("the NVIDIA GPU did not come back on the PCI bus".into());
    }
    run("modprobe", &["nvidia_drm"]);
    for (_, unit) in gpu::NVIDIA_SERVICES {
        if run("systemctl", &["is-enabled", "--quiet", unit]) {
            run("systemctl", &["start", unit]);
        }
    }
    Ok(())
}

/// Perform a switch. Blocking: call from a worker thread (or at start-up, before D-Bus).
pub fn switch(
    root: &SysRoot,
    st: &Status,
    target: Mode,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, String> {
    precheck(root, st, target)?;
    let Switcher::Asus { fw_attrs, .. } = st.switcher else {
        return Ok(Outcome::Done("Hybrid is the only mode".into()));
    };

    // Going back to what is running now cancels a pending MUX change.
    if st.pending.is_some() && target == st.mode {
        let mux = if st.mode == Mode::Ultimate { "0" } else { "1" };
        set_asus(root, fw_attrs, "gpu_mux_mode", mux)?;
        return Ok(Outcome::Done(format!(
            "Cancelled the pending switch; staying in {target}"
        )));
    }

    match (st.mode, target) {
        (a, b) if a == b && st.pending.is_none() => Ok(Outcome::Done(format!("Already in {b} mode"))),
        (Mode::Hybrid, Mode::Eco) => {
            power_off(root, fw_attrs, cancelled)?;
            Ok(Outcome::Done("Eco: the NVIDIA GPU is off".into()))
        }
        (Mode::Eco, Mode::Hybrid) => {
            power_on(root, fw_attrs)?;
            Ok(Outcome::Done("Hybrid: the NVIDIA GPU is ready".into()))
        }
        (_, Mode::Ultimate) => {
            if st.mode == Mode::Eco {
                power_on(root, fw_attrs)?;
            }
            set_asus(root, fw_attrs, "gpu_mux_mode", "0")?;
            Ok(Outcome::NeedsReboot("Ultimate set. Restart to apply.".into()))
        }
        (Mode::Ultimate, b) => {
            set_asus(root, fw_attrs, "gpu_mux_mode", "1")?;
            let then = if b == Mode::Eco {
                " (Eco is applied right after)"
            } else {
                ""
            };
            Ok(Outcome::NeedsReboot(format!(
                "{b} is ready: restart to finish{then}"
            )))
        }
        (_, b) => Ok(Outcome::Done(format!("Already in {b} mode"))),
    }
}

/// The mode wanted now. Eco+ means the dGPU is off, whatever the policy says (a policy that
/// fixes Ultimate stays: that one needs a reboot and is not Eco+'s to undo). Leaving Eco+ just
/// goes back to the policy, which Eco+ never changed.
pub fn wanted_mode(policy: Policy, on_battery: bool, eco_plus: bool) -> Mode {
    if eco_plus && policy != Policy::Fixed(Mode::Ultimate) {
        Mode::Eco
    } else {
        policy.target(on_battery)
    }
}

/// What the policy wants right now, if it differs from the hardware and can be done live.
pub fn policy_target(d: &crate::state::Daemon) -> Option<Mode> {
    // Not while the boot is still bringing the display stack (and the NVIDIA driver) up.
    if !crate::boot::allowed() || restart_required(&d.root) {
        return None;
    }
    let target = wanted_mode(d.gpu_policy, d.on_battery, d.effective().is_eco_plus());
    let st = d.gpu_status();
    let live = st.mode != Mode::Ultimate && target != Mode::Ultimate && st.pending.is_none();
    (live && st.mode != target).then_some(target)
}

/// Does a policy-driven switch to `target` still have a purpose? A user's own request is never
/// withdrawn behind their back; a policy switch is, the moment the policy wants something else
/// (Eco+ left, the charger plugged in, a new policy chosen).
pub fn switch_still_wanted(d: &crate::state::Daemon, target: Mode) -> bool {
    !d.gpu_switch_auto || wanted_mode(d.gpu_policy, d.on_battery, d.effective().is_eco_plus()) == target
}

/// Clears `GpuSwitching` when the worker thread ends, normally or by a panic.
/// Disarmed once the thread has cleared it itself: a later switch may own the flag by then.
struct ClearSwitching(Shared, bool);

impl Drop for ClearSwitching {
    fn drop(&mut self) {
        if self.1 {
            lock(&self.0).gpu_switching = None;
        }
    }
}

/// Is Eco+ being entered with the dGPU still on in Hybrid, so that the switch to Eco is about to
/// run? Then the thermal-mode (`platform_profile`) write waits until that switch is over: the EC
/// notifies the NVIDIA driver after the write, and an unload that meets the notification
/// deadlocks (see `quiet.rs`).
pub fn eco_switch_ahead(d: &crate::state::Daemon) -> bool {
    if !crate::boot::allowed() || restart_required(&d.root) {
        return false;
    }
    let st = d.gpu_status();
    matches!(st.switcher, Switcher::Asus { .. })
        && st.mode == Mode::Hybrid
        && st.pending.is_none()
        && st.dgpu.is_some()
        && wanted_mode(d.gpu_policy, d.on_battery, true) == Mode::Eco
}

/// How a blocked switch to Eco treats the apps in its way.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// By the rules: browser helpers when the user asked for the switch, every app when the
    /// `CloseGpuApps` setting is on.
    Rules,
    /// The user said "close them" (`CloseGpuApps()`): every app that may be closed.
    Now,
}

/// Start a switch on a worker thread. `policy`: saved once the switch succeeds (user requests).
/// `automatic`: a policy-driven switch, retried while an app holds the GPU.
/// Returns immediately; progress is published through `GpuSwitching` / `GpuMessage`.
pub fn begin(
    conn: zbus::Connection,
    shared: Shared,
    target: Mode,
    policy: Option<Policy>,
    automatic: bool,
) -> Result<(), String> {
    begin_with(conn, shared, target, policy, automatic, Close::Rules)
}

pub fn begin_with(
    conn: zbus::Connection,
    shared: Shared,
    target: Mode,
    policy: Option<Policy>,
    automatic: bool,
    close: Close,
) -> Result<(), String> {
    // The precheck scans /proc: not under the daemon lock.
    let (root, st) = {
        let d = lock(&shared);
        if let Some(t) = d.gpu_switching {
            return Err(format!("already switching to {t}; one moment"));
        }
        (d.root.clone(), d.gpu_status())
    };
    let checked = check(&root, &st, target);
    // Apps in the way that may be closed, and the switch goes ahead once they are.
    let mut victims: Vec<gpu::User> = Vec::new();
    {
        let mut d = lock(&shared);
        if let Some(t) = d.gpu_switching {
            return Err(format!("already switching to {t}; one moment"));
        }
        if let Err(r) = checked {
            // Asked for by the user (Eco, or Eco+ which wants it), or told to close everything.
            let by_user = !automatic || d.effective().is_eco_plus();
            let plan = if r.users.is_empty() {
                None
            } else if close == Close::Now || d.close_gpu_apps {
                gpu::plan_close(&r.users, true)
            } else if by_user {
                gpu::plan_close(&r.users, false)
            } else {
                None
            };
            if let Some(plan) = plan {
                victims = plan;
                d.gpu_blocked = None;
            } else {
                let e = r.text;
                if e == gpu::RESTART_REQUIRED {
                    // Sticky: nothing to wait for, no retry.
                    d.gpu_waiting = false;
                    d.gpu_message = e.clone();
                } else if !r.apps.is_empty() {
                    // Apps hold the dGPU: say which ones. The retry thread keeps trying
                    // (policy-driven attempts); the user hears of each app once.
                    d.gpu_waiting = automatic;
                    d.gpu_message = e.clone();
                    // `CloseGpuApps()` finishes what an explicit request could not.
                    d.gpu_blocked = (!automatic).then_some((target, policy));
                    if by_user {
                        let fresh = d.note_blockers(&r.apps);
                        if !fresh.is_empty() {
                            crate::session::osd("video-card", &gpu::using_text(&fresh), None);
                        }
                    }
                } else if automatic {
                    d.gpu_waiting = e != NEEDS_FRESH_SESSION;
                    d.gpu_message = format!("Waiting to switch to {target}: {e}");
                } else {
                    d.gpu_message = e.clone();
                }
                return Err(e);
            }
        }
        d.gpu_blockers.clear();
        d.gpu_blocked = None;
        d.gpu_switching = Some(target);
        d.gpu_switch_auto = automatic;
        d.gpu_message = if victims.iter().all(|u| u.respawnable) {
            format!("Switching to {target}…")
        } else {
            format!("Closing {}…", gpu::render_apps(&victims).join(", "))
        };
    }
    let worker_conn = conn.clone();
    let worker_shared = shared.clone();
    std::thread::Builder::new()
        .name("gpu-switch".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            // However this thread ends, GpuSwitching must not stay set.
            let mut clear = ClearSwitching(worker_shared.clone(), true);
            zbus::block_on(emit_changed(&worker_conn, &worker_shared));
            let mute = MuteDisplaySwitchKey::new(&root);
            let cancelled = || !switch_still_wanted(&lock(&worker_shared), target);
            if !victims.is_empty() {
                close_apps(&root, &victims);
            }
            let result = switch(&root, &st, target, &cancelled);
            let was_cancelled = result.as_ref().is_err_and(|e| e == quiet::CANCELLED);
            let boot_mux = lock(&worker_shared).boot_mux;
            let fresh = crate::state::Daemon::read_gpu_status(&root, boot_mux);
            {
                let mut d = lock(&worker_shared);
                d.gpu_cache = fresh;
                d.gpu_switching = None;
                clear.1 = false;
                match &result {
                    // Not a failure and not worth a message: the policy moved on.
                    Err(_) if was_cancelled => {
                        d.gpu_waiting = false;
                        d.gpu_message.clear();
                    }
                    Ok(o) => {
                        if let Some(p) = policy {
                            d.gpu_policy = p;
                            d.save();
                        }
                        d.gpu_waiting = false;
                        d.gpu_message = o.message().to_owned();
                    }
                    Err(e) if e == gpu::RESTART_REQUIRED => {
                        d.gpu_waiting = false;
                        d.gpu_message = e.clone();
                    }
                    // The GPU stayed awake: the retry thread tries again (policy switches).
                    Err(e) if e == quiet::BUSY => {
                        d.gpu_waiting = automatic;
                        d.gpu_message = e.clone();
                    }
                    Err(e) => {
                        d.gpu_waiting = automatic && e != NEEDS_FRESH_SESSION;
                        d.gpu_message = format!("Couldn't switch to {target}: {e}");
                    }
                }
                // Eco+ held its thermal-mode write back until the GPU had been switched: now
                // (switched, or not) it may go.
                d.release_thermal();
                if was_cancelled {
                    eprintln!("tspmod: gpu: switch to {target} cancelled: no longer wanted");
                } else {
                    eprintln!("tspmod: gpu: {}", d.gpu_message);
                }
            }
            zbus::block_on(emit_changed(&worker_conn, &worker_shared));
            drop(mute); // restores after a settle time, off the critical path
            if automatic {
                crate::watch::gpu_retry(&worker_conn, &worker_shared);
            }
            // The policy may have changed while this switch ran (Eco+ ended, a plug event): that
            // request found a switch in progress and was dropped. Look again; after a failure the
            // retry thread owns the next attempt.
            if (result.is_ok() || was_cancelled)
                && policy_target(&lock(&worker_shared)).is_some_and(|t| t != target)
            {
                enforce(&worker_conn, &worker_shared);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Close the apps in the way of a switch to Eco (see `closer.rs`). Whatever survives is found
/// again by the switch's own check and reported there.
fn close_apps(root: &SysRoot, users: &[gpu::User]) {
    let victims: Vec<crate::closer::Victim> = users
        .iter()
        .filter(|u| u.closable())
        .filter_map(|u| crate::closer::Victim::of(root, u))
        .collect();
    let names: Vec<String> = victims
        .iter()
        .map(|v| format!("{} ({})", v.name, v.pid))
        .collect();
    eprintln!("tspmod: gpu: closing {}", names.join(", "));
    let left = crate::closer::terminate(
        &crate::closer::Real(root.clone()),
        &victims,
        crate::closer::grace_for(users),
    );
    if !left.is_empty() {
        let names: Vec<&str> = left.iter().map(|v| v.name.as_str()).collect();
        eprintln!("tspmod: gpu: still running: {}", names.join(", "));
    }
}

/// Bring the hardware in line with the policy (power-source change, logout, retry).
pub fn enforce(conn: &zbus::Connection, shared: &Shared) {
    let target = policy_target(&lock(shared));
    match target {
        Some(t) => {
            let _ = begin(conn.clone(), shared.clone(), t, None, true);
            // No switch started (an app holds the GPU, ...): Eco+'s held-back thermal write
            // must not wait for the retry. A running switch releases it itself.
            let mut d = lock(shared);
            if d.gpu_switching.is_none() {
                d.release_thermal();
            }
        }
        None => {
            // Nothing to wait for any more (Eco+ ended, or the GPU is where it should be).
            let mut d = lock(shared);
            if d.gpu_switching.is_none() {
                d.release_thermal();
            }
            if d.gpu_waiting || d.gpu_message.starts_with("Waiting to switch") {
                d.gpu_message.clear();
            }
            d.gpu_waiting = false;
            d.gpu_blockers.clear();
        }
    }
}
