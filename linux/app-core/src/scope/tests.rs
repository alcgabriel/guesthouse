use super::stand_in::RecordingScope;
use super::*;
use crate::clock::Clock;
use crate::clock::stand_in::Ticking;
use crate::process_stat::stand_in::write_stat;
use crate::testing::{Scratch, scratch_context};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit/guesthouse_2dwin_2escope";

type Hook = Box<dyn Fn(&str, u32) + Send + Sync>;

struct FakeSystemd {
    states: Mutex<VecDeque<Result<UnitState, String>>>,
    default_state: Result<UnitState, String>,
    start_results: Mutex<VecDeque<Result<(), StartError>>>,
    attach_results: Mutex<VecDeque<Result<(), AttachError>>>,
    control_group: Result<String, String>,
    on_start: Option<Hook>,
    on_attach: Option<Hook>,
    calls: Mutex<Vec<String>>,
}

impl FakeSystemd {
    fn new(default_state: UnitState) -> Self {
        Self {
            states: Mutex::default(),
            default_state: Ok(default_state),
            start_results: Mutex::default(),
            attach_results: Mutex::default(),
            control_group: Err("no ControlGroup".to_owned()),
            on_start: None,
            on_attach: None,
            calls: Mutex::default(),
        }
    }

    fn with_states(mut self, states: Vec<UnitState>) -> Self {
        *self.states.get_mut().unwrap() = states.into_iter().map(Ok).collect();
        self
    }

    fn with_start_results(mut self, results: Vec<Result<(), StartError>>) -> Self {
        *self.start_results.get_mut().unwrap() = results.into();
        self
    }

    fn with_attach_results(mut self, results: Vec<Result<(), AttachError>>) -> Self {
        *self.attach_results.get_mut().unwrap() = results.into();
        self
    }

    fn with_control_group(mut self, group: &str) -> Self {
        self.control_group = Ok(group.to_owned());
        self
    }

    fn on_start(mut self, f: impl Fn(&str, u32) + Send + Sync + 'static) -> Self {
        self.on_start = Some(Box::new(f));
        self
    }

    fn on_attach(mut self, f: impl Fn(&str, u32) + Send + Sync + 'static) -> Self {
        self.on_attach = Some(Box::new(f));
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl SystemdBackend for FakeSystemd {
    fn unit_state(&self, unit: &str) -> Result<UnitState, String> {
        self.calls.lock().unwrap().push(format!("state:{unit}"));
        self.states.lock().unwrap().pop_front().unwrap_or_else(|| self.default_state.clone())
    }

    fn start_transient_scope(&self, unit: &str, pid: u32, before: Option<&str>) -> Result<(), StartError> {
        let before = before.map(|starter| format!(":before:{starter}")).unwrap_or_default();
        self.calls.lock().unwrap().push(format!("start:{unit}:{pid}{before}"));
        let result = self.start_results.lock().unwrap().pop_front().unwrap_or(Ok(()));
        if result.is_ok()
            && let Some(hook) = &self.on_start
        {
            hook(unit, pid);
        }
        result
    }

    fn attach_process(&self, unit: &str, pid: u32) -> Result<(), AttachError> {
        self.calls.lock().unwrap().push(format!("attach:{unit}:{pid}"));
        let result = self.attach_results.lock().unwrap().pop_front().unwrap_or(Ok(()));
        if result.is_ok()
            && let Some(hook) = &self.on_attach
        {
            hook(unit, pid);
        }
        result
    }

    fn control_group(&self, unit_path: &str) -> Result<String, String> {
        self.calls.lock().unwrap().push(format!("cgroup:{unit_path}"));
        self.control_group.clone()
    }

    fn reset_failed(&self, unit: &str) {
        self.calls.lock().unwrap().push(format!("reset:{unit}"));
    }
}

fn ticking_context(scratch: &Scratch) -> (Context, Arc<Ticking>) {
    let mut context = scratch_context(scratch);
    let clock = Arc::new(Ticking::default());
    context.clock = clock.clone();
    (context, clock)
}

fn write_cgroup(context: &Context, pid: u32, content: &str) {
    let folder = context.processes.join(pid.to_string());
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("cgroup"), content).unwrap();
}

fn live_child(context: &Context, pid: u32) {
    write_stat(context, pid, 'S', 100);
    write_cgroup(context, pid, "0::/user.slice/other.scope\n");
}

fn move_into_scope(context: &Context) -> impl Fn(&str, u32) + Send + Sync + 'static {
    let proc_dir = context.processes.clone();
    move |unit, pid| {
        fs::write(
            proc_dir.join(pid.to_string()).join("cgroup"),
            format!("0::/user.slice/app.slice/{unit}\n"),
        )
        .unwrap();
    }
}

fn state(active: &str) -> UnitState {
    UnitState::Present { path: UNIT_PATH.into(), active_state: active.into() }
}

#[test]
fn unit_name_matches_machine_id() {
    assert_eq!(unit_name("windows-11"), "guesthouse-windows-11.scope");
    assert_eq!(unit_name("win0"), "guesthouse-win0.scope");
}

#[test]
fn transient_scope_properties_set_delegate_and_omit_slice() {
    let props = super::dbus::transient_scope_properties(4242, None);
    let names: Vec<&str> = props.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, vec!["PIDs", "Delegate", "TimeoutStopUSec"]);
    assert!(!names.contains(&"Slice"));
    assert_eq!(props[0].1, zbus::zvariant::Value::from(vec![4242u32]));
    assert_eq!(props[1].1, zbus::zvariant::Value::from(true));
    assert_eq!(props[2].1, zbus::zvariant::Value::from(STOP_USEC));

    let props = super::dbus::transient_scope_properties(4242, Some("win.service"));
    assert_eq!(props[3], ("Before", zbus::zvariant::Value::from(vec!["win.service".to_owned()])));
}

#[test]
fn teardown_actions_stay_out_of_the_vm_scope() {
    for action in ["start", "restart", "install", "pause", "continue", "resume", "remote_access"] {
        assert!(enters_scope(action), "{action} should enter the scope");
    }
    for action in ["stop", "force", "clean_up"] {
        assert!(!enters_scope(action), "{action} must stay out of the scope");
    }
}

#[test]
fn place_task_filters_actions_and_invalid_ids_and_logs_errors() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let recorder = Arc::new(RecordingScope::default());
    context.scope = recorder.clone();

    for (action, id) in [
        ("stop", "windows-11"),
        ("force", "windows-11"),
        ("clean_up", "windows-11"),
        ("start", "../bad"),
        ("start", ""),
    ] {
        place_task(&context, action, 10, id);
    }
    assert_eq!(recorder.placed(), Vec::new());

    place_task(&context, "start", 15, "windows-11");
    assert_eq!(recorder.placed(), vec![(15, "windows-11".to_owned())]);

    fs::create_dir_all(context.paths.log_file().parent().unwrap()).unwrap();
    context.scope = Arc::new(RecordingScope::failing("bus refused"));
    place_task(&context, "start", 16, "windows-11");
    let log = fs::read_to_string(context.paths.log_file()).unwrap();
    assert!(log.contains("scope: windows-11: bus refused"), "{log}");
}

#[test]
fn starts_a_new_scope_when_none_exists() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 50);

    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![UnitState::Missing])
        .on_start(move_into_scope(&context));

    place_with(&context, &backend, &[], 50, "win").unwrap();
    assert_eq!(backend.calls(), vec!["state:guesthouse-win.scope", "start:guesthouse-win.scope:50"]);
    assert_eq!(clock.now(), Duration::ZERO);
}

/// systemd stops the service first then, so its `ExecStop=` can still ask the guest to shut down.
#[test]
fn a_scope_started_from_a_users_service_stops_after_it() {
    let scratch = Scratch::new();
    let (context, _clock) = ticking_context(&scratch);
    live_child(&context, 50);
    write_cgroup(&context, 50, "0::/user.slice/user-1000.slice/user@1000.service/app.slice/win.service\n");

    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![UnitState::Missing])
        .on_start(move_into_scope(&context));

    place_with(&context, &backend, &[], 50, "win").unwrap();
    assert_eq!(
        backend.calls(),
        vec!["state:guesthouse-win.scope", "start:guesthouse-win.scope:50:before:win.service"]
    );
}

#[test]
fn a_task_of_a_system_service_stays_there() {
    let scratch = Scratch::new();
    let (context, _clock) = ticking_context(&scratch);
    live_child(&context, 50);
    write_cgroup(&context, 50, "0::/system.slice/win.service\n");

    let backend = FakeSystemd::new(UnitState::Missing);
    place_with(&context, &backend, &[], 50, "win").unwrap();
    assert_eq!(backend.calls(), Vec::<String>::new());
}

#[test]
fn the_starter_is_read_from_the_cgroup() {
    let user = "/user.slice/user-1000.slice/user@1000.service";
    let unit = |name: &str| StartedIn::UserUnit(name.to_owned());
    for (group, expected) in [
        (format!("{user}/app.slice/app-guesthouse@1f.service"), unit("app-guesthouse@1f.service")),
        (format!("{user}/app.slice/app-gnome-guesthouse-42.scope"), unit("app-gnome-guesthouse-42.scope")),
        (format!("{user}/app.slice/win.service/inner"), unit("win.service")),
        (format!("{user}/app.slice/_cgroup.win.service"), unit("cgroup.win.service")),
        (format!("{user}/app.slice/guesthouse-win.scope"), StartedIn::Elsewhere),
        (format!("{user}/init.scope"), StartedIn::Elsewhere),
        (user.to_owned(), StartedIn::Elsewhere),
        ("/user.slice/user-1000.slice/session-3.scope".to_owned(), StartedIn::Elsewhere),
        ("/system.slice/system-guesthouse.slice/guesthouse@win.service".to_owned(), StartedIn::SystemService),
        ("/system.slice".to_owned(), StartedIn::Elsewhere),
        ("/".to_owned(), StartedIn::Elsewhere),
    ] {
        assert_eq!(unit_of_group(&group), expected, "{group}");
    }

    // With cgroup v1 beside it, systemd's own line counts, wherever it is.
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    write_cgroup(&context, 50, &format!("3:cpu:/\n1:name=systemd:{user}/app.slice/win.service\n0::/\n"));
    assert_eq!(started_in(&context, 50), unit("win.service"));
    assert_eq!(started_in(&context, 51), StartedIn::Elsewhere);
}

#[test]
fn joins_active_scope_with_attach_processes_to_unit_first() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 51);

    let cgroup_root = scratch.path("cgroup");
    let procs = cgroup_root.join("user.slice/guesthouse-win.scope/cgroup.procs");
    fs::create_dir_all(procs.parent().unwrap()).unwrap();
    fs::write(&procs, "").unwrap();

    let backend = FakeSystemd::new(state("active"))
        .with_control_group("/user.slice/guesthouse-win.scope")
        .on_attach(move_into_scope(&context));

    place_with(&context, &backend, &[cgroup_root.as_path()], 51, "win").unwrap();
    assert_eq!(backend.calls(), vec!["state:guesthouse-win.scope", "attach:guesthouse-win.scope:51"]);
    assert_eq!(fs::read_to_string(&procs).unwrap(), "", "cgroup.procs must not be touched when attach works");
    assert_eq!(clock.now(), Duration::ZERO);
}

#[test]
fn falls_back_to_cgroup_procs_only_when_attach_method_is_missing() {
    let scratch = Scratch::new();
    let (context, _) = ticking_context(&scratch);
    write_stat(&context, 52, 'S', 100);
    write_cgroup(&context, 52, "1:name=systemd:/user.slice/guesthouse-win.scope\n");

    let cgroup_root = scratch.path("cgroup-systemd");
    let procs = cgroup_root.join("user.slice/guesthouse-win.scope/cgroup.procs");
    fs::create_dir_all(procs.parent().unwrap()).unwrap();
    fs::write(&procs, "").unwrap();

    let backend = FakeSystemd::new(state("active"))
        .with_attach_results(vec![Err(AttachError::Unsupported)])
        .with_control_group("/user.slice/guesthouse-win.scope");

    place_with(&context, &backend, &[cgroup_root.as_path()], 52, "win").unwrap();
    assert_eq!(fs::read_to_string(&procs).unwrap(), "52\n");
    assert_eq!(
        backend.calls(),
        vec!["state:guesthouse-win.scope", "attach:guesthouse-win.scope:52", &format!("cgroup:{UNIT_PATH}")]
    );
}

#[test]
fn does_not_fall_back_to_cgroup_procs_on_attach_permission_error() {
    let scratch = Scratch::new();
    let (context, _) = ticking_context(&scratch);
    live_child(&context, 53);

    let cgroup_root = scratch.path("cgroup");
    let procs = cgroup_root.join("user.slice/guesthouse-win.scope/cgroup.procs");
    fs::create_dir_all(procs.parent().unwrap()).unwrap();
    fs::write(&procs, "").unwrap();

    let backend = FakeSystemd::new(state("active"))
        .with_attach_results(vec![Err(AttachError::Other("AccessDenied".into()))])
        .with_control_group("/user.slice/guesthouse-win.scope");

    let err = place_with(&context, &backend, &[cgroup_root.as_path()], 53, "win").unwrap_err();
    assert_eq!(err, "AccessDenied");
    assert_eq!(fs::read_to_string(&procs).unwrap(), "", "must not write cgroup.procs on non-UnknownMethod");
}

#[test]
fn waits_out_brief_deactivating_scope_then_starts_fresh() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 54);

    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![state("deactivating"), state("deactivating"), UnitState::Missing])
        .on_start(move_into_scope(&context));

    place_with(&context, &backend, &[], 54, "win").unwrap();
    assert!(clock.now() < DEACTIVATING_WAIT, "only waited briefly: {:?}", clock.now());
    assert!(backend.calls().iter().any(|call| call == "start:guesthouse-win.scope:54"));
    assert!(!backend.calls().iter().any(|call| call.starts_with("attach:")));
}

#[test]
fn stuck_deactivating_scope_bails_out_before_two_seconds() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 55);

    let backend = FakeSystemd::new(state("deactivating"));
    let err = place_with(&context, &backend, &[], 55, "win").unwrap_err();
    assert!(err.contains("still deactivating"), "{err}");
    assert_eq!(clock.now(), DEACTIVATING_WAIT);
    assert!(clock.now() < JOIN_WAIT);
    assert!(!backend.calls().iter().any(|call| call.starts_with("attach:")));
}

#[test]
fn wait_inside_stops_immediately_when_scope_becomes_deactivating() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 56);

    let backend = FakeSystemd::new(state("deactivating")).with_states(vec![UnitState::Missing]);
    let err = place_with(&context, &backend, &[], 56, "win").unwrap_err();
    assert!(err.contains("deactivating"), "{err}");
    assert_eq!(clock.now(), Duration::ZERO, "must not sleep for 2s once scope is deactivating");
}

#[test]
fn early_exiting_child_returns_immediately_without_stalling() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    write_stat(&context, 57, 'Z', 100);
    let backend = FakeSystemd::new(UnitState::Missing);
    place_with(&context, &backend, &[], 57, "win").unwrap();
    assert!(backend.calls().is_empty());
    assert_eq!(clock.now(), Duration::ZERO);

    live_child(&context, 58);
    let ctx_for_hook = context.clone();
    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![UnitState::Missing])
        .on_start(move |_, pid| write_stat(&ctx_for_hook, pid, 'Z', 100));
    place_with(&context, &backend, &[], 58, "win").unwrap();
    assert_eq!(clock.now(), Duration::ZERO, "zombie child must not wait 2 seconds");
}

#[test]
fn resets_failed_scope_before_starting_fresh() {
    let scratch = Scratch::new();
    let (context, _) = ticking_context(&scratch);
    live_child(&context, 59);

    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![state("failed")])
        .on_start(move_into_scope(&context));

    place_with(&context, &backend, &[], 59, "win").unwrap();
    assert_eq!(
        backend.calls(),
        vec!["state:guesthouse-win.scope", "reset:guesthouse-win.scope", "start:guesthouse-win.scope:59"]
    );
}

#[test]
fn handles_unit_exists_and_missing_unit_races() {
    let scratch = Scratch::new();
    let (context, _) = ticking_context(&scratch);
    live_child(&context, 60);
    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![UnitState::Missing, state("active")])
        .with_start_results(vec![Err(StartError::UnitExists)])
        .on_attach(move_into_scope(&context));
    place_with(&context, &backend, &[], 60, "win").unwrap();
    assert_eq!(
        backend.calls(),
        vec![
            "state:guesthouse-win.scope",
            "start:guesthouse-win.scope:60",
            "state:guesthouse-win.scope",
            "attach:guesthouse-win.scope:60",
        ]
    );

    live_child(&context, 61);
    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![state("active")])
        .with_attach_results(vec![Err(AttachError::NoSuchUnit)])
        .on_start(move_into_scope(&context));
    place_with(&context, &backend, &[], 61, "win").unwrap();
    assert_eq!(
        backend.calls(),
        vec!["state:guesthouse-win.scope", "attach:guesthouse-win.scope:61", "start:guesthouse-win.scope:61"]
    );
}

#[test]
fn attach_error_while_scope_turns_deactivating_waits_and_starts_fresh() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 62);

    let backend = FakeSystemd::new(state("active"))
        .with_states(vec![state("active"), state("deactivating"), UnitState::Missing])
        .with_attach_results(vec![Err(AttachError::Other("unit is deactivating".into()))])
        .on_start(move_into_scope(&context));

    place_with(&context, &backend, &[], 62, "win").unwrap();
    assert!(clock.now() < DEACTIVATING_WAIT);
    assert!(backend.calls().iter().any(|call| call == "start:guesthouse-win.scope:62"));
}

#[test]
fn wait_inside_times_out_for_living_child_that_never_enters_scope() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 63);

    let backend = FakeSystemd::new(state("active")).with_states(vec![UnitState::Missing]);
    let err = place_with(&context, &backend, &[], 63, "win").unwrap_err();
    assert!(err.contains("did not enter guesthouse-win.scope"), "{err}");
    assert_eq!(clock.now(), JOIN_WAIT);
}

#[test]
fn child_exiting_during_deactivating_wait_stops_waiting_at_once() {
    let scratch = Scratch::new();
    let (context, clock) = ticking_context(&scratch);
    live_child(&context, 64);

    struct KillOnSecondState {
        context: Context,
        pid: u32,
        seen: Mutex<usize>,
    }

    impl SystemdBackend for KillOnSecondState {
        fn unit_state(&self, _unit: &str) -> Result<UnitState, String> {
            let mut count = self.seen.lock().unwrap();
            *count += 1;
            if *count >= 2 {
                write_stat(&self.context, self.pid, 'Z', 100);
            }
            Ok(state("deactivating"))
        }
        fn start_transient_scope(
            &self,
            _unit: &str,
            _pid: u32,
            _before: Option<&str>,
        ) -> Result<(), StartError> {
            panic!("should not start after child exited");
        }
        fn attach_process(&self, _unit: &str, _pid: u32) -> Result<(), AttachError> {
            panic!("should not attach to deactivating scope");
        }
        fn control_group(&self, _unit_path: &str) -> Result<String, String> {
            panic!("should not read control group");
        }
        fn reset_failed(&self, _unit: &str) {}
    }

    let backend = KillOnSecondState { context: context.clone(), pid: 64, seen: Mutex::new(0) };
    place_with(&context, &backend, &[], 64, "win").unwrap();
    assert_eq!(clock.now(), JOIN_POLL, "stopped as soon as the child turned zombie");
}

#[test]
fn inside_and_cgroup_procs_validate_paths_strictly() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    write_cgroup(&context, 70, "0::/user.slice/app.slice/guesthouse-win-2.scope\n");
    assert!(!inside(&context, 70, "guesthouse-win.scope"));
    assert!(inside(&context, 70, "guesthouse-win-2.scope"));

    let root = scratch.path("cgroup");
    let procs = root.join("user.slice/guesthouse-win.scope/cgroup.procs");
    fs::create_dir_all(procs.parent().unwrap()).unwrap();
    fs::write(&procs, "").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    assert_eq!(cgroup_procs(&[root.as_path()], "/"), None);
    assert_eq!(cgroup_procs(&[root.as_path()], "user.slice/guesthouse-win.scope"), None);
    assert_eq!(cgroup_procs(&[root.as_path()], "/user.slice/../cgroup.procs"), None);
    assert_eq!(cgroup_procs(&[root.as_path()], "/user.slice/guesthouse-win.scope"), Some(procs));
}
