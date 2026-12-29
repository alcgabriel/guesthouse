use super::agent_sock::{AgentSockConnector, leads_to_agent, leads_to_agent_for_uid};
use super::connect::{GuestConnector, GuestPathStyle, WireMode};
use crate::context::Context;
use crate::linux::amd::{AmdMode, amd_mode, fallback_file};
use crate::linux::guest_says::SERIAL_LOG;
use crate::machine::{Kind, Machine};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::tasks::{TaskRecord, write_task};
use crate::testing::{Scratch, scratch_context};
use guesthouse_guest_exec::ExecError;
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use rustix::process::{Uid, geteuid};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn make_machine(context: &Context, id: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, id, &format!("/d/{id}.qcow2"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

fn mark_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(slot_obj).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

fn other_uid() -> Uid {
    Uid::from_raw(geteuid().as_raw().wrapping_add(1))
}

#[test]
fn is_ready_and_connect_require_running_machine_and_valid_owned_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "win", Kind::Windows);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);

    // 1. Stopped VM: even with a valid socket on disk, leads_to_agent is false and connect -> VmNotRunning.
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning);
    assert!(err.message.contains("not running"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 2. Starting VM (busy task, not running): leads_to_agent is false and connect -> VmNotRunning.
    let starting = make_machine(&context, "starting-win", Kind::Windows);
    fake_process(&context, 90, &["guesthouse-task", "start", "starting-win"], &[], "");
    write_task(
        &context,
        None,
        &TaskRecord { action: "start".into(), machine: "starting-win".into(), pid: 90, ..Default::default() },
    )
    .unwrap();
    assert!(!leads_to_agent(&context, &starting));
    let err = AgentSockConnector::new(context.clone(), starting).connect().err().unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning);

    // 3. Running VM on slot 0 with owned socket -> ready and connects cleanly.
    mark_running(&context, &machine, 40, None);
    assert!(leads_to_agent(&context, &machine));
    let mut stream = AgentSockConnector::new(context.clone(), machine.clone()).connect().unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    stream.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    peer.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    drop((stream, peer, listener));

    // 4. Wrong UID rejected by both leads_to_agent_for_uid and connect without dialing listener.
    let listener = UnixListener::bind(scratch.path("uid-sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _ = fs::remove_file(&sock);
    let real_listener = UnixListener::bind(&sock).unwrap();
    real_listener.set_nonblocking(true).unwrap();
    assert!(!leads_to_agent_for_uid(&context, &machine, other_uid()));
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_expected_uid(other_uid())
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("another user"), "{err:?}");
    assert_eq!(real_listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    drop((real_listener, listener));

    // 5. Missing socket -> leads_to_agent false and AgentUnreachable.
    let _ = fs::remove_file(&sock);
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);

    // 6. Regular file -> leads_to_agent false and AgentUnreachable.
    fs::write(&sock, b"not a socket").unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("not a Unix socket"), "{err:?}");
    let _ = fs::remove_file(&sock);

    // 7. Symlink to a real listening socket -> leads_to_agent false, AgentUnreachable, listener untouched.
    let target = scratch.path("real-elsewhere.sock");
    let target_listener = UnixListener::bind(&target).unwrap();
    target_listener.set_nonblocking(true).unwrap();
    symlink(&target, &sock).unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("symbolic link"), "{err:?}");
    assert_eq!(target_listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    drop(target_listener);

    // 8. Non-zero slot (slot 2): resolves `<run-2>/agent.sock`, not slot 0's run folder.
    let machine2 = make_machine(&context, "linux-slot2", Kind::Linux);
    mark_running(&context, &machine2, 42, Some(2));
    let slot2 = slots::number(2);
    context.make_run_folder(Some(slot2)).unwrap();
    let sock2 = context.run_folder(Some(slot2)).join(AGENT_SOCKET_NAME);
    assert!(!leads_to_agent(&context, &machine2));
    let listener2 = UnixListener::bind(&sock2).unwrap();
    assert!(leads_to_agent(&context, &machine2));
    let _stream2 = AgentSockConnector::new(context, machine2).connect().unwrap();
    let (_peer2, _) = listener2.accept().unwrap();
}

#[test]
fn is_ready_and_connect_do_not_mutate_amd_fallback_mode() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine {
        kind: Kind::Linux,
        amd_gpu: "0000:7c:00.0".into(),
        ..Machine::new("amd-vm", "amd-vm", "/d/amd-vm.qcow2", "/v")
    };
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    mark_running(&context, &machine, 40, None);
    context.make_run_folder(None).unwrap();
    let serial = context.run_folder(None).join(SERIAL_LOG);
    fs::write(&serial, "guesthouse-amd failed eglinfo found llvmpipe\n").unwrap();

    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 1. Missing agent.sock: neither leads_to_agent nor connect may trigger amd_says learning.
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 2. Present agent.sock: neither leads_to_agent nor connect may mutate persistent boot mode.
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    assert!(leads_to_agent(&context, &machine));
    let _stream = AgentSockConnector::new(context.clone(), machine.clone()).connect().unwrap();
    let (_peer, _) = listener.accept().unwrap();
    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 3. Sanity check: learning status() on the exact same fixture DOES switch to Venus.
    let _ = crate::tasks::status(&context, &machine);
    assert_eq!(amd_mode(&context, &machine), AmdMode::Venus);
    assert!(fallback_file(&context, &machine).exists());
}

#[test]
fn for_socket_validates_symlink_non_socket_missing_and_uid() {
    let scratch = Scratch::new();

    // Missing socket -> AgentUnreachable.
    let missing = scratch.path("missing.sock");
    let err = AgentSockConnector::for_socket(missing, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);

    // Regular file -> AgentUnreachable.
    let regular = scratch.write("regular.sock", b"hello");
    let err = AgentSockConnector::for_socket(regular, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("not a Unix socket"), "{err:?}");

    // Symlink to a real socket -> AgentUnreachable, listener untouched.
    let real = scratch.path("real.sock");
    let listener = UnixListener::bind(&real).unwrap();
    listener.set_nonblocking(true).unwrap();
    let link = scratch.path("link.sock");
    symlink(&real, &link).unwrap();
    let err = AgentSockConnector::for_socket(link, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("symbolic link"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Wrong UID -> AgentUnreachable, listener untouched.
    let err = AgentSockConnector::for_socket(real.clone(), GuestPathStyle::Posix)
        .with_expected_uid(other_uid())
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("another user"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Valid owned socket -> succeeds.
    let mut stream = AgentSockConnector::for_socket(real, GuestPathStyle::Windows).connect().unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    stream.write_all(b"ok").unwrap();
    let mut buf = [0u8; 2];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
}

#[test]
fn path_style_and_wire_mode_follow_machine_kind_and_for_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    for (id, kind, expected_style) in [
        ("vm-windows", Kind::Windows, GuestPathStyle::Windows),
        ("vm-linux", Kind::Linux, GuestPathStyle::Posix),
        ("vm-plain", Kind::Plain, GuestPathStyle::Posix),
    ] {
        let machine = make_machine(&context, id, kind);
        let connector = AgentSockConnector::new(context.clone(), machine);
        assert_eq!(connector.path_style(), expected_style);
        assert_eq!(connector.wire_mode(), WireMode::V2Broker);
    }

    let win_sock = AgentSockConnector::for_socket(scratch.path("w.sock"), GuestPathStyle::Windows);
    assert_eq!(win_sock.path_style(), GuestPathStyle::Windows);
    assert_eq!(win_sock.wire_mode(), WireMode::V2Broker);

    let posix_sock = AgentSockConnector::for_socket(scratch.path("p.sock"), GuestPathStyle::Posix);
    assert_eq!(posix_sock.path_style(), GuestPathStyle::Posix);
    assert_eq!(posix_sock.wire_mode(), WireMode::V2Broker);
}

#[test]
fn cancel_before_after_status_and_after_connect_returns_cancelled_and_closes_stream() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "plain", Kind::Plain);
    mark_running(&context, &machine, 40, None);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    // 1. Pre-cancelled before connect: never dials listener.
    let cancel = Arc::new(AtomicBool::new(true));
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_cancel(cancel)
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    assert_eq!(err.message, "Nothing was started.");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 2. Cancel arrives right after status(): never dials listener.
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_cancel(cancel)
        .with_after_status_hook(Arc::new(move || flag.store(true, Ordering::Release)))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 3. Cancel arrives right after UnixStream connect: stream is shut down and Cancelled returned.
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let err = AgentSockConnector::new(context, machine)
        .with_cancel(cancel)
        .with_after_connect_hook(Arc::new(move || flag.store(true, Ordering::Release)))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(peer.read(&mut byte).unwrap(), 0, "cancelled connection must be shut down");
}
