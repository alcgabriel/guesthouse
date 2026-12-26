//! While the tray keeps the app without an open window, this process keeps a connection to the
//! desktop's display server. Closing the library window drops GPUI's connection, and `--at-login`
//! with the tray never opens one; this hold keeps the process tied to the session so the display
//! server going away still ends the app.
//!
//! Only the display server GPUI itself uses is held (`Wayland` when `WAYLAND_DISPLAY` is set, else
//! `X11` when `DISPLAY` is set). That way a Wayland session with XWayland never wakes XWayland or
//! exits when XWayland restarts.

use rustix::event::{PollFd, PollFlags, poll};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use wayland_client::Connection as WaylandConnection;
use wayland_client::backend::WaylandError;
use x11rb::connection::Connection as X11Connection;
use x11rb::rust_connection::RustConnection;

/// The display server GPUI uses for this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayServer {
    Wayland,
    X11,
}

impl DisplayServer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Wayland => "Wayland",
            Self::X11 => "X",
        }
    }
}

/// Picks the display server GPUI uses for this environment: Wayland when `WAYLAND_DISPLAY` is set
/// and non-empty, otherwise X11 when `DISPLAY` is set and non-empty. Matches
/// `gpui::guess_compositor`.
pub fn detect() -> Option<DisplayServer> {
    detect_from(std::env::var_os("WAYLAND_DISPLAY").as_deref(), std::env::var_os("DISPLAY").as_deref())
}

pub(crate) fn detect_from(wayland: Option<&OsStr>, x11: Option<&OsStr>) -> Option<DisplayServer> {
    let is_set = |value: Option<&OsStr>| value.is_some_and(|v| !v.is_empty());
    if is_set(wayland) {
        Some(DisplayServer::Wayland)
    } else if is_set(x11) {
        Some(DisplayServer::X11)
    } else {
        None
    }
}

/// Resolves the Wayland socket path from `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`, matching
/// libwayland's rules without touching `WAYLAND_SOCKET`.
pub(crate) fn wayland_socket_path(wayland: Option<&OsStr>, runtime_dir: Option<&OsStr>) -> Option<PathBuf> {
    let name = wayland.filter(|v| !v.is_empty()).map(PathBuf::from)?;
    if name.is_absolute() {
        return Some(name);
    }
    let dir = runtime_dir.filter(|v| !v.is_empty()).map(PathBuf::from)?;
    if !dir.is_absolute() {
        return None;
    }
    Some(dir.join(name))
}

/// Holds a watcher thread connected to the session's display server until either the display server
/// closes the connection (calling `gone`) or `stop` / `Drop` ends the hold cleanly.
pub struct DesktopHold {
    /// Closing this peer wakes `poll` on the watcher thread so it exits without firing `gone`.
    stop_signal: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl DesktopHold {
    /// Connects to `server` and spawns a watcher thread that calls `gone` if the display server
    /// closes the connection.
    pub fn start(server: DisplayServer, gone: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        match server {
            DisplayServer::Wayland => {
                let conn = connect_wayland()?;
                Self::spawn(move |stop| watch_wayland(conn, stop, gone))
            }
            DisplayServer::X11 => {
                let (conn, _) = x11rb::connect(None).map_err(|err| err.to_string())?;
                Self::spawn(move |stop| watch_x11(conn, stop, gone))
            }
        }
    }

    fn spawn(run: impl FnOnce(UnixStream) + Send + 'static) -> Result<Self, String> {
        let (stop_tx, stop_rx) = UnixStream::pair().map_err(|err| err.to_string())?;
        let thread = thread::Builder::new()
            .name("app-display".into())
            .spawn(move || run(stop_rx))
            .map_err(|err| err.to_string())?;
        Ok(Self { stop_signal: Some(stop_tx), thread: Some(thread) })
    }

    /// Ends the hold and waits for the watcher thread to exit.
    pub fn stop(mut self) {
        self.stop_signal.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for DesktopHold {
    fn drop(&mut self) {
        self.stop_signal.take();
    }
}

fn connect_wayland() -> Result<WaylandConnection, String> {
    let path = wayland_socket_path(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    )
    .ok_or_else(|| "WAYLAND_DISPLAY or XDG_RUNTIME_DIR is missing".to_owned())?;
    let stream = UnixStream::connect(&path).map_err(|err| err.to_string())?;
    WaylandConnection::from_socket(stream).map_err(|err| err.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Display,
    Stop,
}

fn wait_readable(display: BorrowedFd<'_>, stop: BorrowedFd<'_>) -> Wake {
    let mut fds = [PollFd::new(&display, PollFlags::IN), PollFd::new(&stop, PollFlags::IN)];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => {
                // Stop wins over a simultaneous display close so intentional shutdown never fires.
                if !fds[1].revents().is_empty() {
                    return Wake::Stop;
                }
                if !fds[0].revents().is_empty() {
                    return Wake::Display;
                }
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Wake::Stop,
        }
    }
}

fn watch_x11(conn: RustConnection, stop: UnixStream, gone: impl FnOnce()) {
    loop {
        loop {
            match conn.poll_for_event() {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => {
                    gone();
                    return;
                }
            }
        }
        if wait_readable(conn.stream().as_fd(), stop.as_fd()) == Wake::Stop {
            return;
        }
    }
}

fn watch_wayland(conn: WaylandConnection, stop: UnixStream, gone: impl FnOnce()) {
    loop {
        if conn.flush().is_err() {
            gone();
            return;
        }
        let Some(guard) = conn.prepare_read() else {
            if conn.backend().dispatch_inner_queue().is_err() {
                gone();
                return;
            }
            continue;
        };
        if wait_readable(guard.connection_fd(), stop.as_fd()) == Wake::Stop {
            return;
        }
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
            Err(_) => {
                gone();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn detect_prefers_wayland_over_xwayland_display() {
        assert_eq!(
            detect_from(Some(OsStr::new("wayland-0")), Some(OsStr::new(":0"))),
            Some(DisplayServer::Wayland),
            "Wayland sessions with XWayland must not watch X11"
        );
        assert_eq!(detect_from(Some(OsStr::new("wayland-0")), None), Some(DisplayServer::Wayland));
        assert_eq!(detect_from(None, Some(OsStr::new(":0"))), Some(DisplayServer::X11));
        assert_eq!(detect_from(Some(OsStr::new("")), Some(OsStr::new(":0"))), Some(DisplayServer::X11));
        assert_eq!(detect_from(Some(OsStr::new("")), Some(OsStr::new(""))), None);
        assert_eq!(detect_from(None, None), None);
    }

    #[test]
    fn wayland_socket_path_resolves_relative_and_absolute_names() {
        assert_eq!(
            wayland_socket_path(Some(OsStr::new("wayland-0")), Some(OsStr::new("/run/user/1000"))),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
        assert_eq!(
            wayland_socket_path(Some(OsStr::new("/tmp/custom-wayland")), None),
            Some(PathBuf::from("/tmp/custom-wayland"))
        );
        assert_eq!(
            wayland_socket_path(Some(OsStr::new("wayland-0")), Some(OsStr::new("relative/dir"))),
            None
        );
        assert_eq!(wayland_socket_path(Some(OsStr::new("wayland-0")), None), None);
        assert_eq!(wayland_socket_path(Some(OsStr::new("")), Some(OsStr::new("/run/user/1000"))), None);
    }

    #[test]
    fn wait_readable_prefers_stop_over_display() {
        let (display_a, display_b) = UnixStream::pair().unwrap();
        let (stop_a, stop_b) = UnixStream::pair().unwrap();
        drop(display_b);
        drop(stop_b);
        assert_eq!(wait_readable(display_a.as_fd(), stop_a.as_fd()), Wake::Stop);
    }

    #[test]
    fn wayland_hold_fires_when_peer_closes_and_stops_cleanly_on_stop() {
        // Peer closes: watcher calls gone and exits.
        let (client, server) = UnixStream::pair().unwrap();
        let conn = WaylandConnection::from_socket(client).unwrap();
        let (tx, rx) = mpsc::channel();
        let hold = DesktopHold::spawn(move |stop| {
            watch_wayland(conn, stop, move || {
                let _ = tx.send(());
            });
        })
        .unwrap();
        drop(server);
        rx.recv_timeout(Duration::from_secs(2)).expect("peer close must signal DisplayGone");
        hold.stop();

        // Intentional stop while peer stays open: watcher exits without firing gone.
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = WaylandConnection::from_socket(client).unwrap();
        let (tx, rx) = mpsc::channel();
        let hold = DesktopHold::spawn(move |stop| {
            watch_wayland(conn, stop, move || {
                let _ = tx.send(());
            });
        })
        .unwrap();
        hold.stop();
        assert!(rx.try_recv().is_err(), "stopping the hold must not fire DisplayGone");
    }
}
