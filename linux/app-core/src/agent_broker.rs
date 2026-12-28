//! Host-side lifecycle and bridge loop for `guesthouse-agent-broker`.
//!
//! Connects to the hypervisor's `agent-guest.sock` (`com.ruxn.guesthouse.agent.v2`) and serves the
//! multi-client `agent.sock` (`0600`, VM owner only). If the guest agent has not started yet or is
//! a legacy TCP-only guest, the bridge retries quietly until stopped.

use crate::context::Context;
use crate::daemon::detached;
use crate::vm_args::AGENT_V2_SOCKET;
use guesthouse_agent_broker::{Broker, BrokerConfig};
use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

pub const PROGRAM: &str = "guesthouse-agent-broker";
pub const CLIENT_SOCKET: &str = "agent.sock";
pub const PID_FILE: &str = "agent-broker.pid";

const CONNECT_RETRY: Duration = Duration::from_millis(250);
const HANDSHAKE_RETRY: Duration = Duration::from_millis(500);
const ALIVE_POLL: Duration = Duration::from_millis(100);

/// Bridges `guest_socket` (`agent-guest.sock`) to the multi-client `client_socket` (`agent.sock`)
/// until `stop` becomes true or `guest_socket`'s parent directory disappears.
pub fn run_bridge(guest_socket: &Path, client_socket: &Path, stop: &AtomicBool) -> io::Result<()> {
    let parent = guest_socket.parent();
    while !stop.load(Ordering::SeqCst) {
        if let Some(dir) = parent
            && !dir.as_os_str().is_empty()
            && !dir.exists()
        {
            break;
        }
        let Ok(conn) = UnixStream::connect(guest_socket) else {
            thread::sleep(CONNECT_RETRY);
            continue;
        };
        let broker = match Broker::start_unix(BrokerConfig::new(client_socket), conn) {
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
    let _ = fs::remove_file(client_socket);
    Ok(())
}

/// Spawns `guesthouse-agent-broker` for a GPU VM if the binary sits beside this program.
pub fn spawn_if_present(context: &Context, run_folder: &Path) {
    let program = context.paths.program.join(PROGRAM);
    if !program.is_file() {
        return;
    }
    stop(run_folder);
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
        Ok(proc) => {
            let _ = fs::write(run_folder.join(PID_FILE), proc.id().to_string());
        }
        Err(error) => {
            let _ = crate::log::write_log(context, &format!("agent broker did not start: {error}"));
        }
    }
}

/// Stops any `guesthouse-agent-broker` recorded in `run_folder` after verifying its cmdline.
pub fn stop(run_folder: &Path) {
    let pid_path = run_folder.join(PID_FILE);
    if let Ok(text) = fs::read_to_string(&pid_path)
        && let Ok(raw) = text.trim().parse::<i32>()
        && raw > 0
        && is_broker_process(raw as u32)
        && let Some(pid) = Pid::from_raw(raw)
    {
        let _ = kill_process(pid, Signal::TERM);
    }
    let _ = fs::remove_file(pid_path);
    let _ = fs::remove_file(run_folder.join(CLIENT_SOCKET));
}

fn is_broker_process(pid: u32) -> bool {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let text = String::from_utf8_lossy(&cmdline);
    text.contains(PROGRAM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_agent_broker::run_mock_guest;
    use std::os::unix::net::UnixListener;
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
}
