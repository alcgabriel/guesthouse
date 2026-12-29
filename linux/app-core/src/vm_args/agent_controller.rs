//! The virtio-serial controller of a Windows machine. The guest's service takes it as the sign that
//! Windows runs in Guesthouse's VM and not on the PC itself, and starts the agent only while it's
//! there (guest/windows/app/src/controller.rs). On GPU boots it also carries the dedicated
//! `agent.sock` v2 port (`com.ruxn.guesthouse.agent.v2`), leaving the legacy TCP agent untouched.

use super::arguments::words;
use super::{Boot, VmPlan};

/// Beside the plugins' controller at 0x1c and the private link's card at 0x1e, so no device the guest
/// has already seen moves.
const AGENT_CONTROLLER: &str = "virtio-serial-pci,id=agent-serial,bus=pcie.0,addr=0x1d";
/// QEMU listens here in the run folder for the host `agent.sock` v2 broker.
pub const AGENT_V2_SOCKET: &str = "agent-guest.sock";
/// QEMU's name for the `agent.sock` v2 socket chardev.
pub const AGENT_V2_CHARDEV: &str = "agent-v2";
/// The port name inside the guest, carried on the existing `agent-serial` controller.
pub const AGENT_V2_PORT_NAME: &str = "com.ruxn.guesthouse.agent.v2";

impl VmPlan {
    pub(super) fn agent_controller_arguments(&self) -> Vec<String> {
        match self.boot {
            Boot::Install { .. } => words(&["-device", AGENT_CONTROLLER]),
            Boot::Gpu => words(&[
                "-device",
                AGENT_CONTROLLER,
                "-chardev",
                &self.listening_socket(AGENT_V2_CHARDEV, AGENT_V2_SOCKET),
                "-device",
                &format!(
                    "virtserialport,bus=agent-serial.0,chardev={AGENT_V2_CHARDEV},name={AGENT_V2_PORT_NAME}"
                ),
            ]),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::path::PathBuf;

    fn plan_args(machine: &Machine, boot: Boot) -> Vec<String> {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        VmPlan::new(&context, machine, boot, slots::first(), 0).qemu_arguments()
    }

    fn count_word(args: &[String], needle: &str) -> usize {
        args.iter().filter(|word| *word == needle).count()
    }

    /// Without it the guest's agent never starts, and an install waits for it until it gives up.
    #[test]
    fn windows_has_the_controller_its_agent_waits_for_from_the_install_on() {
        let windows = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
        let install = Boot::Install { iso: "/w.iso".into(), answer: PathBuf::from("/m/answer.iso") };
        let install_args = plan_args(&windows, install);
        assert_eq!(count_word(&install_args, AGENT_CONTROLLER), 1);
        assert!(!install_args.iter().any(|w| w.contains(AGENT_V2_PORT_NAME)));

        let gpu_args = plan_args(&windows, Boot::Gpu);
        assert_eq!(count_word(&gpu_args, AGENT_CONTROLLER), 1);
        let chardev =
            gpu_args.iter().find(|w| w.starts_with(&format!("socket,id={AGENT_V2_CHARDEV},"))).unwrap();
        assert!(chardev.contains(&format!("/{AGENT_V2_SOCKET},server=on,wait=off")), "{chardev}");
        assert!(gpu_args.iter().any(|w| {
            w == &format!(
                "virtserialport,bus=agent-serial.0,chardev={AGENT_V2_CHARDEV},name={AGENT_V2_PORT_NAME}"
            )
        }));
    }

    #[test]
    fn a_plain_machine_has_none() {
        let plain = Machine { kind: Kind::Plain, ..Machine::new("p", "P", "/m/disk.qcow2", "/m/vars.fd") };
        let args = plan_args(&plain, Boot::Plain { iso: String::new() });
        assert_eq!(count_word(&args, AGENT_CONTROLLER), 0);
        assert!(!args.iter().any(|w| w.contains(AGENT_V2_PORT_NAME)));
    }
}
