use guesthouse_agent_proto::Frame;
use std::collections::{HashMap, VecDeque};

struct StreamQueue {
    frames: VecDeque<Frame>,
    send_window: u32,
    queued: bool,
}

/// Per-stream FIFO queues drained in round-robin order with per-stream byte credit.
/// Control frames (`OPEN`, `CREDIT`, `CANCEL`, `RESULT`, 0-byte `DATA` EOF) bypass
/// the byte send window so they are never starved by a paused data stream.
pub struct RoundRobinQueue {
    streams: HashMap<u32, StreamQueue>,
    ready: VecDeque<u32>,
    initial_window: u32,
}

impl RoundRobinQueue {
    pub fn new(initial_window: u32) -> Self {
        Self { streams: HashMap::new(), ready: VecDeque::new(), initial_window }
    }

    pub fn open_stream(&mut self, stream_id: u32) {
        self.streams.entry(stream_id).or_insert_with(|| StreamQueue {
            frames: VecDeque::new(),
            send_window: self.initial_window,
            queued: false,
        });
    }

    pub fn push(&mut self, frame: Frame) {
        let sid = frame.stream_id;
        let entry = self.streams.entry(sid).or_insert_with(|| StreamQueue {
            frames: VecDeque::new(),
            send_window: self.initial_window,
            queued: false,
        });
        entry.frames.push_back(frame);
        self.mark_ready(sid);
    }

    pub fn add_credit(&mut self, stream_id: u32, bytes: u32) {
        if let Some(entry) = self.streams.get_mut(&stream_id) {
            entry.send_window = entry.send_window.saturating_add(bytes);
        }
        self.mark_ready(stream_id);
    }

    /// Drops any unsent frames for `stream_id` and removes its queue.
    pub fn remove_stream(&mut self, stream_id: u32) {
        self.streams.remove(&stream_id);
        self.ready.retain(|&id| id != stream_id);
    }

    pub fn pop_next(&mut self) -> Option<Frame> {
        let count = self.ready.len();
        for _ in 0..count {
            let sid = self.ready.pop_front()?;
            let Some(entry) = self.streams.get_mut(&sid) else { continue };
            let Some(front) = entry.frames.front() else {
                entry.queued = false;
                continue;
            };
            if let Some(cost) = front.consumes_window() {
                if entry.send_window < cost {
                    entry.queued = false;
                    continue;
                }
                entry.send_window -= cost;
            }
            let frame = entry.frames.pop_front()?;
            if entry.frames.is_empty() {
                entry.queued = false;
            } else {
                self.ready.push_back(sid);
            }
            return Some(frame);
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.streams.values().all(|s| s.frames.is_empty())
    }

    fn mark_ready(&mut self, stream_id: u32) {
        let Some(entry) = self.streams.get_mut(&stream_id) else { return };
        if entry.queued {
            return;
        }
        let Some(front) = entry.frames.front() else { return };
        if front.consumes_window().is_none_or(|cost| entry.send_window >= cost) {
            entry.queued = true;
            self.ready.push_back(stream_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_agent_proto::FrameType;

    #[test]
    fn round_robin_prevents_large_stream_starving_small_stream() {
        let mut q = RoundRobinQueue::new(1024);
        q.open_stream(1);
        q.open_stream(2);
        q.push(Frame::new(FrameType::Data, 1, vec![1; 10]));
        q.push(Frame::new(FrameType::Data, 1, vec![2; 10]));
        q.push(Frame::new(FrameType::Data, 1, vec![3; 10]));
        q.push(Frame::new(FrameType::Open, 2, b"{}".to_vec()));
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 2);
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn credit_stall_only_blocks_its_own_stream() {
        let mut q = RoundRobinQueue::new(8);
        q.open_stream(1);
        q.open_stream(2);
        q.push(Frame::new(FrameType::Data, 1, vec![1; 8]));
        q.push(Frame::new(FrameType::Data, 1, vec![2; 8]));
        q.push(Frame::new(FrameType::Data, 2, vec![9; 4]));
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 2);
        assert!(q.pop_next().is_none());
        q.push(Frame::cancel(1));
        q.add_credit(1, 0);
        assert!(q.pop_next().is_none());
        q.add_credit(1, 8);
        assert_eq!(q.pop_next().unwrap().frame_type, FrameType::Data);
        assert_eq!(q.pop_next().unwrap().frame_type, FrameType::Cancel);
    }
}
