//! What an agent's door does when the agent is to go.

use super::door::{Door, End};
use super::tests::{Folder, TOKEN, rest};
use super::turn::Way;
use super::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{sleep, spawn};

/// The door, its address, and the token file's folder, which is to outlive it.
fn open_door() -> (Door, SocketAddr, Folder) {
    let folder = Folder::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let here = Ipv4Addr::LOCALHOST.into();
    let door = Door::open(listener, here, folder.token(), Duration::from_secs(5)).unwrap();
    (door, address, folder)
}

/// What came in another way is asked for once nobody is at the door, and that it ended is for good.
#[test]
fn an_agent_waits_for_what_runs_beside_the_door() {
    let (door, address, _folder) = open_door();
    let (is_idle, asked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (idle, seen) = (is_idle.clone(), asked.clone());
    let rest = move || {
        seen.store(true, Ordering::Relaxed);
        idle.load(Ordering::Relaxed)
    };
    // Somebody whose line hasn't come yet.
    let waiting = TcpStream::connect(address).unwrap();
    sleep(Duration::from_millis(100));
    let serving = spawn(move || door.serve(|script| Some(script.to_owned()), || Way::WhenIdle, rest));
    sleep(Duration::from_millis(1500));
    assert!(!asked.load(Ordering::Relaxed), "somebody is at the door");
    drop(waiting);
    sleep(Duration::from_millis(500));
    assert!(asked.load(Ordering::Relaxed) && !serving.is_finished());
    is_idle.store(true, Ordering::Relaxed);
    assert_eq!(serving.join().unwrap(), End::Changed);
}

/// An agent that is to go now lets those finish who are there, and takes all again if it stays.
#[test]
fn a_door_that_is_held_lets_nobody_in_until_it_is_not() {
    let (door, address, _folder) = open_door();
    let is_held = Arc::new(AtomicBool::new(false));
    let held = is_held.clone();
    let ways = move || if held.load(Ordering::Relaxed) { Way::Now } else { Way::Stay };
    spawn(move || door.serve(|script| Some(script.to_owned()), ways, || false));
    let ask = |mut stream: TcpStream| {
        // It may be closed before this is written.
        let _ = writeln!(stream, "{TOKEN} YQ==");
        let mut said = String::new();
        let _ = stream.read_to_string(&mut said);
        said
    };
    let there = TcpStream::connect(address).unwrap();
    sleep(Duration::from_millis(100));
    is_held.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1200));
    assert_eq!(ask(TcpStream::connect(address).unwrap()), "");
    assert_eq!(ask(there), "a");
    is_held.store(false, Ordering::Relaxed);
    sleep(Duration::from_millis(300));
    assert_eq!(ask(TcpStream::connect(address).unwrap()), "a");
}

/// A script can take longer than a hand-over waits, and what comes in another way has to be refused meanwhile.
#[test]
fn an_agent_hears_of_a_hand_over_while_a_script_runs() {
    let (door, address, _folder) = open_door();
    let (runs, heard) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (is_running, hears) = (runs.clone(), heard.clone());
    let run = move |script: &str| {
        runs.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(10);
        while !heard.load(Ordering::SeqCst) {
            if Instant::now() > until {
                return Some("nobody was asked".to_owned());
            }
            sleep(Duration::from_millis(20));
        }
        Some(script.to_owned())
    };
    let ways = move || {
        if !is_running.load(Ordering::SeqCst) {
            return Way::Stay;
        }
        hears.store(true, Ordering::SeqCst);
        Way::Now
    };
    let serving = spawn(move || door.serve(run, ways, || true));
    let mut asking = TcpStream::connect(address).unwrap();
    writeln!(asking, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(asking), "a", "it has its answer all the same");
    assert_eq!(serving.join().unwrap(), End::Changed);
}
