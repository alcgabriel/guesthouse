//! `--wait` and `--desktop`: how they are read, and what is waited for.

use super::cp_tests::parse_cp;
use super::exec_io_tests::spawn_one_shot_v2_broker;
use super::exec_tests::{fast_options, parse_exec, strings};
use super::*;
use crate::guest_exec::ExecOptions;
use crate::guest_exec::connect::WAIT_FOR;
use crate::headless::args::parse;
use crate::headless::awaited::AwaitedConnector;
use crate::headless::exec::{ExecMode, connector_for, execute};
use crate::process_stat::stand_in::write_stat;
use crate::processes::stand_in::fake_process;
use crate::tasks::{TaskRecord, write_task};
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use serde_json::{Value, json};
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::{Duration, Instant};

fn usage(args: &[&str]) -> String {
    match parse(&strings(args)) {
        Err(Problem::Usage(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    }
}

#[test]
fn a_wait_may_have_a_time_and_never_takes_a_name_for_one() {
    for (words, wait) in [
        (&["exec", "work", "--", "a"][..], None),
        (&["exec", "work", "--wait", "--", "a"], Some(WAIT_FOR)),
        (&["exec", "--wait", "work", "--", "a"], Some(WAIT_FOR)),
        (&["exec", "--wait", "3080-test", "--", "a"], Some(WAIT_FOR)),
        (&["exec", "--wait", "30s", "work", "--", "a"], Some(Duration::from_secs(30))),
        (&["exec", "work", "--wait", "1m30s", "--json", "--", "a"], Some(Duration::from_secs(90))),
        (&["exec", "work", "--", "a", "--wait", "5s"], None),
    ] {
        let words = strings(words);
        assert_eq!(parse_exec(&words).wait, wait, "{words:?}");
    }
    assert_eq!(WAIT_FOR, Duration::from_secs(120));
    for (words, why) in [
        (&["exec", "work", "--wait", "30x", "--", "a"][..], "30x is not a valid wait"),
        (&["exec", "work", "--wait", "0", "--", "a"], "wait must be greater than zero"),
        (&["exec", "work", "--wait", "--wait", "5s", "--", "a"], "only once"),
        (&["exec", "work", "--wait=5s", "--", "a"], "exec takes --wait or --wait DURATION"),
        (&["cp", "a", "work:/b", "--wait", "30x"], "30x is not a valid wait"),
        (&["cp", "a", "work:/b", "--wait", "--wait"], "only once"),
        (&["cp", "a", "work:/b", "--wait=5s"], "cp takes --wait or --wait DURATION"),
    ] {
        assert!(usage(words).contains(why), "{words:?}: {}", usage(words));
    }
    for (words, wait) in [
        (&["cp", "a", "work:/b"][..], None),
        (&["cp", "--wait", "a", "work:/b"], Some(WAIT_FOR)),
        (&["cp", "--wait", "work:/b", "2.txt"], Some(WAIT_FOR)),
        (&["cp", "--wait", "5m", "a", "work:/b"], Some(Duration::from_secs(300))),
        (&["cp", "a", "work:/b", "--wait", "10s", "--json"], Some(Duration::from_secs(10))),
        (&["cp", "--wait", "--", "10s", "work:/b"], Some(WAIT_FOR)),
    ] {
        assert_eq!(parse_cp(&strings(words)).wait, wait, "{words:?}");
    }
}

#[test]
fn the_desktop_and_admin_rights_dont_go_together() {
    let words = strings(&["exec", "work", "--desktop", "--", "a", "--admin"]);
    let request = parse_exec(&words);
    assert!(request.desktop && !request.admin && request.to_open().unwrap().desktop);
    let words = strings(&["exec", "work", "--", "a", "--desktop"]);
    assert!(!parse_exec(&words).to_open().unwrap().desktop);
    assert!(
        usage(&["exec", "work", "--admin", "--desktop", "--", "a"])
            .contains("--desktop or --admin, not both")
    );
    assert!(usage(&["exec", "work", "--desktop=1", "--", "a"]).contains("--desktop takes no value"));
}

/// Has a VM of the machine run in the first slot.
fn mark_running(context: &Context, machine: &Machine) {
    let folder = context.run_folder(None);
    fs::create_dir_all(&folder).unwrap();
    let monitor = format!("unix:{}/qmp.sock,server=on", folder.display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, 40, &[&context.paths.qemu.display().to_string(), "-qmp", &monitor, &disk], &[], "");
}

/// What `exec --wait` of this long comes to, and how long it takes.
fn exec(context: &Context, machine: &Machine, wait: Duration) -> (Value, Duration) {
    let words = strings(&["exec", "work", "--json", "--", "a"]);
    let options = ExecOptions { wait: Some(wait), ..fast_options() };
    let find = |machine| connector_for(context.clone(), machine, options.cancel.clone());
    let connector = AwaitedConnector::new(context, machine.clone(), find);
    let (mut out, begun) = (Vec::new(), Instant::now());
    execute(&connector, &parse_exec(&words), ExecMode::Json { out: &mut out, limit: 1000 }, &options)
        .unwrap();
    (serde_json::from_slice(&out).unwrap(), begun.elapsed())
}

const LONG: Duration = Duration::from_secs(60);
const AT_ONCE: Duration = Duration::from_secs(5);

fn one_called_work(scratch: &Scratch, change: impl FnOnce(&mut Machine)) -> Context {
    let context = scratch_context(scratch);
    let mut machine = make(&context, "work", "Office PC", Kind::Plain);
    change(&mut machine);
    machine.save(&context).unwrap();
    context
}

fn machine_of(scratch: &Scratch, change: impl FnOnce(&mut Machine)) -> (Context, Machine) {
    let context = one_called_work(scratch, change);
    let machine = find(&context, "work").unwrap();
    (context, machine)
}

#[test]
fn a_machine_that_is_off_or_has_no_agent_isnt_waited_for() {
    let scratch = Scratch::new();
    for linux_gpu in [false, true] {
        let (context, machine) = machine_of(&scratch, |machine| machine.linux_gpu = linux_gpu);
        let (said, took) = exec(&context, &machine, LONG);
        assert_eq!(
            (&said["error"], &said["message"]),
            (&json!("vm_not_running"), &json!("Office PC is not running."))
        );
        assert!(took < AT_ONCE, "{took:?}");
    }
    let (context, machine) = machine_of(&scratch, |_| ());
    mark_running(&context, &machine);
    let (said, took) = exec(&context, &machine, LONG);
    assert_eq!(said["error"], "agent_unreachable");
    assert!(said["message"].as_str().unwrap().contains("No guest agent is available"), "{said}");
    assert!(took < AT_ONCE, "{took:?}");
}

/// From the start's first moment on, with no VM yet and then one without an agent.
#[test]
fn a_machine_that_starts_is_waited_for_until_its_agent_is_there() {
    let scratch = Scratch::new();
    let (context, machine) = machine_of(&scratch, |machine| machine.linux_gpu = true);
    context.make_run_folder(None).unwrap();
    let task =
        |pid| TaskRecord { action: "start".into(), machine: machine.id.clone(), pid, ..Default::default() };
    // A task is alive for as long as its process is one of the app's own.
    fake_process(&context, 79, &[&context.paths.binary("guesthouse-task").display().to_string()], &[], "");
    write_task(&context, None, &task(79)).unwrap();
    let (said, _) = exec(&context, &machine, Duration::from_millis(100));
    assert_eq!(
        (&said["error"], &said["message"]),
        (&json!("vm_not_running"), &json!("Office PC is starting."))
    );

    let begun = Instant::now();
    let starts = {
        let (context, machine) = (context.clone(), machine.clone());
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            mark_running(&context, &machine);
            write_task(&context, None, &TaskRecord::default()).unwrap();
            thread::sleep(Duration::from_millis(700));
            spawn_one_shot_v2_broker(&context.run_folder(None).join(AGENT_SOCKET_NAME)).join().unwrap();
        })
    };
    let (said, _) = exec(&context, &machine, LONG);
    assert_eq!((&said["error"], &said["exit_code"]), (&Value::Null, &json!(0)), "{said}");
    assert!(begun.elapsed() >= Duration::from_secs(1));
    starts.join().unwrap();
}

#[test]
fn a_machine_that_is_turned_off_meanwhile_ends_the_wait() {
    let scratch = Scratch::new();
    let (context, machine) = machine_of(&scratch, |machine| machine.linux_gpu = true);
    mark_running(&context, &machine);
    let processes = context.processes.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        fs::remove_dir_all(processes.join("40")).unwrap();
    });
    let (said, took) = exec(&context, &machine, LONG);
    assert_eq!(said["error"], "vm_not_running", "{said}");
    assert!(took < AT_ONCE, "{took:?}");
}

/// Started again, it may be another machine by now, or be there for something else.
#[test]
fn another_run_of_the_machine_is_never_asked() {
    let scratch = Scratch::new();
    let (context, machine) = machine_of(&scratch, |machine| machine.linux_gpu = true);
    mark_running(&context, &machine);
    let again = context.clone();
    let anew = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        write_stat(&again, 40, 'S', 777_777);
        let listener = UnixListener::bind(again.run_folder(None).join(AGENT_SOCKET_NAME)).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    });
    let (said, took) = exec(&context, &machine, LONG);
    assert_eq!(said["error"], "vm_not_running", "{said}");
    assert!(said["message"].as_str().unwrap().contains("Nothing was started"), "{said}");
    assert!(took < AT_ONCE, "{took:?}");
    let listener = anew.join().unwrap();
    while let Ok((mut peer, _)) = listener.accept() {
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(std::io::Read::read(&mut peer, &mut [0; 64]).unwrap(), 0, "nothing was sent to it");
    }
}
