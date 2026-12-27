//! Places each running machine's task, and what it starts, in a transient user systemd scope named
//! `guesthouse-<id>.scope`. The app, a login start and `guesthouse-vm` all come through
//! [`crate::tasks::launch`]. The task waits for its record before starting the daemon, QEMU and
//! helpers, so those children inherit the scope and stay in it after the task ends. Without systemd
//! on the session bus, launch proceeds as usual.
//!
//! systemd stops every unit at once when the PC shuts down, and a scope's stop ends its VM on the
//! spot. A service that starts a machine and shuts it down in its `ExecStop=` has to be done first, so
//! the scope is ordered before it. What a system service starts stays in that service, as no unit of
//! the user's can be ordered against it.

mod dbus;

use crate::context::Context;
use crate::log::write_log;
use crate::machine::valid_id;
use crate::process_stat::Seen;
use dbus::SessionSystemd;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// The guest is asked to shut down for up to 100 seconds, then QEMU is given 20, then 10 for kill.
pub(super) const STOP_USEC: u64 = 130_000_000;
const JOIN_WAIT: Duration = Duration::from_secs(2);
/// Bound how long launch waits for an older scope to finish tearing down, so a stuck stop cannot
/// hold the launch lock for the full [`JOIN_WAIT`].
const DEACTIVATING_WAIT: Duration = Duration::from_millis(500);
const JOIN_POLL: Duration = Duration::from_millis(10);
const CGROUP_ROOTS: [&str; 2] = ["/sys/fs/cgroup/systemd", "/sys/fs/cgroup"];

/// The transient scope this machine's processes live in.
pub fn unit_name(machine_id: &str) -> String {
    format!("guesthouse-{machine_id}.scope")
}

/// Teardown actions stay outside the VM's scope so they never keep a stopping scope alive, revive a
/// finished one, or get signalled by systemd while stopping it.
pub fn enters_scope(action: &str) -> bool {
    !matches!(action, "stop" | "force" | "clean_up")
}

/// Moves a newly spawned task into its machine's systemd scope.
pub trait TaskScope: Send + Sync {
    fn place(&self, context: &Context, pid: u32, machine_id: &str) -> Result<(), String>;
}

/// Real placement through the user's systemd on the session bus.
pub struct SystemdScope;

impl TaskScope for SystemdScope {
    fn place(&self, context: &Context, pid: u32, machine_id: &str) -> Result<(), String> {
        if Seen::now(context, pid).is_none() {
            return Ok(());
        }
        let Some(systemd) = SessionSystemd::connect() else { return Ok(()) };
        let roots = [Path::new(CGROUP_ROOTS[0]), Path::new(CGROUP_ROOTS[1])];
        place_with(context, &systemd, &roots, pid, machine_id)
    }
}

/// Stand-in that leaves processes where they were started, for tests.
pub struct NoScope;

impl TaskScope for NoScope {
    fn place(&self, _context: &Context, _pid: u32, _machine_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Moves `pid` into this machine's scope when `action` belongs there. Errors are logged and never
/// block the task from running.
pub fn place_task(context: &Context, action: &str, pid: u32, machine_id: &str) {
    if !enters_scope(action) || !valid_id(machine_id) {
        return;
    }
    if let Err(error) = context.scope.place(context, pid, machine_id) {
        let _ = write_log(context, &format!("scope: {machine_id}: {error}"));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnitState {
    Missing,
    Present { path: String, active_state: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AttachError {
    /// Older systemd without `AttachProcessesToUnit` (pre-238).
    Unsupported,
    NoSuchUnit,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StartError {
    UnitExists,
    Other(String),
}

pub(super) trait SystemdBackend {
    fn unit_state(&self, unit: &str) -> Result<UnitState, String>;
    /// `before` is the unit that is to be stopped before this one.
    fn start_transient_scope(&self, unit: &str, pid: u32, before: Option<&str>) -> Result<(), StartError>;
    fn attach_process(&self, unit: &str, pid: u32) -> Result<(), AttachError>;
    fn control_group(&self, unit_path: &str) -> Result<String, String>;
    fn reset_failed(&self, unit: &str);
}

struct Placement<'a> {
    context: &'a Context,
    backend: &'a dyn SystemdBackend,
    cgroup_roots: &'a [&'a Path],
    unit: String,
    starter: Option<String>,
    child: Seen,
}

/// Where a task was started, before it's moved.
#[derive(Debug, PartialEq, Eq)]
enum StartedIn {
    SystemService,
    /// A service or scope of the user's own systemd.
    UserUnit(String),
    Elsewhere,
}

enum TeardownResult {
    ChildExited,
    Cleared,
    Active(String),
    Failed,
}

fn place_with(
    context: &Context,
    backend: &dyn SystemdBackend,
    cgroup_roots: &[&Path],
    pid: u32,
    machine_id: &str,
) -> Result<(), String> {
    let Some(child) = Seen::now(context, pid) else { return Ok(()) };
    let starter = match started_in(context, pid) {
        StartedIn::SystemService => return Ok(()),
        StartedIn::UserUnit(unit) => Some(unit),
        StartedIn::Elsewhere => None,
    };
    Placement { context, backend, cgroup_roots, unit: unit_name(machine_id), starter, child }.run()
}

fn started_in(context: &Context, pid: u32) -> StartedIn {
    let path = context.processes.join(pid.to_string()).join("cgroup");
    let Ok(text) = fs::read_to_string(path) else { return StartedIn::Elsewhere };
    text.lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .map(unit_of_group)
        .find(|found| *found != StartedIn::Elsewhere)
        .unwrap_or(StartedIn::Elsewhere)
}

fn unit_of_group(group: &str) -> StartedIn {
    let mut parts = group.split('/').filter(|part| !part.is_empty());
    if group.starts_with("/system.slice/") {
        let service = parts.any(|part| part.ends_with(".service"));
        return if service { StartedIn::SystemService } else { StartedIn::Elsewhere };
    }
    if !parts.any(|part| part.starts_with("user@") && part.ends_with(".service")) {
        return StartedIn::Elsewhere;
    }
    // systemd puts a `_` before a name the kernel could take for a file of its own.
    match parts.find(|part| part.ends_with(".service") || part.ends_with(".scope")) {
        // A machine's own scope, or another's: two of them ordered both ways would be a cycle.
        Some(unit) if unit.starts_with("guesthouse-") && unit.ends_with(".scope") => StartedIn::Elsewhere,
        // The user's systemd itself.
        Some("init.scope") => StartedIn::Elsewhere,
        Some(unit) => StartedIn::UserUnit(unit.strip_prefix('_').unwrap_or(unit).to_owned()),
        None => StartedIn::Elsewhere,
    }
}

impl Placement<'_> {
    fn run(&self) -> Result<(), String> {
        match self.backend.unit_state(&self.unit)? {
            UnitState::Missing => self.start_and_wait(true),
            UnitState::Present { path, active_state } => match active_state.as_str() {
                "active" | "activating" => self.join_and_wait(&path, true),
                "deactivating" | "inactive" => self.after_deactivating(),
                "failed" => {
                    self.backend.reset_failed(&self.unit);
                    self.start_and_wait(false)
                }
                other => Err(format!("{} is in unexpected state {other}", self.unit)),
            },
        }
    }

    fn alive(&self) -> bool {
        self.child.is_alive(self.context)
    }

    fn err_if_alive(&self, error: String) -> Result<(), String> {
        if self.alive() { Err(error) } else { Ok(()) }
    }

    fn wait_out_teardown(&self) -> Result<TeardownResult, String> {
        let end = self.context.clock.now() + DEACTIVATING_WAIT;
        loop {
            if !self.alive() {
                return Ok(TeardownResult::ChildExited);
            }
            let last_state = match self.backend.unit_state(&self.unit)? {
                UnitState::Missing => return Ok(TeardownResult::Cleared),
                UnitState::Present { path, active_state } => match active_state.as_str() {
                    "deactivating" | "inactive" => active_state,
                    "failed" => return Ok(TeardownResult::Failed),
                    "active" | "activating" => return Ok(TeardownResult::Active(path)),
                    other => return Err(format!("{} entered unexpected state {other}", self.unit)),
                },
            };
            if self.context.clock.now() >= end {
                return if last_state == "inactive" {
                    Ok(TeardownResult::Cleared)
                } else {
                    Err(format!("{} is still {last_state}", self.unit))
                };
            }
            self.context.clock.sleep(JOIN_POLL);
        }
    }

    fn after_deactivating(&self) -> Result<(), String> {
        match self.wait_out_teardown()? {
            TeardownResult::ChildExited => Ok(()),
            TeardownResult::Cleared => self.start_and_wait(false),
            TeardownResult::Failed => {
                self.backend.reset_failed(&self.unit);
                self.start_and_wait(false)
            }
            TeardownResult::Active(path) => self.join_and_wait(&path, false),
        }
    }

    fn start_and_wait(&self, allow_retry: bool) -> Result<(), String> {
        match self.backend.start_transient_scope(&self.unit, self.child.pid, self.starter.as_deref()) {
            Ok(()) => self.wait_inside(),
            Err(StartError::UnitExists) if allow_retry => {
                if !self.alive() {
                    return Ok(());
                }
                match self.backend.unit_state(&self.unit)? {
                    UnitState::Missing => self.start_and_wait(false),
                    UnitState::Present { path, active_state } => match active_state.as_str() {
                        "active" | "activating" => self.join_and_wait(&path, false),
                        "deactivating" | "inactive" => self.after_deactivating(),
                        "failed" => {
                            self.backend.reset_failed(&self.unit);
                            self.start_and_wait(false)
                        }
                        other => Err(format!("{} already exists in state {other}", self.unit)),
                    },
                }
            }
            Err(StartError::UnitExists) => self.err_if_alive(format!("{} already exists", self.unit)),
            Err(StartError::Other(error)) => self.err_if_alive(error),
        }
    }

    fn join_and_wait(&self, unit_path: &str, allow_fallback_start: bool) -> Result<(), String> {
        match self.backend.attach_process(&self.unit, self.child.pid) {
            Ok(()) => self.wait_inside(),
            Err(AttachError::Unsupported) => self.join_via_cgroup_procs(unit_path),
            Err(AttachError::NoSuchUnit) if allow_fallback_start => {
                if self.alive() {
                    self.start_and_wait(false)
                } else {
                    Ok(())
                }
            }
            Err(AttachError::NoSuchUnit) => self.err_if_alive(format!("{} disappeared", self.unit)),
            Err(AttachError::Other(error)) => {
                if !self.alive() {
                    return Ok(());
                }
                // The scope may have started deactivating between GetUnit and AttachProcessesToUnit.
                if allow_fallback_start {
                    match self.backend.unit_state(&self.unit) {
                        Ok(UnitState::Missing) => return self.start_and_wait(false),
                        Ok(UnitState::Present { active_state, .. })
                            if matches!(active_state.as_str(), "deactivating" | "inactive") =>
                        {
                            return self.after_deactivating();
                        }
                        _ => {}
                    }
                }
                Err(error)
            }
        }
    }

    fn join_via_cgroup_procs(&self, unit_path: &str) -> Result<(), String> {
        let group = match self.backend.control_group(unit_path) {
            Ok(group) => group,
            Err(error) => return self.err_if_alive(error),
        };
        let procs =
            cgroup_procs(self.cgroup_roots, &group).ok_or_else(|| format!("no cgroup for {}", self.unit))?;
        if let Err(error) = fs::write(&procs, format!("{}\n", self.child.pid)) {
            return self.err_if_alive(error.to_string());
        }
        self.wait_inside()
    }

    fn wait_inside(&self) -> Result<(), String> {
        let end = self.context.clock.now() + JOIN_WAIT;
        loop {
            if inside(self.context, self.child.pid, &self.unit) || !self.alive() {
                return Ok(());
            }
            if let Ok(UnitState::Present { active_state, .. }) = self.backend.unit_state(&self.unit)
                && matches!(active_state.as_str(), "deactivating" | "failed")
            {
                return Err(format!("{} is {active_state}", self.unit));
            }
            if self.context.clock.now() >= end {
                break;
            }
            self.context.clock.sleep(JOIN_POLL);
        }
        if inside(self.context, self.child.pid, &self.unit) || !self.alive() {
            Ok(())
        } else {
            Err(format!("task {} did not enter {}", self.child.pid, self.unit))
        }
    }
}

fn cgroup_procs(roots: &[&Path], group: &str) -> Option<PathBuf> {
    let relative = group.strip_prefix('/')?;
    if relative.is_empty() {
        return None;
    }
    let relative = Path::new(relative);
    if !relative.components().all(|part| matches!(part, Component::Normal(_))) {
        return None;
    }
    for root in roots {
        let path = root.join(relative).join("cgroup.procs");
        if path.exists() {
            return Some(path);
        }
    }
    None
}

fn inside(context: &Context, pid: u32, unit: &str) -> bool {
    let path = context.processes.join(pid.to_string()).join("cgroup");
    let Ok(text) = fs::read_to_string(path) else { return false };
    text.lines()
        .any(|line| line.splitn(3, ':').nth(2).is_some_and(|group| group.split('/').any(|part| part == unit)))
}

#[cfg(test)]
pub mod stand_in {
    use super::TaskScope;
    use crate::context::Context;
    use std::sync::Mutex;

    /// Records every `(pid, machine_id)` asked to enter a scope, without touching D-Bus.
    #[derive(Default)]
    pub struct RecordingScope {
        placed: Mutex<Vec<(u32, String)>>,
        error: Option<String>,
    }

    impl RecordingScope {
        pub fn failing(error: &str) -> Self {
            Self { placed: Mutex::default(), error: Some(error.to_owned()) }
        }

        pub fn placed(&self) -> Vec<(u32, String)> {
            std::mem::take(&mut *self.placed.lock().unwrap())
        }
    }

    impl TaskScope for RecordingScope {
        fn place(&self, _context: &Context, pid: u32, machine_id: &str) -> Result<(), String> {
            self.placed.lock().unwrap().push((pid, machine_id.to_owned()));
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests;
