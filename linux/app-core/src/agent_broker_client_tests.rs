//! The broker between a guest that does something unusual and the app's own client.

use super::*;
use crate::guest_exec::agent_sock::AgentSockConnector;
use crate::guest_exec::client::{ExecOptions, Output, Timing, run_exec};
use crate::guest_exec::connect::GuestPathStyle;
use crate::guest_exec::copy::{CpOptions, run_cp_put};
use crate::testing::Scratch;
use guesthouse_agent_broker::run_mock_guest;
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_guest_exec::v2::{DEFAULT_INITIAL_WINDOW, HelloV2};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecOpen, ExecResult, FrameType, MAX_PAYLOAD_LEN, encode_frame,
};
use std::io::{BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};

const FRAME_WAIT: Duration = Duration::from_millis(400);
/// How much of a frame comes out before its agent dies.
const FIRST_PART: usize = 4096;

/// A run folder with a VM's agent port, and a broker at it.
struct Vm {
    scratch: Scratch,
    port: UnixListener,
}

impl Vm {
    fn new() -> Self {
        let scratch = Scratch::new();
        let run_folder = scratch.path("run");
        fs::create_dir_all(&run_folder).unwrap();
        fs::create_dir_all(notes_beside(&run_folder)).unwrap();
        let port = UnixListener::bind(run_folder.join(AGENT_V2_SOCKET)).unwrap();
        Self { scratch, port }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.scratch.path("run").join(name)
    }

    fn with_broker(&self, test: impl FnOnce()) {
        let config = config_for(&self.file(AGENT_V2_SOCKET), &self.file(CLIENT_SOCKET));
        let config = BrokerConfig { frame_wait: FRAME_WAIT, ..config };
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let bridge = scope.spawn(|| bridge(&self.file(AGENT_V2_SOCKET), &config, &stop));
            let tested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
            stop.store(true, Ordering::SeqCst);
            bridge.join().unwrap().unwrap();
            tested.unwrap_or_else(|failed| std::panic::resume_unwind(failed));
        });
    }

    /// The broker's next connection, whose HELLO is answered.
    fn session(&self) -> UnixStream {
        let mut guest = self.port.accept().unwrap().0;
        guest.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let (kind, _, asked) = read_frame(&mut guest);
        assert_eq!(kind, FrameType::Hello as u8);
        guest.write_all(&hello(HelloV2::decode(&asked).unwrap().session)).unwrap();
        guest
    }

    /// The broker's socket for its clients, once it listens there.
    fn client_socket(&self) -> PathBuf {
        let socket = self.file(CLIENT_SOCKET);
        let end = Instant::now() + Duration::from_secs(5);
        while !socket.exists() && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        socket
    }

    fn run(&self) -> ExecResult {
        run_make(&AgentSockConnector::for_socket(self.client_socket(), GuestPathStyle::Posix))
    }
}

fn run_make(connector: &AgentSockConnector) -> ExecResult {
    let command = ExecOpen {
        command: "make".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        timeout_ms: None,
    };
    run_exec(connector, command, Output::Kept { limit: 1 << 20 }, &ExecOptions::default())
}

fn hello(session: Option<u64>) -> Vec<u8> {
    let hello = HelloV2::new(32, DEFAULT_INITIAL_WINDOW).of_session(session);
    encode_frame(FrameType::Hello, 0, &hello.encode().unwrap()).unwrap()
}

/// The type, the stream and the payload.
fn read_frame(from: &mut UnixStream) -> (u8, u32, Vec<u8>) {
    let mut header = [0; 9];
    from.read_exact(&mut header).unwrap();
    let number = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    let mut payload = vec![0; number(0) as usize];
    from.read_exact(&mut payload).unwrap();
    (header[4], number(5), payload)
}

/// The biggest frame of output for the command that comes next.
fn output_for_next(guest: &mut UnixStream) -> (u32, Vec<u8>) {
    let (kind, stream_id, _) = read_frame(guest);
    assert_eq!(kind, FrameType::Open as u8);
    (stream_id, encode_frame(FrameType::Stdout, stream_id, &[b'x'; MAX_PAYLOAD_LEN]).unwrap())
}

#[test]
fn a_command_ends_with_its_agent_and_the_next_one_goes_to_the_new_agent() {
    let vm = Vm::new();
    vm.with_broker(|| {
        thread::scope(|scope| {
            let lost = scope.spawn(|| vm.run());
            let mut guest = vm.session();
            let (_, output) = output_for_next(&mut guest);
            let (first, rest) = output.split_at(FIRST_PART);
            guest.write_all(first).unwrap();
            let died = Instant::now();
            // The next agent asks for a session, all of which could be the rest of that frame.
            while guest.write_all(&hello(None)).is_ok() && died.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(lost.join().unwrap().error(), Some(ExecError::ConnectionLost));
            assert!(died.elapsed() < 5 * FRAME_WAIT, "it took {:?}", died.elapsed());

            // Some of the frame may only come out on the next connection.
            let mut guest = vm.port.accept().unwrap().0;
            guest.write_all(rest).unwrap();
            let agent = guest.try_clone().unwrap();
            // It goes on until the broker ends.
            thread::spawn(move || run_mock_guest(Box::new(guest), Box::new(agent)));
            let result = vm.run();
            assert_eq!((result.error(), result.stdout.as_str()), (None, "mock exec: make\n"));
        });
    });
}

#[test]
fn a_command_and_a_copy_wait_for_the_agent_after_the_one_that_died() {
    let vm = Vm::new();
    let source = vm.scratch.write("file", "all of it");
    // As long as it takes the service of a Linux guest to start another one.
    let next_after = Duration::from_millis(500);
    vm.with_broker(|| {
        drop(vm.session());
        let end = Instant::now() + Duration::from_secs(5);
        while !is_between_agents(&vm.file("")) {
            assert!(Instant::now() < end, "its end goes unnoticed");
            thread::sleep(Duration::from_millis(5));
        }
        let connector = || AgentSockConnector::for_socket(vm.file(CLIENT_SOCKET), GuestPathStyle::Posix);
        thread::scope(|scope| {
            let command = scope.spawn(|| run_make(&connector()));
            let copy = scope
                .spawn(|| run_cp_put(&connector(), source.to_str().unwrap(), "/copy", &CpOptions::default()));
            let guest = vm.port.accept().unwrap().0;
            thread::sleep(next_after);
            assert!(!command.is_finished() && !copy.is_finished(), "they didn't wait");
            let agent = guest.try_clone().unwrap();
            thread::spawn(move || run_mock_guest(Box::new(guest), Box::new(agent)));
            let (command, copy) = (command.join().unwrap(), copy.join().unwrap());
            assert_eq!((command.error(), command.stdout.as_str()), (None, "mock exec: make\n"));
            assert_eq!((copy.error, copy.files), (None, 1));
        });
    });
    assert!(!is_between_agents(&vm.file("")) && !vm.file(CLIENT_SOCKET).exists());
}

/// A monitor beside the VM's port, for as long as the test takes.
fn with_monitor(vm: &Vm, is_paused: &AtomicBool, test: impl FnOnce()) {
    let monitor = UnixListener::bind(vm.file(MAIN_SOCKET)).unwrap();
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            for caller in monitor.incoming().map_while(Result::ok) {
                if is_over.load(Ordering::SeqCst) {
                    return;
                }
                answer_monitor(caller, is_paused);
            }
        });
        let tested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        is_over.store(true, Ordering::SeqCst);
        drop(UnixStream::connect(vm.file(MAIN_SOCKET)));
        tested.unwrap_or_else(|failed| std::panic::resume_unwind(failed));
    });
}

#[test]
fn a_command_outlives_a_pause_of_its_vm_in_the_middle_of_a_frame() {
    let (vm, is_paused) = (Vm::new(), AtomicBool::new(false));
    let test = || {
        thread::scope(|scope| {
            let command = scope.spawn(|| vm.run());
            let mut guest = vm.session();
            let (stream_id, output) = output_for_next(&mut guest);
            let (first, rest) = output.split_at(FIRST_PART);
            guest.write_all(first).unwrap();
            is_paused.store(true, Ordering::SeqCst);
            thread::sleep(4 * FRAME_WAIT);
            is_paused.store(false, Ordering::SeqCst);
            let done = br#"{"exit_code":0,"error":null,"duration_ms":1}"#;
            let done = encode_frame(FrameType::Result, stream_id, done).unwrap();
            guest.write_all(&[rest, &done].concat()).unwrap();
            let result = command.join().unwrap();
            assert_eq!((result.error(), result.stdout.len()), (None, MAX_PAYLOAD_LEN));
        });
    };
    with_monitor(&vm, &is_paused, || vm.with_broker(test));
}

/// Far more than there is room for on the way, so the copy stands still with the guest.
#[test]
fn a_copy_into_a_guest_outlives_a_pause_of_its_vm_and_not_a_guest_that_takes_nothing() {
    const LENGTH: usize = 40 * MAX_PAYLOAD_LEN;
    let timing = Timing { write: Duration::from_millis(500), ..Timing::default() };
    let options = CpOptions { timing, ..CpOptions::default() };
    for goes_on in [true, false] {
        let (vm, is_paused) = (Vm::new(), AtomicBool::new(false));
        let source = vm.scratch.write("file", "x".repeat(LENGTH));
        let test = || {
            thread::scope(|scope| {
                let copying = scope.spawn(|| {
                    let connector = AgentSockConnector::for_socket(vm.client_socket(), GuestPathStyle::Posix);
                    run_cp_put(&connector, source.to_str().unwrap(), "/copy", &options)
                });
                let mut guest = vm.session();
                let (_, stream_id, _) = read_frame(&mut guest);
                is_paused.store(goes_on, Ordering::SeqCst);
                thread::sleep(6 * timing.write);
                assert!(!goes_on || !copying.is_finished(), "it gave up");
                is_paused.store(false, Ordering::SeqCst);
                if goes_on {
                    take_file(&mut guest, stream_id);
                }
                let result = copying.join().unwrap();
                if goes_on {
                    assert_eq!((result.error, result.bytes), (None, LENGTH as u64), "{:?}", result.message);
                } else {
                    assert_eq!(result.error, Some(ExecError::ConnectionLost), "{:?}", result.message);
                }
            });
        };
        with_monitor(&vm, &is_paused, || vm.with_broker(test));
    }
}

/// Takes all of a copy as a guest does, and says that it is done.
fn take_file(guest: &mut UnixStream, stream_id: u32) {
    let mut length = 0;
    loop {
        let (kind, _, piece) = read_frame(guest);
        assert_eq!(kind, FrameType::Data as u8);
        if piece.is_empty() {
            break;
        }
        length += piece.len();
        let more = CreditPayload(piece.len() as u32).encode();
        guest.write_all(&encode_frame(FrameType::Credit, stream_id, &more).unwrap()).unwrap();
    }
    let done = format!(r#"{{"bytes":{length},"error":null}}"#);
    guest.write_all(&encode_frame(FrameType::Result, stream_id, done.as_bytes()).unwrap()).unwrap();
}

/// Answers one caller as QEMU's monitor does, who asks only for where the guest stands.
fn answer_monitor(mut caller: UnixStream, is_paused: &AtomicBool) {
    let mut lines = BufReader::new(caller.try_clone().unwrap());
    let _ = caller.write_all(b"{\"QMP\": {}}\n");
    while let Ok(Some(_)) = read_capped_line(&mut lines, 1 << 16) {
        let status = if is_paused.load(Ordering::SeqCst) { "paused" } else { "running" };
        let _ = writeln!(caller, "{{\"return\": {{\"status\": \"{status}\"}}}}");
    }
}

#[test]
fn a_cancelled_copy_is_over_at_once_though_the_guest_takes_none_of_it() {
    // All of the shortest ones is with the broker or in the client's socket, which has no room for the longest.
    // The last block of some fills that socket, and then a CANCEL has no room either.
    let whole = [5, 7, 8, 9, 10, 200].map(|blocks| blocks * MAX_PAYLOAD_LEN);
    let cut = [12, 20, 28].map(|kib| 10 * MAX_PAYLOAD_LEN + kib * 1024);
    for length in whole.into_iter().chain(cut) {
        let vm = Vm::new();
        let source = vm.scratch.write("file", "x".repeat(length));
        let options = CpOptions::default();
        vm.with_broker(|| {
            thread::scope(|scope| {
                let copying = scope.spawn(|| {
                    let connector = AgentSockConnector::for_socket(vm.client_socket(), GuestPathStyle::Posix);
                    run_cp_put(&connector, source.to_str().unwrap(), "/copy", &options)
                });
                let mut guest = vm.session();
                assert_eq!(read_frame(&mut guest).0, FrameType::Open as u8);
                // Its window, and no credit after that.
                for _ in 0..DEFAULT_INITIAL_WINDOW as usize / MAX_PAYLOAD_LEN {
                    assert_eq!(read_frame(&mut guest).0, FrameType::Data as u8);
                }
                thread::sleep(Duration::from_millis(300));
                let asked = Instant::now();
                options.cancel.store(true, Ordering::SeqCst);
                assert_eq!(read_frame(&mut guest).0, FrameType::Cancel as u8);
                assert_eq!(copying.join().unwrap().error, Some(ExecError::Cancelled));
                assert!(asked.elapsed() < Duration::from_secs(2), "{length} bytes: {:?}", asked.elapsed());
            });
        });
    }
}
