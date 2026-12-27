//! The task program keeps a machine's output until the machine is gone, through the end of the login
//! session both were started in.

#![cfg(target_os = "linux")]

use guesthouse_app_core::capped_log::KEEP_LOG;
use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn what_a_machine_says_after_a_logout_is_still_in_its_log() {
    let file = std::env::temp_dir().join(format!("guesthouse-keep-log-{}", std::process::id()));
    let _ = fs::remove_file(&file);
    let mut keeper = Command::new(env!("CARGO_BIN_EXE_guesthouse-task"))
        .args([KEEP_LOG.as_ref(), file.as_os_str(), "4096".as_ref()])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut machine = keeper.stdin.take().unwrap();
    machine.write_all(b"started\n").unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while fs::read(&file).unwrap_or_default() != b"started\n" {
        assert!(Instant::now() < end, "the log was never written");
        std::thread::sleep(Duration::from_millis(5));
    }

    // What systemd sends every process of a session that ends.
    for signal in [Signal::TERM, Signal::HUP] {
        kill_process(Pid::from_child(&keeper), signal).unwrap();
    }
    std::thread::sleep(Duration::from_millis(200));
    machine.write_all(b"stopped\n").expect("the log's keeper is gone before its machine");
    drop(machine);

    assert!(keeper.wait().unwrap().success());
    let kept = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    assert_eq!(kept, b"started\nstopped\n");
}
