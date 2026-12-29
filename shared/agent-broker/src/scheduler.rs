use guesthouse_agent_proto::{Frame, FrameType, MAX_PAYLOAD};
use std::collections::{HashMap, VecDeque};

/// What a frame takes beside its payload, so empty ones are bounded too.
const FRAME_COST: usize = 128;
/// What waits here of one stream: two frames of the biggest size, so one is there while the next is read.
const MOST_HELD: usize = 2 * (MAX_PAYLOAD + FRAME_COST);

struct StreamQueue {
    frames: VecDeque<Frame>,
    /// What `frames` take, with [`FRAME_COST`] for each.
    held: usize,
    send_window: u32,
    /// What the guest may still send.
    receive_window: u32,
    /// What its client has read since the last CREDIT went out.
    credit: u32,
    queued: bool,
    /// Its OPEN was taken out, so the guest may know of it.
    is_known: bool,
}

impl StreamQueue {
    fn new(window: u32) -> Self {
        let (send_window, receive_window) = (window, window);
        Self {
            frames: VecDeque::new(),
            held: 0,
            send_window,
            receive_window,
            credit: 0,
            queued: false,
            is_known: false,
        }
    }
}

/// Per-stream FIFO queues drained in round-robin order with per-stream byte credit.
/// Control frames (`OPEN`, `CREDIT`, `CANCEL`, `RESULT`, 0-byte `DATA` EOF) bypass
/// the byte send window so they are never starved by a paused data stream.
pub struct RoundRobinQueue {
    streams: HashMap<u32, StreamQueue>,
    ready: VecDeque<u32>,
    /// The streams that the guest is still to hear the end of.
    cancelled: VecDeque<u32>,
    initial_window: u32,
}

impl RoundRobinQueue {
    pub fn new(initial_window: u32) -> Self {
        Self { streams: HashMap::new(), ready: VecDeque::new(), cancelled: VecDeque::new(), initial_window }
    }

    pub fn open_stream(&mut self, stream_id: u32) {
        self.streams.entry(stream_id).or_insert_with(|| StreamQueue::new(self.initial_window));
    }

    /// Whether there is room for a frame of any size, or `None` if the stream isn't open. Without room, the
    /// client's next frame is to stay where it is: [`push`](Self::push) takes all that it is given.
    pub fn has_room(&self, stream_id: u32) -> Option<bool> {
        self.streams.get(&stream_id).map(|entry| entry.held + MAX_PAYLOAD + FRAME_COST <= MOST_HELD)
    }

    /// Queues a frame, or says that its stream isn't open, or not any more.
    pub fn push(&mut self, frame: Frame) -> bool {
        let sid = frame.stream_id;
        let Some(entry) = self.streams.get_mut(&sid) else { return false };
        entry.held += frame.payload.len() + FRAME_COST;
        entry.frames.push_back(frame);
        self.mark_ready(sid);
        true
    }

    pub fn add_credit(&mut self, stream_id: u32, bytes: u32) {
        if let Some(entry) = self.streams.get_mut(&stream_id) {
            entry.send_window = entry.send_window.saturating_add(bytes);
        }
        self.mark_ready(stream_id);
    }

    /// Takes `bytes` that the guest sent off what it may send, or says that they are more than that. `None` if
    /// the stream isn't open any more.
    pub fn receive(&mut self, stream_id: u32, bytes: u32) -> Option<bool> {
        let entry = self.streams.get_mut(&stream_id)?;
        let left = entry.receive_window.checked_sub(bytes);
        entry.receive_window = left.unwrap_or(0);
        Some(left.is_some())
    }

    /// Lets the guest send that many bytes more. All that waits goes out in one CREDIT, and a stream that is
    /// over gets none, however late its client reads the last of it.
    pub fn grant(&mut self, stream_id: u32, bytes: u32) {
        let Some(entry) = self.streams.get_mut(&stream_id) else { return };
        entry.credit = entry.credit.saturating_add(bytes);
        self.mark_ready(stream_id);
    }

    /// Drops any unsent frames for `stream_id` and removes its queue.
    pub fn remove_stream(&mut self, stream_id: u32) {
        self.streams.remove(&stream_id);
        self.ready.retain(|&id| id != stream_id);
    }

    /// Whether the guest may have heard of the stream, as its OPEN was taken out to be written.
    pub fn is_known(&self, stream_id: u32) -> bool {
        self.streams.get(&stream_id).is_some_and(|stream| stream.is_known)
    }

    /// Drops the stream with all that is unsent, and says whether a CANCEL goes out for it. That is so if its
    /// OPEN did.
    pub fn cancel_stream(&mut self, stream_id: u32) -> bool {
        let is_known = self.is_known(stream_id);
        self.remove_stream(stream_id);
        if is_known {
            self.cancelled.push_back(stream_id);
        }
        is_known
    }

    /// Drops all streams and all that waits.
    pub fn clear(&mut self) {
        *self = Self::new(self.initial_window);
    }

    pub fn pop_next(&mut self) -> Option<Frame> {
        if let Some(stream_id) = self.cancelled.pop_front() {
            return Some(Frame::cancel(stream_id));
        }
        let count = self.ready.len();
        for _ in 0..count {
            let sid = self.ready.pop_front()?;
            let Some(entry) = self.streams.get_mut(&sid) else { continue };
            if entry.credit > 0 {
                entry.receive_window = entry.receive_window.saturating_add(entry.credit);
                let credit = Frame::credit(sid, std::mem::take(&mut entry.credit));
                entry.queued = false;
                self.mark_ready(sid);
                return Some(credit);
            }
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
            entry.held -= frame.payload.len() + FRAME_COST;
            entry.is_known |= frame.frame_type == FrameType::Open;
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
        self.cancelled.is_empty() && self.streams.values().all(|s| s.frames.is_empty() && s.credit == 0)
    }

    fn mark_ready(&mut self, stream_id: u32) {
        let Some(entry) = self.streams.get_mut(&stream_id) else { return };
        if entry.queued {
            return;
        }
        let can_send = |front: &Frame| front.consumes_window().is_none_or(|cost| entry.send_window >= cost);
        if entry.credit > 0 || entry.frames.front().is_some_and(can_send) {
            entry.queued = true;
            self.ready.push_back(stream_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn only_a_stream_whose_open_went_out_has_its_end_told() {
        let mut q = RoundRobinQueue::new(1024);
        for id in [1, 2] {
            q.open_stream(id);
            q.push(Frame::new(FrameType::Open, id, b"{}".to_vec()));
            q.push(Frame::new(FrameType::Data, id, vec![1; 10]));
        }
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert!(!q.cancel_stream(2));
        assert!(q.cancel_stream(1));
        assert!(!q.is_empty());
        assert_eq!(q.pop_next(), Some(Frame::cancel(1)));
        assert_eq!(q.pop_next(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn credit_waits_as_one_frame_and_for_nothing_else_of_its_stream() {
        let mut q = RoundRobinQueue::new(8);
        q.open_stream(1);
        q.push(Frame::new(FrameType::Data, 1, vec![1; 9]));
        assert_eq!(q.pop_next(), None);
        q.grant(1, 5);
        q.grant(1, 7);
        assert_eq!(q.pop_next(), Some(Frame::credit(1, 12)));
        assert_eq!(q.pop_next(), None);
        q.grant(1, 3);
        q.remove_stream(1);
        q.grant(1, 3);
        assert_eq!(q.pop_next(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn a_stream_that_was_never_opened_or_is_over_takes_nothing() {
        let mut q = RoundRobinQueue::new(1024);
        assert!(!q.push(Frame::data_eof(1)));
        q.open_stream(1);
        assert!(q.push(Frame::data_eof(1)));
        q.remove_stream(1);
        assert!(!q.push(Frame::data_eof(1)));
        assert_eq!(q.pop_next(), None);
    }

    #[test]
    fn a_stream_without_credit_has_room_for_two_frames_or_some_empty_ones() {
        let full = |stream_id| Frame::new(FrameType::Data, stream_id, vec![1; MAX_PAYLOAD]);
        let mut q = RoundRobinQueue::new(MAX_PAYLOAD as u32);
        assert_eq!(q.has_room(1), None);
        q.open_stream(1);
        q.open_stream(2);
        for has_room in [true, false] {
            assert!(q.push(full(1)));
            assert_eq!(q.has_room(1), Some(has_room));
        }
        assert_eq!(q.pop_next(), Some(full(1)));
        assert_eq!(q.has_room(1), Some(true));
        let empty = std::iter::from_fn(|| (q.has_room(2)?).then(|| q.push(Frame::data_eof(2)))).count();
        assert_eq!(empty, MAX_PAYLOAD / FRAME_COST + 2);
    }

    #[test]
    fn a_guest_may_send_its_window_and_what_went_out_as_credit() {
        let mut q = RoundRobinQueue::new(10);
        assert_eq!(q.receive(1, 1), None);
        q.open_stream(1);
        assert_eq!(q.receive(1, 10), Some(true));
        q.grant(1, 4);
        assert_eq!(q.pop_next(), Some(Frame::credit(1, 4)));
        assert_eq!(q.receive(1, 4), Some(true));
        q.grant(1, 4);
        assert_eq!(q.receive(1, 1), Some(false), "it can't know of that credit yet");
    }
}
