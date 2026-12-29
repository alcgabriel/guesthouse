//! The agent on a port, which outlives the host's end of it.
//!
//! The host's broker comes and goes, and with it whoever is at the port's other end. The port itself is only
//! there once the guest's kernel found it, and can be taken out. In each case the next connection only begins
//! once nothing is left of the last one's work.
//!
//! When the host's end is gone, the port says so after the last byte that came from there, so it stays open
//! and the next byte is the next host's first. After anything else that ends a connection, the port is opened
//! again.
//!
//! The host's broker isn't told when this end is gone, as after a restart of the guest or of the agent. It goes
//! on with a session that nobody here knows of, and whoever waits for a command would wait for ever. So a
//! session only starts by the rule of [`start`](guesthouse_guest_exec::start): this end takes a whole HELLO and
//! nothing else, and a host that is there and doesn't come out with one is told what makes the broker begin
//! anew. It is told again until it does: the first times may end up in a frame that the last agent left half
//! written. An agent that ends says it as its last word.
//!
//! What goes wrong stays wrong for a while mostly, so it is only logged when it is something new.

use crate::link::Ticket;
use crate::serve::{Served, serve_until};
use crate::sys::{self, Asked};
use crate::wire::Protocol;
use guesthouse_guest_exec::start::{SessionStart, Step};
use guesthouse_guest_exec::{MAX_PAYLOAD_LEN, OpenKind};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Between two looks at a port that isn't there, or that has nobody at its other end.
const LOOK_AGAIN_AFTER: Duration = Duration::from_millis(250);

/// Why there is no port to serve on.
#[derive(Debug)]
enum NoPort {
    /// Something else is there, which must not be written to.
    NotAPort,
    /// It may be there later.
    NotNow(io::Error),
}

fn open(path: &Path) -> Result<File, NoPort> {
    let port = sys::open_port(path).map_err(|error| match error.kind() {
        ErrorKind::IsADirectory => NoPort::NotAPort,
        _ => NoPort::NotNow(error),
    })?;
    let kind = port.metadata().map_err(NoPort::NotNow)?.file_type();
    let is_port = kind.is_char_device() || kind.is_socket() || kind.is_fifo();
    if is_port { Ok(port) } else { Err(NoPort::NotAPort) }
}

/// Whether the path still leads to what is open. A port that was taken out and put back is another.
fn is_at(port: &File, path: &Path) -> bool {
    let known = |about: fs::Metadata| (about.dev(), about.ino(), about.rdev());
    let (open, now) = (port.metadata().map(known), fs::metadata(path).map(known));
    matches!((open, now), (Ok(open), Ok(now)) if open == now)
}

/// The end of a port's input is that the host's end is gone, and never only that it has no more to say. So it
/// is an error here, with which nothing that waits is written any more: the next host would get it.
struct Input(File);

impl Read for Input {
    fn read(&mut self, piece: &mut [u8]) -> io::Result<usize> {
        match self.0.read(piece)? {
            0 => Err(ErrorKind::UnexpectedEof.into()),
            read => Ok(read),
        }
    }
}

impl AsFd for Input {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Logs what is new.
#[derive(Default)]
struct Log(Option<String>);

impl Log {
    fn say(&mut self, what: String) {
        if self.0.as_ref() != Some(&what) {
            crate::log(format_args!("{what}"));
            self.0 = Some(what);
        }
    }
}

/// Why nothing came.
enum Silence {
    Stopped,
    /// The port is to be opened again.
    Over(Option<io::Error>),
}

/// What is the same for every connection.
struct Server<'a, F> {
    path: &'a Path,
    protocol: Protocol,
    max_streams: u32,
    asked: &'a Asked,
    run: Arc<F>,
    log: Log,
}

/// Serves the host on the port at `path` whenever both are there, until the agent is `asked` to end and nothing
/// runs any more. It is an error if something that is no port is there, or if some of a command can't be ended:
/// the host would take the next connection for one without old work.
pub fn serve(
    path: &Path,
    protocol: Protocol,
    max_streams: u32,
    asked: &Asked,
    run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
) -> io::Result<()> {
    let log = Log::default();
    let mut server = Server { path, protocol, max_streams, asked, run: Arc::new(run), log };
    while !asked.to_end() {
        match open(path) {
            Ok(port) => server.serve_on(port)?,
            Err(NoPort::NotAPort) => return Err(io::Error::other("what is at the port's path is no port")),
            Err(NoPort::NotNow(error)) => server.log.say(format!("the port can't be opened yet: {error}")),
        }
        server.pause();
    }
    Ok(())
}

impl<F> Server<'_, F>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    fn pause(&self) {
        let Asked { stop, give_way } = self.asked;
        sys::wait(&[stop.as_fd(), give_way.as_fd()], Some(Instant::now() + LOOK_AGAIN_AFTER));
    }

    /// Waits for a host to be there and say HELLO, and gives that. One that is there and doesn't is asked.
    fn wait_for_hello(&self, port: &mut File) -> Result<Vec<u8>, Silence> {
        let mut piece = vec![0; MAX_PAYLOAD_LEN];
        let mut start: Option<SessionStart> = None;
        let Asked { stop, give_way } = self.asked;
        while !self.asked.to_end() {
            let until = match start.as_mut().map(|start| start.step(Instant::now())) {
                Some(Step::Begin(hello)) => return Ok(hello),
                Some(Step::Ask) => {
                    self.ask_for_a_session(port);
                    continue;
                }
                Some(Step::WaitUntil(until)) => Some(until),
                None => None,
            };
            match port.read(&mut piece) {
                // Nobody is there, and what the last one said is nothing to the next.
                Ok(0) if is_at(port, self.path) => {
                    start = None;
                    self.pause();
                }
                Ok(0) => return Err(Silence::Over(None)),
                // Version 1 finds the HELLO by itself.
                Ok(read) if self.protocol.can_start_over() => return Ok(piece[..read].to_vec()),
                Ok(read) => {
                    let now = Instant::now();
                    start.get_or_insert_with(|| SessionStart::new(now)).take(&piece[..read], now);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => match until {
                    None => start = Some(SessionStart::new(Instant::now())),
                    Some(_) => drop(sys::wait(&[stop.as_fd(), give_way.as_fd(), port.as_fd()], until)),
                },
                Err(error) => return Err(Silence::Over(Some(error))),
            }
        }
        Err(Silence::Stopped)
    }

    /// Serves one host after another, until the port has to be opened again or the agent is to end.
    fn serve_on(&mut self, mut port: File) -> io::Result<()> {
        loop {
            let begun = match self.wait_for_hello(&mut port) {
                Ok(begun) => begun,
                Err(Silence::Stopped | Silence::Over(None)) => return Ok(()),
                Err(Silence::Over(Some(error))) => {
                    self.log.say(format!("the port can't be read: {error}"));
                    return Ok(());
                }
            };
            let (input, output) = (Input(port.try_clone()?), port.try_clone()?);
            let Served { why, was_connected, is_idle } =
                serve_until(begun, input, output, self.protocol, self.max_streams, self.asked, &self.run)?;
            if !is_idle {
                return Err(io::Error::other("some of a command or a copy can't be ended"));
            }
            if was_connected {
                self.log = Log::default();
            }
            if self.asked.to_end() {
                // Whoever waited hears so now, and the broker is ready for the next agent.
                self.ask_for_a_session(&port);
                return Ok(());
            }
            match why {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => {}
                Err(error) => {
                    self.log.say(format!("the connection to the host is over: {error}"));
                    if !was_connected && error.kind() == ErrorKind::InvalidData {
                        self.ask_for_a_session(&port);
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Has a broker without a session with this agent begin one, whatever it takes this for. The second HELLO is
    /// for an older broker that waits for the answer to a HELLO that was lost: it takes the first for that, and
    /// closes its connection at the second.
    fn ask_for_a_session(&self, mut port: &File) {
        let Some(no_session) = self.protocol.no_session(self.max_streams) else { return };
        // It fits whole, as nothing else was written. If nobody takes it, nobody is there to be told.
        let _ = port.write(&no_session.repeat(2));
    }
}

#[cfg(test)]
#[path = "port_broker_tests.rs"]
mod broker_tests;

#[cfg(test)]
#[path = "port_tests.rs"]
mod tests;
