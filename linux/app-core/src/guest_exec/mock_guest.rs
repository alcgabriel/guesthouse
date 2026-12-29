//! A pretend guest at the other end of a port: it takes OPENs and runs a few pretend programs, each by the rules a real guest's agent goes by. It says a HELLO of its
//! own number when it starts, and answers the broker's with an echo.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::mock::{MockStream, new_hello};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, ExecError, ExecOpen, ExecResultPayload, FrameDecoder, FrameType, Hello,
    MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame,
};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What every program prints that prints a lot, over and over.
pub const PATTERN: &[u8; 16] = b"0123456789abcde\n";

struct Process {
    killed: Arc<AtomicBool>,
    sent: u64,
}

struct State {
    session: BrokerSession,
    port: MockStream,
    /// Active worker threads by stream id in this session.
    processes: BTreeMap<u32, Process>,
    /// The number of each stream there was, in every session.
    opened: Vec<u32>,
    killed: usize,
}

impl State {
    /// Written with the lock held, so nothing of an earlier session comes after a new one's HELLO.
    fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.write(&encode_frame(kind, stream_id, payload).unwrap());
    }

    fn say(&mut self, hello: &Hello) {
        self.write(&encode_hello(hello));
    }

    /// A port that is gone takes nothing, and the next read says so.
    fn write(&mut self, bytes: &[u8]) {
        let _ = self.port.write_all(bytes);
    }

    fn kill(&mut self, stream_id: u32) {
        if let Some(process) = self.processes.get(&stream_id) {
            self.killed += usize::from(!process.killed.swap(true, Ordering::Relaxed));
        }
    }
}

/// The VM. It is off once this is dropped, with its port closed and none of its threads left at work.
pub struct MockGuest {
    agent: Agent,
    port: MockStream,
    serving: Option<JoinHandle<()>>,
}

impl MockGuest {
    pub fn start(port: &MockStream, max_streams: u32) -> Self {
        let session = BrokerSession::new(max_streams);
        let state =
            State { session, port: port.clone(), processes: BTreeMap::new(), opened: Vec::new(), killed: 0 };
        let agent = Agent { state: Arc::new(Mutex::new(state)), changed: Arc::default() };
        let serving = {
            let (agent, port) = (agent.clone(), port.clone());
            thread::spawn(move || agent.serve(port, max_streams))
        };
        Self { agent, port: port.clone(), serving: Some(serving) }
    }

    pub fn running(&self) -> usize {
        self.agent.state().processes.len()
    }

    pub fn killed(&self) -> usize {
        self.agent.state().killed
    }

    pub fn opened(&self) -> Vec<u32> {
        self.agent.state().opened.clone()
    }

    /// How much of its output a running program could send so far.
    pub fn sent(&self, stream_id: u32) -> u64 {
        self.agent.state().processes.get(&stream_id).map_or(0, |process| process.sent)
    }
}

impl Drop for MockGuest {
    fn drop(&mut self) {
        // Not through the state, whose lock a write to a full port can hold.
        self.port.shutdown_both().unwrap();
        let ended = self.serving.take().unwrap().join();
        // A second panic would hide what the first one says.
        if !thread::panicking() {
            ended.unwrap();
        }
    }
}

#[derive(Clone)]
struct Agent {
    state: Arc<Mutex<State>>,
    changed: Arc<Condvar>,
}

impl Agent {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn serve(self, mut port: MockStream, max_streams: u32) {
        self.state().say(&new_hello(max_streams));
        let (mut decoder, mut piece) = (FrameDecoder::new(), vec![0; MAX_PAYLOAD_LEN]);
        while let Ok(read @ 1..) = port.read(&mut piece) {
            let mut left = &piece[..read];
            loop {
                let frame = match decoder.next_frame(&mut left) {
                    Ok(None) => break,
                    Ok(Some(frame)) => Some(frame),
                    Err(_) => None,
                };
                let mut state = self.state();
                match frame.and_then(|frame| state.session.receive(frame).ok()) {
                    // The session is over with all that ran in it, and the broker is to start another.
                    None => {
                        let lost = state.session.disconnect();
                        state = self.end_all(state, lost);
                        decoder.reset();
                        state.say(&new_hello(max_streams));
                    }
                    Some(BrokerEvent::Connected { hello, lost }) => {
                        state = self.end_all(state, lost);
                        state.say(&hello.echo(max_streams));
                    }
                    Some(BrokerEvent::Open { stream_id, open: OpenKind::Exec(open) }) => {
                        state.opened.push(stream_id);
                        let killed = Arc::new(AtomicBool::new(false));
                        state.processes.insert(stream_id, Process { killed: killed.clone(), sent: 0 });
                        let program = Program { agent: self.clone(), stream_id, killed };
                        thread::spawn(move || program.run(&open));
                    }
                    Some(BrokerEvent::Refused { stream_id, result }) => {
                        state.send(FrameType::Result, stream_id, &result.encode().unwrap());
                    }
                    Some(BrokerEvent::Cancel { stream_id }) => state.kill(stream_id),
                    Some(BrokerEvent::Open { .. } | BrokerEvent::Data { .. }) => {
                        unreachable!("nothing copies")
                    }
                    Some(BrokerEvent::Credit { .. } | BrokerEvent::Dropped) => {}
                }
                drop(state);
                self.changed.notify_all();
            }
        }
        // The port is gone, and no program outlives it.
        let mut state = self.state();
        let lost = state.session.disconnect();
        drop(self.end_all(state, lost));
    }

    /// Kills the workers of a session that is over and waits until they are gone, as a thread of
    /// theirs must not find a new stream by its number.
    fn end_all<'a>(&'a self, mut state: MutexGuard<'a, State>, lost: Vec<u32>) -> MutexGuard<'a, State> {
        for stream_id in lost {
            state.kill(stream_id);
        }
        self.changed.notify_all();
        let some_run = |state: &mut State| !state.processes.is_empty();
        let (state, waited) =
            self.changed.wait_timeout_while(state, Duration::from_secs(20), some_run).unwrap();
        assert!(!waited.timed_out(), "a killed program goes on");
        state
    }
}

struct Program {
    agent: Agent,
    stream_id: u32,
    killed: Arc<AtomicBool>,
}

impl Program {
    fn run(self, open: &ExecOpen) {
        let started = Instant::now();
        let mut result = self.end_of(open);
        result.duration_ms = started.elapsed().as_millis() as u64 + 1;
        let mut state = self.agent.state();
        state.processes.remove(&self.stream_id);
        if state.session.finish(self.stream_id) {
            let result = ResultPayload::Exec(result).encode().unwrap();
            state.send(FrameType::Result, self.stream_id, &result);
        }
        drop(state);
        self.agent.changed.notify_all();
    }

    fn end_of(&self, open: &ExecOpen) -> ExecResultPayload {
        let first = open.args.first().map_or("", String::as_str);
        let exited = |code| ExecResultPayload { exit_code: Some(code), ..Default::default() };
        let failed = |error, killed_children| ExecResultPayload {
            error: Some(error),
            killed_children,
            ..Default::default()
        };
        let finished = match open.command.as_str() {
            "say" => {
                self.print(FrameType::Stdout, first.as_bytes());
                self.print(FrameType::Stderr, open.args.get(1).map_or(b"", |text| text.as_bytes()));
                true
            }
            "no-text" => self.print(FrameType::Stdout, b"a\xFF\x00\xC3b"),
            "exit" => return exited(first.parse().unwrap()),
            "flood" => {
                let piece = PATTERN.repeat(MAX_PAYLOAD_LEN / PATTERN.len());
                let mut left: u64 = first.parse().unwrap();
                while left > 0 {
                    let length = left.min(piece.len() as u64);
                    if !self.print(FrameType::Stdout, &piece[..length as usize]) {
                        break;
                    }
                    left -= length;
                }
                left == 0
            }
            // Runs until it is ended, by its own time too.
            "sleep" => {
                let limit = open.timeout_ms.map(Duration::from_millis);
                if self.wait_for_kill(limit) {
                    return failed(ExecError::Timeout, true);
                }
                false
            }
            "forget-the-time" => {
                self.wait_for_kill(None);
                false
            }
            command => panic!("there is no pretend program {command}"),
        };
        if finished && !self.killed.load(Ordering::Relaxed) {
            exited(0)
        } else {
            failed(ExecError::Cancelled, true)
        }
    }

    /// Whether the time was up first.
    fn wait_for_kill(&self, limit: Option<Duration>) -> bool {
        let alive = |_: &mut State| !self.killed.load(Ordering::Relaxed);
        let limit = limit.unwrap_or(Duration::from_secs(600));
        self.agent.changed.wait_timeout_while(self.agent.state(), limit, alive).unwrap().1.timed_out()
    }

    /// Sends as the stream's credit allows, and says whether all of it went out.
    fn print(&self, kind: FrameType, bytes: &[u8]) -> bool {
        send_credited(&self.agent, self.stream_id, &self.killed, kind, bytes)
    }
}

fn send_credited(agent: &Agent, stream_id: u32, killed: &AtomicBool, kind: FrameType, bytes: &[u8]) -> bool {
    let mut left = bytes;
    while !left.is_empty() {
        let blocked = |state: &mut State| {
            state.session.sending_credit(stream_id) == Some(0) && !killed.load(Ordering::Relaxed)
        };
        let mut state = agent.changed.wait_while(agent.state(), blocked).unwrap();
        if killed.load(Ordering::Relaxed) {
            return false;
        }
        let Some(credit) = state.session.sending_credit(stream_id) else {
            return false;
        };
        let (now, later) = left.split_at(left.len().min(credit as usize).min(MAX_PAYLOAD_LEN));
        state.session.send_output(stream_id, now.len()).unwrap();
        state.send(kind, stream_id, now);
        if let Some(process) = state.processes.get_mut(&stream_id) {
            process.sent += now.len() as u64;
        }
        left = later;
    }
    true
}
