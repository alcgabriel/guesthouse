//! Commands that must not have admin rights, through the real broker to guests that say what they can do.

use super::client::run_exec;
use super::promise::{NO_SOCKET, OLD_BROKER, OLD_GUEST};
use super::tcp_tests::{make_machine, mark_running};
use super::tests::{command, quick};
use super::v2_client_tests::MockV2BrokerEnd;
use super::{
    AgentSockConnector, ConnectError, ExecOptions, GuestConnector, GuestPathStyle, GuestStream, Output,
    TcpExecConnector,
};
use crate::agent::make_token;
use crate::machine::Kind;
use crate::network::GUEST_AGENT_PORT;
use crate::testing::{Scratch, act_as_qemu, scratch_context};
use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_guest_exec::v2::{FEATURE_EXEC_UNPRIVILEGED, V2GuestEvent, V2GuestSession};
use guesthouse_guest_exec::v2::{HelloV2, V2FrameDecoder, encode_exec_result_v2};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, ExecResultPayload, FrameType, OpenKind};
use guesthouse_guest_exec::{INITIAL_CREDIT, encode_frame};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Which rights the guest's user has.
#[derive(Clone, Copy, PartialEq)]
enum User {
    /// Nothing but all of them, as on a Windows with UAC off.
    AdminOnly,
    /// Less than those, as on a Windows with UAC on and on Linux.
    Split,
}

/// A guest's agent behind a broker.
struct Guest {
    broker: BrokerHandle,
    agent: JoinHandle<()>,
    opens: Arc<Mutex<Vec<ExecOpen>>>,
}

impl Guest {
    /// One from before `unprivileged` doesn't name it, and runs whatever it is asked for.
    fn start(socket: &Path, is_new: bool, user: User) -> Self {
        let (host, guest) = UnixStream::pair().unwrap();
        let opens = Arc::<Mutex<Vec<_>>>::default();
        let seen = opens.clone();
        let agent = thread::spawn(move || serve(guest, is_new, user, &seen));
        let broker = Broker::start_unix(BrokerConfig::new(socket), host).unwrap();
        Self { broker, agent, opens }
    }

    fn end(self) -> Vec<ExecOpen> {
        self.broker.shutdown();
        self.agent.join().unwrap();
        self.opens.lock().unwrap().clone()
    }
}

fn serve(mut port: UnixStream, is_new: bool, user: User, opens: &Mutex<Vec<ExecOpen>>) {
    let (mut session, mut decoder) = (V2GuestSession::new(32, INITIAL_CREDIT), V2FrameDecoder::new());
    let mut piece = [0; 4096];
    while let Ok(read @ 1..) = port.read(&mut piece) {
        let mut left = &piece[..read];
        while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            let (kind, stream_id, payload) = match session.receive(frame).unwrap() {
                V2GuestEvent::Connected { reply, .. } => {
                    let mut reply: HelloV2 = reply;
                    reply.features.retain(|feature| is_new || feature != FEATURE_EXEC_UNPRIVILEGED);
                    (FrameType::Hello, 0, reply.encode().unwrap())
                }
                V2GuestEvent::Open { stream_id, open: OpenKind::Exec(open) } => {
                    let is_denied = is_new && open.unprivileged && user == User::AdminOnly;
                    opens.lock().unwrap().push(open);
                    session.finish(stream_id);
                    let result = if is_denied {
                        let error = Some(ExecError::PermissionDenied);
                        ExecResultPayload { error, message: Some("all or none".into()), ..Default::default() }
                    } else {
                        ExecResultPayload { exit_code: Some(0), ..Default::default() }
                    };
                    (FrameType::Result, stream_id, encode_exec_result_v2(&result).unwrap())
                }
                _ => continue,
            };
            let _ = port.write_all(&encode_frame(kind, stream_id, &payload).unwrap());
        }
    }
}

fn unprivileged() -> ExecOpen {
    ExecOpen { unprivileged: true, ..command("whoami", &[]) }
}

fn options() -> ExecOptions {
    let mut options = quick();
    options.timing.hello = Duration::from_secs(5);
    options
}

fn run(socket: &Path, open: ExecOpen) -> ExecResult {
    let connector = AgentSockConnector::for_socket(socket.to_owned(), GuestPathStyle::Windows);
    run_exec(&connector, open, Output::Kept { limit: 1024 }, &options())
}

fn assert_denied(result: &ExecResult, why: &str) {
    assert_eq!((result.error(), result.exit_code()), (Some(ExecError::PermissionDenied), None), "{result:?}");
    assert_eq!(result.message.as_deref(), Some(why));
}

#[test]
fn a_command_runs_without_admin_rights_or_not_at_all_whatever_the_guest_is() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for (is_new, user, why, asked) in [
        (false, User::AdminOnly, Some(OLD_GUEST), 0),
        (false, User::Split, Some(OLD_GUEST), 0),
        (true, User::AdminOnly, Some("all or none"), 1),
        (true, User::Split, None, 1),
    ] {
        let guest = Guest::start(&socket, is_new, user);
        let result = run(&socket, unprivileged());
        match why {
            Some(why) => assert_denied(&result, why),
            None => assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}"),
        }
        let opens = guest.end();
        assert_eq!(opens.len(), asked, "what the guest heard of");
        assert!(opens.iter().all(|open| open.unprivileged));
    }
}

#[test]
fn a_persons_own_command_runs_as_before_on_every_guest() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for is_new in [false, true] {
        let guest = Guest::start(&socket, is_new, User::AdminOnly);
        for admin in [false, true] {
            let result = run(&socket, ExecOpen { admin, ..command("whoami", &[]) });
            assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}");
        }
        assert!(guest.end().iter().all(|open| !open.unprivileged));
    }
}

#[test]
fn what_the_guest_before_promised_is_never_taken_for_the_next_ones_word() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let first = Guest::start(&socket, true, User::Split);
    assert_eq!(run(&socket, unprivileged()).exit_code(), Some(0));
    first.end();
    let second = Guest::start(&socket, false, User::AdminOnly);
    assert_denied(&run(&socket, unprivileged()), OLD_GUEST);
    assert!(second.end().is_empty());
}

/// As one does that was started before an update of this PC's programs.
#[test]
fn a_broker_that_hangs_up_on_the_question_is_an_older_one() {
    let (connector, broker) = MockV2BrokerEnd::pair();
    let asked = thread::spawn(move || {
        let mut header = [0; 9];
        (&broker.stream).read_exact(&mut header).unwrap();
        let length = u32::from_le_bytes(header[..4].try_into().unwrap());
        (&broker.stream).read_exact(&mut vec![0; length as usize]).unwrap();
        assert_eq!((header[4], &header[5..]), (FrameType::Hello as u8, &[0; 4][..]));
        broker.close_immediately();
        let mut rest = Vec::new();
        let _ = (&broker.stream).read_to_end(&mut rest);
        rest
    });
    let result = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &options());
    assert_denied(&result, OLD_BROKER);
    assert!(asked.join().unwrap().is_empty(), "nothing of the command was sent");
}

#[test]
fn a_question_without_an_answer_ends_in_time_and_when_it_is_cancelled() {
    let limit = || Output::Kept { limit: 1024 };
    let (connector, _broker) = MockV2BrokerEnd::pair();
    let mut quickly = quick();
    quickly.timing.hello = Duration::from_millis(100);
    let result = run_exec(&connector, unprivileged(), limit(), &quickly);
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");

    let (connector, _broker) = MockV2BrokerEnd::pair();
    let options = options();
    let cancel = options.cancel.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        cancel.store(true, Ordering::Release);
    });
    let result = run_exec(&connector, unprivileged(), limit(), &options);
    canceller.join().unwrap();
    assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
}

/// A way that says nothing of it is one that can't promise anything.
#[test]
fn a_way_that_promises_nothing_is_not_taken() {
    struct Unasked;
    impl GuestConnector for Unasked {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            panic!("it connected");
        }
    }
    let result = run_exec(&Unasked, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_denied(&result, NO_SOCKET);
}

/// The older way can't say whether the agent keeps to `unprivileged`, so it doesn't even come to a connection.
#[test]
fn a_command_that_must_not_have_admin_rights_never_goes_this_way() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "win", Kind::Windows);
    make_token(&context, &machine).unwrap();
    let connector = TcpExecConnector::new(context.clone(), machine.clone());
    let off = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_eq!(off.error(), Some(ExecError::VmNotRunning), "{off:?}");

    mark_running(&context, &machine, 40, None);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let host_port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, host_port)]);
    let refused = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_denied(&refused, NO_SOCKET);
    assert!([NO_SOCKET, OLD_GUEST].iter().all(|why| why.contains("update Guesthouse Tools")));
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "nobody came");
}
