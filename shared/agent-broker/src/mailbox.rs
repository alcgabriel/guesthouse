use guesthouse_agent_proto::Frame;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

struct ClientMailbox {
    frames: VecDeque<Frame>,
    queued_bytes: usize,
    closed: bool,
}

/// Bounded per-client downstream frame mailbox so a slow reader never stalls other streams.
pub(crate) struct ClientSink {
    mailbox: Mutex<ClientMailbox>,
    wake: Condvar,
}

impl ClientSink {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            mailbox: Mutex::new(ClientMailbox { frames: VecDeque::new(), queued_bytes: 0, closed: false }),
            wake: Condvar::new(),
        })
    }

    pub(crate) fn push(&self, frame: Frame, max_bytes: usize) -> bool {
        let mut guard = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return false;
        }
        let added = frame.consumes_window().unwrap_or(0) as usize;
        if added > 0 && guard.queued_bytes.saturating_add(added) > max_bytes {
            return false;
        }
        guard.queued_bytes = guard.queued_bytes.saturating_add(added);
        guard.frames.push_back(frame);
        self.wake.notify_one();
        true
    }

    pub(crate) fn close(&self) {
        let mut guard = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        self.wake.notify_one();
    }

    pub(crate) fn pop_wait(&self) -> Option<Frame> {
        let mut guard = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = guard.frames.pop_front() {
                let removed = frame.consumes_window().unwrap_or(0) as usize;
                guard.queued_bytes = guard.queued_bytes.saturating_sub(removed);
                return Some(frame);
            }
            if guard.closed {
                return None;
            }
            guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}
