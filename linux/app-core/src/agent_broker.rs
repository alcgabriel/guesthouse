//! Host-side lifecycle and bridge loop for `guesthouse-agent-broker`.
//!
//! Connects to the hypervisor's `agent-guest.sock` (`com.ruxn.guesthouse.agent.v2`) and serves the
//! multi-client `agent.sock` (`0600`, VM owner only). If the guest agent has not started yet or is
//! a legacy TCP-only guest, the bridge retries quietly until stopped. It also ends once the VM it was
//! connected to is gone, as nothing here is told when a plain machine's guest turns itself off. Every
//! start makes a new one.

use crate::context::Context;
use crate::daemon::detached;
use crate::monitor::MAIN_SOCKET;
use crate::own_socket::{self, Full};
use crate::paths::notes_beside;
use crate::processes::verified_noted_pid;
use crate::vm_args::AGENT_V2_SOCKET;
use crate::vm_control::run_state_in;
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_agent_broker::{Broker, BrokerConfig, GuestRuns};
use guesthouse_jail::launch::start_time;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::retry_on_intr;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const PROGRAM: &str = "guesthouse-agent-broker";
pub const CLIENT_SOCKET: &str = "agent.sock";
pub const PID_FILE: &str = "agent-broker.pid";

const PROC: &str = "/proc";
const CONNECT_RETRY: Duration = Duration::from_millis(250);
const HANDSHAKE_RETRY: Duration = Duration::from_millis(500);
const ALIVE_POLL: Duration = Duration::from_millis(100);
/// How long a broker has to end when it is told to, for which it takes less than half a second.
const END_WAIT: Timespec = Timespec { tv_sec: 3, tv_nsec: 0 };
/// How long nothing has to listen at a socket that was connected to before its VM counts as gone.
const VM_GONE_AFTER: Duration = Duration::from_secs(3);

/// Bridges `guest_socket` (`agent-guest.sock`) to the multi-client `client_socket` (`agent.sock`)
/// until `stop` becomes true, `guest_socket`'s parent directory disappears, or the VM that listened
/// there is gone. It never goes through a link to another VM's socket. A guest that doesn't answer the HELLO in
/// time gets another on a new connection, for as long as that takes: its agent may start late, or have lost the
/// first one with an end of its own.
pub fn run_bridge(guest_socket: &Path, client_socket: &Path, stop: &AtomicBool) -> io::Result<()> {
    bridge(guest_socket, &config_for(guest_socket, client_socket), stop)
}

fn config_for(guest_socket: &Path, client_socket: &Path) -> BrokerConfig {
    let config = BrokerConfig::new(client_socket);
    let Some(run_folder) = guest_socket.parent().map(Path::to_owned) else { return config };
    BrokerConfig { guest_runs: GuestRuns::new(move || may_say_something(&run_folder)), ..config }
}

/// Whether what the guest of the VM in this run folder writes can come out now, or it can take what is written to
/// it. That is not so while the VM is paused, and one too busy to answer has no time for its ports either. A socket opened by hand has no monitor
/// of a VM beside it.
pub(crate) fn may_say_something(run_folder: &Path) -> bool {
    let has_monitor =
        [MAIN_SOCKET, VMM_CONTROL_SOCKET].iter().any(|name| own_socket::is_there(&run_folder.join(name)));
    !has_monitor || run_state_in(run_folder).as_deref() == Some("running")
}

fn bridge(guest_socket: &Path, config: &BrokerConfig, stop: &AtomicBool) -> io::Result<()> {
    let parent = guest_socket.parent();
    let mut was_there = false;
    let mut gone_since: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        if let Some(dir) = parent
            && !dir.as_os_str().is_empty()
            && !dir.exists()
        {
            break;
        }
        let conn = own_socket::connect(guest_socket, Full::Refuse);
        // Somebody listens there, who is busy just now, as after a connection that is hardly over.
        if conn.as_ref().is_err_and(|error| error.kind() == ErrorKind::WouldBlock) {
            gone_since = None;
            thread::sleep(CONNECT_RETRY);
            continue;
        }
        let Ok((conn, _)) = conn else {
            if was_there && gone_since.get_or_insert_with(Instant::now).elapsed() >= VM_GONE_AFTER {
                break;
            }
            thread::sleep(CONNECT_RETRY);
            continue;
        };
        was_there = true;
        gone_since = None;
        let broker = match Broker::start_unix_unless(config.clone(), conn, stop) {
            Ok(handle) => handle,
            Err(_) => {
                thread::sleep(HANDSHAKE_RETRY);
                continue;
            }
        };
        while broker.is_alive() && !stop.load(Ordering::SeqCst) {
            if let Some(dir) = parent
                && !dir.as_os_str().is_empty()
                && !dir.exists()
            {
                break;
            }
            thread::sleep(ALIVE_POLL);
        }
        broker.shutdown();
    }
    Ok(())
}

/// Spawns `guesthouse-agent-broker` for a VM with the agent's port if the binary is among this app's own
/// programs, or in the program folder. Those can be two folders, as with a package or a build's own.
///
/// Call it once the VM runs: see [`stop`].
pub fn spawn_if_present(context: &Context, run_folder: &Path) {
    stop(run_folder);
    let places = [context.paths.binary(PROGRAM), context.paths.helper(PROGRAM)];
    let Some(program) = places.into_iter().find(|program| program.is_file()) else { return };
    let guest_socket = run_folder.join(AGENT_V2_SOCKET);
    let client_socket = run_folder.join(CLIENT_SOCKET);
    let child = detached(Command::new(&program).args([
        "--guest-socket",
        &guest_socket.to_string_lossy(),
        "--client-socket",
        &client_socket.to_string_lossy(),
    ]))
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn();
    match child {
        Ok(broker) => {
            // Without a start time it is over already, and nobody has to stop it.
            if let Some(note) = note_of(broker.id()) {
                let _ = fs::write(note_beside(run_folder), note);
            }
        }
        Err(error) => {
            let _ = crate::log::write_log(context, &format!("agent broker did not start: {error}"));
        }
    }
}

/// Where a slot's broker is noted. That isn't in the run folder: what runs the VM may write anything there, so a
/// guest that took it over could name another process for the app to end.
fn note_beside(run_folder: &Path) -> PathBuf {
    notes_beside(run_folder).join(PID_FILE)
}

/// A process' pid and start time, which only it ever has together.
fn note_of(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("{PROC}/{pid}/stat")).ok()?;
    Some(format!("{pid} {}", start_time(&stat)?))
}

/// Stops any `guesthouse-agent-broker` noted for `run_folder`, and leaves no `agent.sock`.
/// `guesthouse-vmm` listens at that name too, for its bus' stream to a guest's agent, which speaks no v2:
/// a client would take it for the broker's, and wait for an answer.
///
/// The broker is gone when this comes back, so nothing of it can get in the way of what is started next.
pub fn stop(run_folder: &Path) {
    let pid_path = note_beside(run_folder);
    if let Some(process) = noted_broker(&pid_path, run_folder) {
        end(&process);
    }
    let _ = fs::remove_file(pid_path);
    let _ = fs::remove_file(run_folder.join(CLIENT_SOCKET));
}

/// The broker of the note, if it is still that process and serves `run_folder`. Its pid may be another
/// process' by now, even the broker's of another slot.
fn noted_broker(pid_path: &Path, run_folder: &Path) -> Option<OwnedFd> {
    let pid = verified_noted_pid(Path::new(PROC), pid_path)?;
    let process = pidfd_open(Pid::from_raw(i32::try_from(pid).ok()?)?, PidfdFlags::empty()).ok()?;
    // Once more, as it may have ended before it was held on to.
    let is_same = verified_noted_pid(Path::new(PROC), pid_path) == Some(pid);
    (is_same && is_broker_of(pid, run_folder)).then_some(process)
}

fn end(process: &OwnedFd) {
    for signal in [Signal::TERM, Signal::KILL] {
        if pidfd_send_signal(process, signal).is_err() {
            return;
        }
        let gone = || poll(&mut [PollFd::new(process, PollFlags::IN)], Some(&END_WAIT));
        if retry_on_intr(gone) == Ok(1) {
            return;
        }
    }
}

fn is_broker_of(pid: u32, run_folder: &Path) -> bool {
    let cmdline = fs::read(format!("{PROC}/{pid}/cmdline")).unwrap_or_default();
    let words: Vec<_> = cmdline.split(|byte| *byte == 0).map(String::from_utf8_lossy).collect();
    let client_socket = run_folder.join(CLIENT_SOCKET);
    words.iter().any(|word| Path::new(&**word).ends_with(PROGRAM))
        && words.contains(&client_socket.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use guesthouse_agent_broker::run_mock_guest;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::Child;
    use std::sync::Arc;

    #[test]
    fn bridge_connects_mock_guest_and_cleans_up_on_stop() {
        let dir = std::env::temp_dir().join(format!("gh-agent-bridge-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let guest_sock = dir.join(AGENT_V2_SOCKET);
        let client_sock = dir.join(CLIENT_SOCKET);

        let listener = UnixListener::bind(&guest_sock).unwrap();
        let guest_thread = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let reader = conn.try_clone().unwrap();
            let _ = run_mock_guest(Box::new(reader), Box::new(conn));
        });

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bridge = Arc::clone(&stop);
        let g = guest_sock.clone();
        let c = client_sock.clone();
        let bridge_thread = thread::spawn(move || run_bridge(&g, &c, &stop_bridge).unwrap());

        for _ in 0..50 {
            if client_sock.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(client_sock.exists(), "client agent.sock should appear");
        let _client = UnixStream::connect(&client_sock).unwrap();

        stop.store(true, Ordering::SeqCst);
        bridge_thread.join().unwrap();
        guest_thread.join().unwrap();
        assert!(!client_sock.exists(), "client agent.sock should be removed on stop");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_guest_that_lost_the_hello_gets_another() {
        let dir = std::env::temp_dir().join(format!("gh-agent-bridge-hello-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (guest_sock, client_sock) = (dir.join(AGENT_V2_SOCKET), dir.join(CLIENT_SOCKET));
        let vm = UnixListener::bind(&guest_sock).unwrap();
        let stop = AtomicBool::new(false);
        let config =
            BrokerConfig { hello_wait: Duration::from_millis(300), ..BrokerConfig::new(&client_sock) };
        thread::scope(|scope| {
            let bridge = scope.spawn(|| bridge(&guest_sock, &config, &stop));
            // The agent wasn't there yet, or took it with it into its own end.
            let lost = vm.accept().unwrap().0;
            let (conn, _) = vm.accept().unwrap();
            drop(lost);
            let reader = conn.try_clone().unwrap();
            let guest = scope.spawn(|| run_mock_guest(Box::new(reader), Box::new(conn)));
            let end = Instant::now() + Duration::from_secs(5);
            while !client_sock.exists() && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(client_sock.exists(), "the second HELLO was answered");
            stop.store(true, Ordering::SeqCst);
            bridge.join().unwrap().unwrap();
            guest.join().unwrap().unwrap();
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stop_does_not_wait_for_a_guest_that_never_answers() {
        let dir = std::env::temp_dir().join(format!("gh-agent-bridge-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (guest_sock, client_sock) = (dir.join(AGENT_V2_SOCKET), dir.join(CLIENT_SOCKET));
        let vm = UnixListener::bind(&guest_sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = stop.clone();
        let bridge = thread::spawn(move || run_bridge(&guest_sock, &client_sock, &asked));
        let _connection = vm.accept().unwrap();
        thread::sleep(CONNECT_RETRY);
        stop.store(true, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(2);
        while !bridge.is_finished() && Instant::now() < end {
            thread::sleep(ALIVE_POLL);
        }
        assert!(bridge.is_finished(), "the bridge waits on");
        bridge.join().unwrap().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_bridge_waits_for_a_vm_and_ends_by_itself_once_that_is_gone() {
        let dir = std::env::temp_dir().join(format!("gh-agent-bridge-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (guest_sock, client_sock) = (dir.join(AGENT_V2_SOCKET), dir.join(CLIENT_SOCKET));
        let (g, c) = (guest_sock.clone(), client_sock.clone());
        let bridge = thread::spawn(move || run_bridge(&g, &c, &AtomicBool::new(false)));
        // Before the VM is there it waits, however long that takes.
        thread::sleep(VM_GONE_AFTER + Duration::from_millis(500));
        assert!(!bridge.is_finished());
        // A guest without an agent never answers.
        let vm = UnixListener::bind(&guest_sock).unwrap();
        let (connection, _) = vm.accept().unwrap();
        thread::sleep(CONNECT_RETRY);
        assert!(!bridge.is_finished() && !client_sock.exists());
        // QEMU leaves the file of a socket that the jail's launcher opened for it.
        drop((connection, vm));
        assert!(guest_sock.exists());
        let end = Instant::now() + VM_GONE_AFTER + Duration::from_secs(5);
        while !bridge.is_finished() && Instant::now() < end {
            thread::sleep(ALIVE_POLL);
        }
        assert!(bridge.is_finished(), "the bridge goes on without a VM");
        bridge.join().unwrap().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
    /// A shell script under the broker's name, with the words a start gives one for `run_folder`.
    fn pretend_broker(scratch: &Scratch, run_folder: &Path, script: &str) -> Child {
        let started = scratch.path("started");
        let _ = fs::remove_file(&started);
        let script =
            format!("#!/bin/sh\n{script}\n: > {}\nwhile :; do sleep 0.02; done\n", started.display());
        let program = scratch.program(PROGRAM, &script);
        fs::create_dir_all(run_folder).unwrap();
        let sockets = [AGENT_V2_SOCKET, CLIENT_SOCKET].map(|name| run_folder.join(name));
        let mut command = Command::new(program);
        command.arg("--guest-socket").arg(&sockets[0]).arg("--client-socket").arg(&sockets[1]);
        let child = detached(&mut command).spawn().unwrap();
        while !started.exists() {
            thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// What a start notes of its broker.
    fn note(run_folder: &Path, broker: &Child) {
        fs::create_dir_all(notes_beside(run_folder)).unwrap();
        fs::write(note_beside(run_folder), note_of(broker.id()).unwrap()).unwrap();
    }

    #[test]
    fn a_stop_comes_back_once_the_broker_is_gone_and_not_before() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let socket = run.join(CLIENT_SOCKET);
        // One that takes a while, and one that doesn't listen.
        let slow = format!("trap 'sleep 0.3; rm -f {}; exit' TERM", socket.display());
        for script in [slow.as_str(), "trap '' TERM"] {
            let mut broker = pretend_broker(&scratch, &run, script);
            note(&run, &broker);
            stop(&run);
            let is_gone = broker.try_wait().unwrap().is_some();
            // The next one's, which nobody is left to take away.
            fs::write(&socket, "").unwrap();
            thread::sleep(Duration::from_millis(500));
            let _ = broker.kill();
            broker.wait().unwrap();
            assert!(is_gone, "with {script}");
            assert!(socket.exists());
        }
    }

    #[test]
    fn a_pid_that_is_another_brokers_by_now_is_left_alone() {
        let scratch = Scratch::new();
        let (own, other) = (scratch.path("run"), scratch.path("run-1"));
        fs::create_dir_all(notes_beside(&own)).unwrap();
        for (serves, starts_with_note) in [(&other, true), (&own, false)] {
            let mut broker = pretend_broker(&scratch, serves, "");
            if starts_with_note {
                note(&own, &broker);
            } else {
                // One that was started later than the one of the note.
                fs::write(note_beside(&own), format!("{} 1", broker.id())).unwrap();
            }
            stop(&own);
            thread::sleep(Duration::from_millis(200));
            let left_alone = broker.try_wait().unwrap().is_none();
            let _ = broker.kill();
            broker.wait().unwrap();
            assert!(left_alone, "one of {}", serves.display());
            assert!(!note_beside(&own).exists());
        }
    }

    #[test]
    fn a_broker_beside_the_apps_programs_is_found_where_the_program_folder_is_another() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.paths.binaries = scratch.path("bin");
        let run = scratch.path("run");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join(CLIENT_SOCKET), "").unwrap();
        let said = scratch.path("said");
        scratch.program(&format!("bin/{PROGRAM}"), &format!("#!/bin/sh\necho \"$*\" > {}\n", said.display()));
        spawn_if_present(&context, &run);
        let end = Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&said).is_ok_and(|said| said.is_empty()) || !said.exists() {
            assert!(Instant::now() < end, "no broker was started");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!run.join(CLIENT_SOCKET).exists());
    }

    #[test]
    fn a_note_in_the_run_folder_is_none_as_the_vm_can_write_there() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let mut broker = pretend_broker(&scratch, &run, "");
        fs::write(run.join(PID_FILE), note_of(broker.id()).unwrap()).unwrap();
        stop(&run);
        thread::sleep(Duration::from_millis(200));
        let left_alone = broker.try_wait().unwrap().is_none();
        note(&run, &broker);
        stop(&run);
        let is_gone = broker.try_wait().unwrap().is_some();
        let _ = broker.kill();
        broker.wait().unwrap();
        assert!(left_alone && is_gone, "left alone: {left_alone}, gone: {is_gone}");
    }

    #[test]
    fn a_link_in_the_guests_place_leads_to_no_other_vm() {
        let scratch = Scratch::new();
        let (run, other) = (scratch.path("run"), scratch.path("other.sock"));
        fs::create_dir_all(&run).unwrap();
        let vm = UnixListener::bind(&other).unwrap();
        vm.set_nonblocking(true).unwrap();
        std::os::unix::fs::symlink(&other, run.join(AGENT_V2_SOCKET)).unwrap();
        let stop = AtomicBool::new(false);
        let (guest, client) = (run.join(AGENT_V2_SOCKET), run.join(CLIENT_SOCKET));
        thread::scope(|scope| {
            let bridge = scope.spawn(|| run_bridge(&guest, &client, &stop));
            thread::sleep(3 * CONNECT_RETRY);
            stop.store(true, Ordering::SeqCst);
            bridge.join().unwrap().unwrap();
        });
        assert_eq!(vm.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "it heard something");
    }
}
