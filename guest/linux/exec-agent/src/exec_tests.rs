//! Real programs in real cgroups. Where none can be made, only the refusals are tested.

use super::*;
use crate::cgroup::tests::{Pretend, can_make_groups};
use crate::test_host::{Host, exec_open};
use guesthouse_guest_exec::{ClientEvent, INITIAL_CREDIT, OpenKind};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, thread};

/// Runs commands as the tests' own user, or as one that every system has if that is root.
fn runner() -> Runner {
    Runner::new(None, (sys::effective_uid() == 0).then(|| "daemon".to_owned()))
}

fn host_with(runner: Runner, max_streams: u32) -> Host {
    Host::new(max_streams, move |ticket, open| runner.serve(ticket, &open))
}

/// Real programs in a pretend cgroup, so they run everywhere, and `before` each something else may.
fn host_in(group: &Pretend, before: impl Fn(&Ticket) + Send + Sync + 'static) -> Host {
    let (runner, group) = (runner(), group.opener());
    Host::new(4, move |ticket, open| {
        before(&ticket);
        runner.serve_in(Ok(group()), ticket, &open, Instant::now());
    })
}

/// `None` where no command can run.
fn host() -> Option<Host> {
    can_make_groups().then(|| host_with(runner(), 4))
}

fn sh(host: &mut Host, script: &str, timeout_ms: Option<u64>) -> u32 {
    host.open(&OpenKind::Exec(ExecOpen { timeout_ms, ..exec_open("sh", &["-c", script]) }))
}

fn is_alive(pid: &str) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // A zombie that its new parent didn't bury yet runs no more.
    stat.rsplit(") ").next().is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['Z', 'X']))
}

/// The numbers a script printed, which must all be there and all be over.
fn assert_all_dead(output: &[u8], count: usize) {
    let output = String::from_utf8(output.to_vec()).unwrap();
    let pids: Vec<_> = output.split_ascii_whitespace().filter(|word| word.parse::<u32>().is_ok()).collect();
    assert_eq!(pids.len(), count, "{output:?}");
    for pid in pids {
        assert!(!is_alive(pid), "{pid} is still alive");
    }
}

#[test]
fn exit_codes_and_both_outputs_arrive() {
    let Some(mut host) = host() else { return };
    for code in [0, 7, 122, 123, 255] {
        let stream_id = sh(&mut host, &format!("echo out; echo err >&2; exit {code}"), None);
        let (said, result) = host.finish_exec(stream_id);
        assert_eq!((said.stdout, said.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
        assert_eq!((result.exit_code, result.error, result.message), (Some(code), None, None));
        assert!(!result.killed_children);
    }
    let stream_id = sh(&mut host, "kill -9 $$", None);
    assert_eq!(host.finish_exec(stream_id).1.exit_code, Some(137));
}

#[test]
fn arguments_arrive_as_they_were_given() {
    let Some(mut host) = host() else { return };
    let args = ["", "a b", "\"q\" 'q'", "back\\slash\\", "$HOME `id` *", "zoë 日本 🦀", "\n"];
    let stream_id = host.exec("printf", &[&["%s\\0"][..], &args].concat());
    let (said, _) = host.finish_exec(stream_id);
    assert_eq!(said.stdout, args.map(|arg| format!("{arg}\0")).concat().into_bytes());
}

#[test]
fn a_command_has_its_own_environment_and_folder_and_no_input() {
    let Some(mut host) = host() else { return };
    let open = ExecOpen {
        cwd: Some("/usr".to_owned()),
        env: vec![("HOME".to_owned(), "/x y".to_owned()), ("TOKEN".to_owned(), "é=".to_owned())],
        ..exec_open(
            "sh",
            &["-c", "pwd; echo \"$HOME|$TOKEN|${USER:+set}|${CARGO_HOME-none}\"; cat; ls /proc/self/fd"],
        )
    };
    let stream_id = host.open(&OpenKind::Exec(open));
    let (said, result) = host.finish_exec(stream_id);
    // 3 is the folder that `ls` itself reads.
    assert_eq!(String::from_utf8(said.stdout).unwrap(), "/usr\n/x y|é=|set|none\n0\n1\n2\n3\n");
    assert_eq!(result.exit_code, Some(0));
}

#[test]
fn what_cant_start_says_why() {
    let Some(mut host) = host() else { return };
    let cases = [
        (exec_open("/no/such/program", &[]), "the command can't be started: No such file"),
        (exec_open("", &[]), "the command can't be started"),
        (exec_open("a\0b", &[]), "the command can't be started"),
        (ExecOpen { cwd: Some("/no/such/folder".to_owned()), ..exec_open("true", &[]) }, "in that folder"),
        (
            ExecOpen { env: vec![("A=B".to_owned(), "secret".to_owned())], ..exec_open("true", &[]) },
            "environment",
        ),
    ];
    for (open, why) in cases {
        let stream_id = host.open(&OpenKind::Exec(open));
        let (_, result) = host.finish_exec(stream_id);
        let message = result.message.unwrap();
        assert_eq!((result.exit_code, result.error), (None, Some(ExecError::StartFailed)));
        assert!(message.contains(why) && !message.contains("secret"), "{message}");
    }
}

#[test]
fn without_a_cgroup_nothing_starts() {
    let marker = std::env::temp_dir().join(format!("exec-agent-{}-started", std::process::id()));
    let mut host = host_with(Runner::new(Some("/sys/fs/cgroup/no-such-group".into()), None), 1);
    let stream_id = host.exec("touch", &[marker.to_str().unwrap()]);
    let (_, result) = host.finish_exec(stream_id);
    assert_eq!(result.error, Some(ExecError::StartFailed));
    assert!(result.message.unwrap().contains("cgroup"));
    assert!(!marker.exists());
}

/// Its own number, a child's, and that of a grandchild with a session of its own.
const TREE: &str = "sleep 600 & echo $! $$; setsid sh -c 'echo $$; exec sleep 600' & ";

#[test]
fn a_time_limit_ends_the_whole_tree_and_keeps_its_output() {
    let Some(mut host) = host() else { return };
    let stream_id = sh(&mut host, &format!("{TREE} wait"), Some(500));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::Timeout)));
    assert!(result.killed_children && result.duration_ms >= 500, "{result:?}");
    assert_all_dead(&said.stdout, 3);
}

#[test]
fn a_cancel_ends_the_whole_tree() {
    let Some(mut host) = host() else { return };
    let stream_id = sh(&mut host, &format!("{TREE} wait"), None);
    std::thread::sleep(Duration::from_millis(500));
    host.cancel(stream_id);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::Cancelled)));
    assert_all_dead(&said.stdout, 3);
}

#[test]
fn what_a_command_leaves_behind_is_ended_and_told() {
    let Some(mut host) = host() else { return };
    let stream_id = sh(&mut host, &format!("{TREE} sleep 0.3; exit 5"), None);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error, result.killed_children), (Some(5), None, true));
    assert_all_dead(&said.stdout, 3);
}

#[test]
fn a_command_that_cleans_up_isnt_said_to_have_left_anything() {
    let Some(mut host) = host() else { return };
    for _ in 0..50 {
        let stream_id = sh(&mut host, "true | true & true & wait; true | cat", None);
        let (_, result) = host.finish_exec(stream_id);
        assert_eq!((result.exit_code, result.killed_children), (Some(0), false));
    }
}

#[test]
fn all_output_comes_before_the_result_however_slow_its_reader() {
    let Some(mut host) = host() else { return };
    let length = INITIAL_CREDIT as usize + 50_000;
    let stream_id = sh(&mut host, &format!("head -c {length} /dev/zero"), Some(1000));
    host.use_up_credit(stream_id);
    // The command is long done, and its time is up, but the rest is still in the pipe.
    std::thread::sleep(Duration::from_millis(1500));
    host.grant(stream_id, INITIAL_CREDIT as usize);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((said.stdout.len(), result.exit_code, result.message), (50_000, Some(0), None));
}

#[test]
fn a_result_needs_no_credit() {
    let Some(mut host) = host() else { return };
    let stream_id = sh(&mut host, &format!("head -c {INITIAL_CREDIT} /dev/zero; exit 3"), None);
    host.use_up_credit(stream_id);
    assert!(matches!(host.next_event(), ClientEvent::Result { .. }));

    let stream_id = sh(&mut host, "cat /dev/zero", Some(300));
    host.use_up_credit(stream_id);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((said.stdout.len(), result.error), (0, Some(ExecError::Timeout)));
    assert_eq!(result.message.as_deref(), Some(OUTPUT_LEFT_OUT));
}

#[test]
fn a_cancel_ends_the_wait_for_a_reader_that_stands_still() {
    let Some(mut host) = host() else { return };
    let length = INITIAL_CREDIT + 10;
    let stream_id = sh(&mut host, &format!("head -c {length} /dev/zero"), None);
    host.use_up_credit(stream_id);
    std::thread::sleep(Duration::from_millis(200));
    host.cancel(stream_id);
    let (_, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::Cancelled)));
}

#[test]
fn a_host_that_goes_leaves_no_process() {
    let Some(mut host) = host() else { return };
    let stream_id = sh(&mut host, &format!("{TREE} echo done; wait"), None);
    let mut said = Vec::new();
    // Three numbers and a word, in any order.
    while said.split(u8::is_ascii_whitespace).filter(|word| !word.is_empty()).count() < 4 {
        match host.next_event() {
            ClientEvent::Stdout { stream_id: from, bytes } if from == stream_id => said.extend(bytes),
            event => panic!("this is no output: {event:?}"),
        }
    }
    host.hang_up().unwrap();
    assert_all_dead(&said, 3);
}

#[test]
fn a_command_that_was_cancelled_before_it_started_never_does() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |ticket| {
        while ticket.control().stopped().is_none() {
            sys::wait(&[ticket.control().wake.as_fd()], None);
        }
    });
    let stream_id = host.exec("echo", &["started"]);
    host.cancel(stream_id);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::Cancelled)));
    assert!(said.stdout.is_empty() && !group.was_joined(), "a process was made");
}

#[test]
fn a_command_whose_time_is_up_before_it_started_never_does() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let stream_id = sh(&mut host, "echo started", Some(0));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::Timeout)));
    assert!(said.stdout.is_empty() && !group.was_joined(), "a process was made");
    // One that has time does, so the look above is one that sees it.
    let stream_id = sh(&mut host, "echo started", Some(20_000));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((said.stdout, result.exit_code), (b"started\n".to_vec(), Some(0)));
    assert!(group.was_joined());
}

#[test]
fn a_command_that_cant_be_ended_is_no_success_and_ends_the_connection() {
    let group = Pretend::new(true);
    let mut host = host_in(&group, |_| {});
    let stream_id = sh(&mut host, "echo out; exit 0", None);
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!(said.stdout, b"out\n");
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::ConnectionLost)));
    assert_eq!(result.message.as_deref(), Some(NOT_ALL_ENDED));
    // The host can't go on here, but the agent does until the processes are gone.
    assert_eq!(host.next_event_or_end(), None);
    assert!(!host.has_agent_ended());
    group.set_populated(false);
    assert!(host.agent_end().is_err());
}

#[test]
fn a_new_session_isnt_answered_over_a_command_that_cant_be_ended() {
    let group = Pretend::new(true);
    let mut host = host_in(&group, |_| {});
    // The pretend cgroup doesn't kill it, so it ends by itself some time after the test.
    host.exec("sleep", &["30"]);
    host.say_hello();
    // Not a frame that means anything, and then the end.
    assert_eq!(host.next_event_or_end(), None);
    // It is never gone, and the agent says so.
    assert!(host.agent_end().is_err());
}

#[test]
fn the_others_hear_that_the_connection_ends_with_a_command_that_cant_be_ended() {
    let (stuck, fine) = (Pretend::new(true), Pretend::new(false));
    let (runner, stuck_group, fine_group) = (runner(), stuck.opener(), fine.opener());
    let mut host = Host::new(2, move |ticket, open| {
        let group = if open.command == "true" { stuck_group() } else { fine_group() };
        runner.serve_in(Ok(group), ticket, &open, Instant::now());
    });
    let other = host.exec("sleep", &["8"]);
    let stuck = host.exec("true", &[]);
    let mut ended = Vec::new();
    while let Some(event) = host.next_event_or_end() {
        let ClientEvent::Result { stream_id, result } = event else { panic!("{event:?}") };
        assert_eq!(result.error(), Some(ExecError::ConnectionLost));
        ended.push(stream_id);
    }
    assert_eq!(ended, [stuck, other]);
}

/// A file that may be run, in a folder of its own.
fn program(name: &str, text: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("exec-agent-{}-{name}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    let path = folder.join(name);
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_file_the_kernel_cant_run_isnt_given_to_a_shell() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let path = program("no-first-line", "echo PWNED\n");
    let folder = path.parent().unwrap().to_str().unwrap().to_owned();
    let by_path = exec_open(path.to_str().unwrap(), &[]);
    let by_name = ExecOpen {
        env: vec![("PATH".to_owned(), format!("{folder}:/usr/bin"))],
        ..exec_open("no-first-line", &[])
    };
    let by_folder = ExecOpen { cwd: Some(folder.clone()), ..exec_open("./no-first-line", &[]) };
    for open in [by_path, by_name, by_folder] {
        let stream_id = host.open(&OpenKind::Exec(open));
        let (said, result) = host.finish_exec(stream_id);
        assert_eq!((result.exit_code, result.error), (None, Some(ExecError::StartFailed)));
        assert!(said.stdout.is_empty() && said.stderr.is_empty(), "{said:?}");
        let message = result.message.unwrap();
        assert!(message.contains("Exec format error"), "{message}");
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_command_is_found_in_its_own_search_path_and_runs_with_its_first_line() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let path = program("with-first-line", "#!/bin/sh\necho \"$0 $1\"\n");
    let folder = path.parent().unwrap().to_str().unwrap().to_owned();
    // The first isn't there, and in the second is a folder of that name.
    let other = std::env::temp_dir().join(format!("exec-agent-{}-other", std::process::id()));
    fs::create_dir_all(other.join("with-first-line")).unwrap();
    let search_path = format!("/no/such/folder:{}:{folder}", other.display());
    let open = ExecOpen {
        env: vec![("PATH".to_owned(), search_path)],
        ..exec_open("with-first-line", &["an argument"])
    };
    let stream_id = host.open(&OpenKind::Exec(open));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!(result.exit_code, Some(0), "{result:?}");
    assert_eq!(String::from_utf8(said.stdout).unwrap(), format!("{} an argument\n", path.display()));
    fs::remove_dir_all(folder).unwrap();
    fs::remove_dir_all(other).unwrap();
}

#[test]
fn a_program_starts_with_no_signal_blocked_and_a_broken_pipe_ending_it() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let stream_id = host.exec("grep", &["-E", "^Sig(Blk|Ign)", "/proc/self/status"]);
    let (said, _) = host.finish_exec(stream_id);
    let said = String::from_utf8(said.stdout).unwrap();
    let masks: Vec<_> = said.split_ascii_whitespace().skip(1).step_by(2).collect();
    let [blocked, ignored] = masks[..] else { panic!("{said}") };
    assert_eq!(u64::from_str_radix(blocked, 16).unwrap(), 0, "{said}");
    assert_eq!(u64::from_str_radix(ignored, 16).unwrap() >> (libc::SIGPIPE - 1) & 1, 0, "{said}");
}

/// Set for a test that has a process of its own.
const ALONE: &str = "GUESTHOUSE_TEST_ALONE";

/// Only root can become someone else, so this is for a run in a container, as its root. It has a process
/// of its own, as the C library interrupts every thread of one whose user it changes.
#[test]
fn a_command_is_its_user_and_nothing_of_root_while_other_threads_are_busy_with_theirs() {
    if sys::effective_uid() != 0 {
        eprintln!("left out, as this isn't root");
        return;
    }
    if std::env::var_os(ALONE).is_none() {
        let name = thread::current().name().unwrap().to_owned();
        let mut alone = std::process::Command::new(std::env::current_exe().unwrap());
        let said = alone.args(["--exact", &name]).env(ALONE, "1").output().unwrap();
        let output = String::from_utf8_lossy(&said.stdout);
        assert!(said.status.success() && output.contains("1 passed"), "{output}");
        return;
    }
    let user = sys::user_by_name("daemon").unwrap().unwrap();
    let mut groups = sys::groups_of(&user).unwrap();
    groups.sort_unstable();
    let groups: Vec<_> = groups.iter().map(u32::to_string).collect();
    let four = |number: u32| vec![number.to_string(); 4].join(" ");
    let expected =
        format!("Uid: {}\nGid: {}\nGroups: {}\n", four(user.uid), four(user.gid), groups.join(" "));

    let done = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = (0..2)
        .map(|_| {
            let done = done.clone();
            thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    sys::tests::change_nothing_in_all_threads();
                }
            })
        })
        .collect();
    let pretend = Pretend::new(false);
    let (runner, group) = (runner(), pretend.opener());
    let mut host = Host::new(4, move |ticket, open| {
        runner.serve_in(Ok(group()), ticket, &open, Instant::now());
    });
    for _ in 0..100 {
        let stream_id = host.exec("grep", &["-E", "^(Uid|Gid|Groups)", "/proc/self/status"]);
        let (said, result) = host.finish_exec(stream_id);
        assert_eq!(result.exit_code, Some(0), "{result:?}");
        let said = String::from_utf8(said.stdout).unwrap();
        let said = said.replace('\t', " ").replace(":  ", ": ").replace(" \n", "\n");
        assert_eq!(said, expected);
    }
    done.store(true, Ordering::Relaxed);
    busy.into_iter().for_each(|thread| thread.join().unwrap());
}

#[test]
fn an_unprivileged_command_runs_as_a_user_who_isnt_root() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let open = ExecOpen { unprivileged: true, ..exec_open("id", &["-u"]) };
    let stream_id = host.open(&OpenKind::Exec(open));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (Some(0), None), "{result:?}");
    assert_ne!(said.stdout, b"0\n");
}

#[test]
fn an_unprivileged_command_with_admin_rights_is_refused_before_it_starts() {
    let group = Pretend::new(false);
    let mut host = host_in(&group, |_| {});
    let open = ExecOpen { admin: true, unprivileged: true, ..exec_open("echo", &["ran"]) };
    let stream_id = host.open(&OpenKind::Exec(open));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::PermissionDenied)));
    assert!(said.stdout.is_empty() && !result.message.unwrap().is_empty());
}

#[test]
fn only_an_unprivileged_command_hears_that_root_was_the_reason() {
    let unprivileged = ExecOpen { unprivileged: true, ..exec_open("id", &[]) };
    let is_root = || NoAccount::IsRoot("the user toor is root by another name".to_owned());
    let denied = no_account(&unprivileged, is_root());
    assert_eq!(denied.error, ExecError::PermissionDenied);
    assert!(denied.why.contains("toor"));
    assert_eq!(no_account(&exec_open("id", &[]), is_root()).error, ExecError::StartFailed);
    let nobody = NoAccount::Other("there is no user ana in this guest".to_owned());
    assert_eq!(no_account(&unprivileged, nobody).error, ExecError::StartFailed);
}

/// Only for an agent that runs as root in a system where somebody called toor has root's number too.
#[test]
fn a_root_agent_runs_nothing_for_a_user_with_roots_number() {
    let is_there = matches!(sys::user_by_name("toor"), Ok(Some(user)) if user.uid == 0);
    if sys::effective_uid() != 0 || !is_there {
        return;
    }
    let group = Pretend::new(false);
    let opener = group.opener();
    let mut host = Host::new(4, move |ticket, open| {
        let runner = Runner::new(None, Some("toor".to_owned()));
        runner.serve_in(Ok(opener()), ticket, &open, Instant::now());
    });
    for (unprivileged, error) in [(true, ExecError::PermissionDenied), (false, ExecError::StartFailed)] {
        let stream_id = host.open(&OpenKind::Exec(ExecOpen { unprivileged, ..exec_open("id", &[]) }));
        let (said, result) = host.finish_exec(stream_id);
        assert_eq!((result.exit_code, result.error), (None, Some(error)));
        assert!(said.stdout.is_empty());
    }
}
