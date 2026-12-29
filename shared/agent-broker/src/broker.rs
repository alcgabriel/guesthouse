use crate::mailbox::ClientSink;
use crate::scheduler::RoundRobinQueue;
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, ExecError, ExecResult, Frame, FrameType,
    Hello, MAX_PAYLOAD, PROTOCOL_VERSION, STREAM_CONTROL, read_frame, write_frame,
};
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const OWNER_ONLY_SOCKET_MODE: u32 = 0o600;

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub socket_path: PathBuf,
    pub max_streams: u32,
    pub initial_window: u32,
    pub tombstone_ttl: Duration,
}

impl BrokerConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            max_streams: DEFAULT_MAX_STREAMS,
            initial_window: DEFAULT_INITIAL_WINDOW,
            tombstone_ttl: Duration::from_secs(5),
        }
    }
}

struct Upstream {
    queue: RoundRobinQueue,
    closed: bool,
}

struct BrokerState {
    next_stream_id: u32,
    active: HashMap<u32, Arc<ClientSink>>,
    tombstones: HashMap<u32, Instant>,
    max_streams: u32,
    initial_window: u32,
    tombstone_ttl: Duration,
    failed: bool,
}

impl BrokerState {
    fn allocate_stream_id(&mut self) -> Option<u32> {
        if self.active.len() >= self.max_streams as usize {
            return None;
        }
        loop {
            let candidate = self.next_stream_id;
            self.next_stream_id = if self.next_stream_id == u32::MAX { 1 } else { self.next_stream_id + 1 };
            if candidate != STREAM_CONTROL
                && !self.active.contains_key(&candidate)
                && !self.tombstones.contains_key(&candidate)
            {
                return Some(candidate);
            }
        }
    }

    fn prune_tombstones(&mut self, now: Instant) {
        let ttl = self.tombstone_ttl;
        self.tombstones.retain(|_, cancelled_at| now.saturating_duration_since(*cancelled_at) < ttl);
    }
}

struct Shared {
    state: Mutex<BrokerState>,
    upstream: Mutex<Upstream>,
    upstream_wake: Condvar,
    stop: AtomicBool,
    alive: AtomicBool,
}

impl Shared {
    fn enqueue_upstream(&self, frame: Frame) {
        let mut guard = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.closed {
            guard.queue.push(frame);
            self.upstream_wake.notify_one();
        }
    }

    fn open_upstream_stream(&self, stream_id: u32) {
        let mut guard = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.closed {
            guard.queue.open_stream(stream_id);
        }
    }

    fn add_upstream_credit(&self, stream_id: u32, bytes: u32) {
        let mut guard = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.closed {
            guard.queue.add_credit(stream_id, bytes);
            self.upstream_wake.notify_one();
        }
    }

    fn cancel_stream(&self, stream_id: u32) {
        let removed_sink = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_tombstones(Instant::now());
            let sink = st.active.remove(&stream_id);
            if sink.is_some() {
                st.tombstones.insert(stream_id, Instant::now());
            }
            sink
        };
        if let Some(sink) = removed_sink {
            sink.close();
            let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
            up.queue.remove_stream(stream_id);
            if !up.closed {
                up.queue.push(Frame::cancel(stream_id));
                self.upstream_wake.notify_one();
            }
        }
    }

    fn finish_stream(&self, stream_id: u32) {
        let sink = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active.remove(&stream_id)
        };
        if let Some(sink) = sink {
            sink.close();
        }
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        up.queue.remove_stream(stream_id);
    }

    fn fail_all(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        let sinks: Vec<(u32, Arc<ClientSink>)> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.failed = true;
            st.tombstones.clear();
            st.active.drain().collect()
        };
        let err_res = ExecResult::failed(ExecError::AgentUnreachable, 0);
        for (_, sink) in sinks {
            if let Ok(frame) = Frame::json(FrameType::Result, CLIENT_STREAM_ID, &err_res) {
                let _ = sink.push(frame, MAX_PAYLOAD * 2);
            }
            sink.close();
        }
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        up.closed = true;
        self.upstream_wake.notify_all();
    }
}

pub struct Broker;

pub struct BrokerHandle {
    socket_path: PathBuf,
    shared: Arc<Shared>,
    guest_shutdown: Option<Box<dyn FnOnce() + Send>>,
    threads: Vec<JoinHandle<()>>,
}

impl BrokerHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shared.fail_all();
        if let Some(close) = self.guest_shutdown.take() {
            close();
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for BrokerHandle {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.stop_inner();
        }
    }
}

impl Broker {
    pub fn start_unix(config: BrokerConfig, guest_conn: UnixStream) -> io::Result<BrokerHandle> {
        let reader = guest_conn.try_clone()?;
        let writer = guest_conn.try_clone()?;
        let shutdown_conn = guest_conn;
        Self::start_with_shutdown(
            config,
            Box::new(reader),
            Box::new(writer),
            Some(Box::new(move || {
                let _ = shutdown_conn.shutdown(Shutdown::Both);
            })),
        )
    }

    pub fn start(
        config: BrokerConfig,
        guest_reader: Box<dyn Read + Send>,
        guest_writer: Box<dyn Write + Send>,
    ) -> io::Result<BrokerHandle> {
        Self::start_with_shutdown(config, guest_reader, guest_writer, None)
    }

    fn start_with_shutdown(
        config: BrokerConfig,
        mut guest_reader: Box<dyn Read + Send>,
        mut guest_writer: Box<dyn Write + Send>,
        guest_shutdown: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<BrokerHandle> {
        let (max_streams, initial_window) = handshake(&config, &mut guest_reader, &mut guest_writer)?;
        match fs::remove_file(&config.socket_path) {
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        if let Some(parent) = config.socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&config.socket_path)?;
        fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(OWNER_ONLY_SOCKET_MODE))?;
        listener.set_nonblocking(true)?;

        let shared = Arc::new(Shared {
            state: Mutex::new(BrokerState {
                next_stream_id: 1,
                active: HashMap::new(),
                tombstones: HashMap::new(),
                max_streams,
                initial_window,
                tombstone_ttl: config.tombstone_ttl,
                failed: false,
            }),
            upstream: Mutex::new(Upstream { queue: RoundRobinQueue::new(initial_window), closed: false }),
            upstream_wake: Condvar::new(),
            stop: AtomicBool::new(false),
            alive: AtomicBool::new(true),
        });

        let up_shared = Arc::clone(&shared);
        let up_thread = thread::spawn(move || upstream_loop(up_shared, guest_writer));
        let guest_shared = Arc::clone(&shared);
        let guest_thread = thread::spawn(move || guest_read_loop(guest_shared, guest_reader));
        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::spawn(move || accept_loop(accept_shared, listener));

        Ok(BrokerHandle {
            socket_path: config.socket_path,
            shared,
            guest_shutdown,
            threads: vec![accept_thread, up_thread, guest_thread],
        })
    }
}

fn handshake(
    config: &BrokerConfig,
    reader: &mut Box<dyn Read + Send>,
    writer: &mut Box<dyn Write + Send>,
) -> io::Result<(u32, u32)> {
    let host_hello = Hello {
        version: PROTOCOL_VERSION,
        features: vec!["exec".into(), "cp_in".into(), "cp_out".into()],
        max_streams: config.max_streams,
        initial_window: config.initial_window,
    };
    let hello_frame = Frame::json(FrameType::Hello, STREAM_CONTROL, &host_hello)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    write_frame(writer, &hello_frame).map_err(|e| io::Error::new(ErrorKind::BrokenPipe, e.to_string()))?;

    let reply = read_frame(reader).map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    if reply.frame_type != FrameType::Hello || reply.stream_id != STREAM_CONTROL {
        return Err(io::Error::new(ErrorKind::InvalidData, "guest did not reply with HELLO on stream 0"));
    }
    let guest_hello: Hello =
        reply.decode_json().map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    if guest_hello.version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported guest protocol version {}", guest_hello.version),
        ));
    }
    let max_streams = config.max_streams.min(guest_hello.max_streams).max(1);
    let initial_window = config.initial_window.min(guest_hello.initial_window).max(MAX_PAYLOAD as u32);
    Ok((max_streams, initial_window))
}

fn upstream_loop(shared: Arc<Shared>, mut writer: Box<dyn Write + Send>) {
    loop {
        let frame = {
            let mut guard = shared.upstream.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(frame) = guard.queue.pop_next() {
                    break Some(frame);
                }
                if guard.closed || shared.stop.load(Ordering::SeqCst) {
                    break None;
                }
                guard = shared.upstream_wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(frame) = frame else { break };
        if write_frame(&mut writer, &frame).is_err() {
            shared.fail_all();
            break;
        }
    }
}

fn guest_read_loop(shared: Arc<Shared>, mut reader: Box<dyn Read + Send>) {
    let max_client_bytes = {
        let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.initial_window as usize).saturating_add(MAX_PAYLOAD * 2)
    };
    while !shared.stop.load(Ordering::SeqCst) {
        let Ok(frame) = read_frame(&mut reader) else {
            shared.fail_all();
            break;
        };
        let sid = frame.stream_id;
        if sid == STREAM_CONTROL {
            shared.fail_all();
            break;
        }
        enum Route {
            Active(Arc<ClientSink>),
            Tombstoned { remove: bool },
            Unknown,
        }
        let route = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_tombstones(Instant::now());
            if let Some(sink) = st.active.get(&sid) {
                Route::Active(Arc::clone(sink))
            } else if st.tombstones.contains_key(&sid) {
                Route::Tombstoned { remove: frame.frame_type == FrameType::Result }
            } else {
                Route::Unknown
            }
        };
        match route {
            Route::Unknown => {
                shared.fail_all();
                break;
            }
            Route::Tombstoned { remove } if remove => {
                shared.state.lock().unwrap_or_else(|e| e.into_inner()).tombstones.remove(&sid);
            }
            Route::Tombstoned { .. } => {}
            Route::Active(sink) => match frame.frame_type {
                FrameType::Credit => match frame.credit_bytes() {
                    Ok(bytes) => shared.add_upstream_credit(sid, bytes),
                    Err(_) => {
                        shared.fail_all();
                        break;
                    }
                },
                FrameType::Stdout | FrameType::Stderr | FrameType::Data => {
                    if !sink.push(frame.with_stream_id(CLIENT_STREAM_ID), max_client_bytes) {
                        shared.cancel_stream(sid);
                    }
                }
                FrameType::Result => {
                    let _ = sink.push(
                        frame.with_stream_id(CLIENT_STREAM_ID),
                        max_client_bytes.saturating_add(MAX_PAYLOAD),
                    );
                    shared.finish_stream(sid);
                }
                FrameType::Hello | FrameType::Open | FrameType::Cancel => {
                    shared.fail_all();
                    break;
                }
            },
        }
    }
}

fn accept_loop(shared: Arc<Shared>, listener: UnixListener) {
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle_client(Arc::clone(&shared), stream),
            Err(err) if err.kind() == ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL_INTERVAL),
            Err(_) => {
                if !shared.stop.load(Ordering::SeqCst) {
                    shared.fail_all();
                }
                break;
            }
        }
    }
}

fn handle_client(shared: Arc<Shared>, mut stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    let assigned = {
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.failed {
            None
        } else {
            st.allocate_stream_id().map(|sid| {
                let sink = ClientSink::new();
                st.active.insert(sid, Arc::clone(&sink));
                (sid, sink)
            })
        }
    };
    let Some((guest_sid, sink)) = assigned else {
        let res = ExecResult::failed(ExecError::AgentUnreachable, 0);
        if let Ok(frame) = Frame::json(FrameType::Result, CLIENT_STREAM_ID, &res) {
            let _ = write_frame(&mut stream, &frame);
        }
        return;
    };
    shared.open_upstream_stream(guest_sid);
    let Ok(mut writer_stream) = stream.try_clone() else {
        shared.cancel_stream(guest_sid);
        return;
    };
    let writer_shared = Arc::clone(&shared);
    thread::spawn(move || {
        while let Some(frame) = sink.pop_wait() {
            let credit_back = frame.consumes_window();
            if write_frame(&mut writer_stream, &frame).is_err() {
                writer_shared.cancel_stream(guest_sid);
                return;
            }
            if let Some(bytes) = credit_back {
                writer_shared.enqueue_upstream(Frame::credit(guest_sid, bytes));
            }
        }
    });
    let reader_shared = Arc::clone(&shared);
    thread::spawn(move || {
        while let Ok(frame) = read_frame(&mut stream) {
            if frame.stream_id != CLIENT_STREAM_ID {
                break;
            }
            match frame.frame_type {
                FrameType::Open | FrameType::Data => {
                    reader_shared.enqueue_upstream(frame.with_stream_id(guest_sid));
                }
                FrameType::Credit => {}
                FrameType::Cancel
                | FrameType::Hello
                | FrameType::Stdout
                | FrameType::Stderr
                | FrameType::Result => break,
            }
        }
        reader_shared.cancel_stream(guest_sid);
    });
}
