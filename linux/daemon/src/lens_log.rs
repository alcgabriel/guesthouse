//! Optional, off-by-default JSONL event writer for L0 Lens telemetry.
//!
//! Opens `<run_folder>/lens-events.jsonl` once before the seccomp jail goes on so writing never
//! needs `openat` or `rename` while the guest is running. Each line is capped at 4 KiB and total
//! file growth stops cleanly at `max_bytes`.

use guesthouse_core::{SessionEvent, StampedEvent, VideoUse};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const LENS_EVENTS_FILE: &str = "lens-events.jsonl";
pub const MAX_EVENT_LINE_BYTES: usize = 4096;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 16 << 20;
const OWNER_ONLY: u32 = 0o600;

pub struct LensLog {
    file: File,
    vm_escaped: String,
    pid: u32,
    next_id: u64,
    written_bytes: u64,
    max_bytes: u64,
}

impl LensLog {
    /// Opens `<run_folder>/lens-events.jsonl` (mode `0600`). Call before the seccomp jail locks
    /// down file opens.
    pub fn open(run_folder: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let path = run_folder.join(LENS_EVENTS_FILE);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(OWNER_ONLY)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lens event log path must be a regular file",
            ));
        }
        let written_bytes = metadata.len();
        Ok(Self {
            file,
            vm_escaped: escape_json(vm_name),
            pid: std::process::id(),
            next_id: 1,
            written_bytes,
            max_bytes,
        })
    }

    pub fn write_events(&mut self, events: &[StampedEvent]) {
        for item in events {
            let (kind, data) = format_session_event(item.event);
            self.write_line(item.ts_ns, kind, &data);
        }
    }

    pub fn write_video_use(&mut self, video: VideoUse) {
        let ts_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let cap = match video.cap {
            Some(bytes) => bytes.to_string(),
            None => "null".to_owned(),
        };
        let data = format!(
            "{{\"used_bytes\":{},\"spilled_bytes\":{},\"cap_bytes\":{cap}}}",
            video.on_card, video.spilled
        );
        self.write_line(ts_ns, "gpu.vram", &data);
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    fn write_line(&mut self, ts_ns: u64, kind: &str, data_json: &str) {
        if self.written_bytes >= self.max_bytes {
            return;
        }
        let id = self.next_id;
        let line = format!(
            "{{\"id\":\"h{}-{id}\",\"ts_ns\":{ts_ns},\"guest_ts_ns\":null,\"source\":\"host\",\
             \"vm\":\"{}\",\"kind\":\"{kind}\",\"pid\":null,\"proc\":null,\"data\":{data_json}}}\n",
            self.pid, self.vm_escaped
        );
        if line.len() - 1 > MAX_EVENT_LINE_BYTES {
            log::warn!(
                "dropping lens event {kind}: line of {} bytes exceeds {MAX_EVENT_LINE_BYTES}",
                line.len()
            );
            return;
        }
        if self.written_bytes.saturating_add(line.len() as u64) > self.max_bytes {
            self.written_bytes = self.max_bytes;
            return;
        }
        if let Err(error) = self.file.write_all(line.as_bytes()) {
            log::warn!("writing lens event log: {error}");
            return;
        }
        self.written_bytes = self.written_bytes.saturating_add(line.len() as u64);
        self.next_id += 1;
    }
}

fn format_session_event(event: SessionEvent) -> (&'static str, String) {
    match event {
        SessionEvent::VramCapExceeded { wanted_bytes, on_card_bytes, cap_bytes } => (
            "gpu.vram",
            format!(
                "{{\"cap_exceeded\":true,\"wanted_bytes\":{wanted_bytes},\
                 \"used_bytes\":{on_card_bytes},\"cap_bytes\":{cap_bytes}}}"
            ),
        ),
        SessionEvent::GpuFault { space, stopped } => {
            let space_json = space.map_or_else(|| "null".to_owned(), |id| id.to_string());
            ("gpu.fault", format!("{{\"space\":{space_json},\"stopped\":{stopped}}}"))
        }
        SessionEvent::QueueTimeout { queue, fence_value } => {
            ("gpu.queue_stall", format!("{{\"queue\":{queue},\"fence_value\":{fence_value}}}"))
        }
        SessionEvent::PresentToken { context, token } => (
            "gpu.present",
            format!(
                "{{\"layer\":\"present_token\",\"context\":{context},\
                 \"token\":[{},{},{}]}}",
                token[0], token[1], token[2]
            ),
        ),
        SessionEvent::FrameDone { windows_frame, present_time, slot } => {
            let slot_json = slot.map_or_else(|| "null".to_owned(), |s| s.to_string());
            (
                "gpu.present",
                format!(
                    "{{\"layer\":\"frame_done\",\"windows_frame\":{windows_frame},\
                     \"present_time\":{present_time},\"slot\":{slot_json}}}"
                ),
            )
        }
        SessionEvent::VmPaused => ("vm.pause", "{\"state\":\"paused\"}".to_owned()),
        SessionEvent::VmResumed { paused_ms } => {
            ("vm.pause", format!("{{\"state\":\"resumed\",\"paused_ms\":{paused_ms}}}"))
        }
    }
}

fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("guesthouse-lens-log-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_owner_only_jsonl_with_all_event_kinds_and_escaping() {
        let dir = temp_dir("kinds");
        let mut log = LensLog::open(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES).unwrap();
        let mode = fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        log.write_events(&[
            StampedEvent {
                ts_ns: 100,
                event: SessionEvent::VramCapExceeded {
                    wanted_bytes: 512,
                    on_card_bytes: 4096,
                    cap_bytes: 4096,
                },
            },
            StampedEvent { ts_ns: 101, event: SessionEvent::GpuFault { space: Some(7), stopped: false } },
            StampedEvent { ts_ns: 102, event: SessionEvent::QueueTimeout { queue: 3, fence_value: 9 } },
            StampedEvent { ts_ns: 103, event: SessionEvent::PresentToken { context: 12, token: [1, 2, 3] } },
            StampedEvent {
                ts_ns: 104,
                event: SessionEvent::FrameDone { windows_frame: 55, present_time: 999, slot: Some(2) },
            },
            StampedEvent { ts_ns: 105, event: SessionEvent::VmPaused },
            StampedEvent { ts_ns: 106, event: SessionEvent::VmResumed { paused_ms: 420 } },
        ]);
        log.write_video_use(VideoUse { on_card: 2048, spilled: 128, cap: Some(8192) });

        let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(lines.iter().all(|l| l.len() <= MAX_EVENT_LINE_BYTES));
        let pid = std::process::id();
        assert!(lines[0].contains(&format!("\"id\":\"h{pid}-1\"")), "{}", lines[0]);
        assert!(lines[0].contains("\"vm\":\"win\\\"test\\\\1\""));
        assert!(lines[0].contains("\"kind\":\"gpu.vram\""));
        assert!(lines[1].contains("\"kind\":\"gpu.fault\""));
        assert!(lines[2].contains("\"kind\":\"gpu.queue_stall\""));
        assert!(lines[3].contains("\"layer\":\"present_token\""));
        assert!(lines[4].contains("\"layer\":\"frame_done\""));
        assert!(lines[5].contains("\"state\":\"paused\""));
        assert!(lines[6].contains("\"paused_ms\":420"));
        assert!(lines[7].contains("\"spilled_bytes\":128"));
        // Reopening in append mode produces valid JSONL with PID-prefixed IDs.
        drop(log);
        let mut reopened = LensLog::open(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES).unwrap();
        reopened.write_events(&[StampedEvent { ts_ns: 200, event: SessionEvent::VmPaused }]);
        let text2 = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert_eq!(text2.lines().count(), 9);
        assert!(text2.lines().last().unwrap().contains(&format!("\"id\":\"h{pid}-1\"")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_of_any_letters_is_one_json_string() {
        assert_eq!(escape_json("Büro \"PC\" 1 \\ 部屋\n\u{1}"), "Büro \\\"PC\\\" 1 \\\\ 部屋\\n\\u0001");
    }

    #[test]
    fn stops_writing_at_max_bytes() {
        let dir = temp_dir("cap");
        let mut log = LensLog::open(&dir, "vm", 200).unwrap();
        for i in 0..10 {
            log.write_events(&[StampedEvent { ts_ns: i, event: SessionEvent::VmPaused }]);
        }
        let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert_eq!(text.lines().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_symlink_at_log_path() {
        let dir = temp_dir("symlink");
        let target = dir.join("target.jsonl");
        fs::write(&target, "untouched\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(LENS_EVENTS_FILE)).unwrap();

        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
