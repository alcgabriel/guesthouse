//! QEMU VFIO + iommufd arguments for host PCI passthrough.
//!
//! When Guesthouse spawns QEMU, it pre-opens `/dev/iommu` at [`IOMMUFD_FD`] and each device's
//! `/dev/vfio/devices/vfioN` cdev from [`FIRST_VFIO_FD`] on. Passing those inherited FDs via
//! `-object iommufd,id=iommufd0,fd=57` and `-device vfio-pci,id=vfioN,fd=...,iommufd=iommufd0`
//! keeps bubblewrap and Landlock free of `/dev/vfio` path grants.
//!
//! Standalone mode (`drives_by_path.is_some()`) emits `-device vfio-pci,id=vfioN,host=<bdf>`
//! because no parent process hands over pre-opened descriptors.
//!
//! GPU-PV note: `gpupv-global` registers the 64 GiB `gpio` `memory-backend-file` directly in
//! `get_system_memory()`. On QEMU builds where `gpupv-global` does not mark `gpio` as a RAM
//! device or exclude it from VFIO DMA listeners, QEMU's VFIO listener attempts to DMA-map/pin
//! that window alongside guest RAM, requiring high `RLIMIT_MEMLOCK` (and a future `gpupv-global`
//! QEMU patch to skip DMA-mapping `gpio` on hosts with smaller RAM).

use super::arguments::words;
use super::{Boot, VmPlan};
use crate::machine::Machine;
use crate::pci::{FIRST_VFIO_FD, IOMMUFD_FD, IOMMUFD_ID};

fn supports_pci_passthrough(machine: &Machine, boot: &Boot) -> bool {
    let supported_boot =
        matches!(boot, Boot::Plain { .. } | Boot::Gpu | Boot::OwnLinux { .. } | Boot::Ubuntu(_));
    !machine.installing && supported_boot
}

impl VmPlan {
    /// PCI devices attached for this boot. Omitted during installs and unsupported guest kinds.
    pub(super) fn pci_devices_for(machine: &Machine, boot: &Boot) -> Vec<String> {
        if supports_pci_passthrough(machine, boot) { machine.pci_devices.clone() } else { Vec::new() }
    }

    /// QEMU `-object iommufd` and `-device vfio-pci` flags, placed last so guest PCI addresses stay stable.
    pub(super) fn pci_arguments(&self) -> Vec<String> {
        if self.pci_devices.is_empty() {
            return Vec::new();
        }
        let mut arguments = Vec::new();
        if self.drives_by_path.is_some() {
            for (index, bdf) in self.pci_devices.iter().enumerate() {
                arguments.extend(words(&["-device", &format!("vfio-pci,id=vfio{index},host={bdf}")]));
            }
            return arguments;
        }
        arguments.extend(words(&["-object", &format!("iommufd,id={IOMMUFD_ID},fd={IOMMUFD_FD}")]));
        for index in 0..self.pci_devices.len() {
            let fd = FIRST_VFIO_FD + index as i32;
            arguments.extend(words(&[
                "-device",
                &format!("vfio-pci,id=vfio{index},fd={fd},iommufd={IOMMUFD_ID}"),
            ]));
        }
        arguments
    }
}

#[cfg(test)]
mod tests {
    use crate::machine::{Kind, Machine};
    use crate::pci::{FIRST_VFIO_FD, IOMMUFD_FD, IOMMUFD_ID};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::{Boot, QemuJail, VmPlan, memory_files_in};
    use std::path::Path;

    fn windows_with_pci() -> Machine {
        Machine {
            pci_devices: vec!["0000:31:00.3".into(), "f312:00:00.0".into()],
            ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
        }
    }

    #[test]
    fn qemu_args_use_iommufd_and_handed_vfio_fds_without_vfio_jail_grants() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = windows_with_pci();
        let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        let args = plan.qemu_arguments();
        assert!(args.contains(&format!("iommufd,id={IOMMUFD_ID},fd={IOMMUFD_FD}")), "{args:?}");
        assert!(
            args.contains(&format!("vfio-pci,id=vfio0,fd={FIRST_VFIO_FD},iommufd={IOMMUFD_ID}")),
            "{args:?}"
        );
        assert!(
            args.contains(&format!("vfio-pci,id=vfio1,fd={},iommufd={IOMMUFD_ID}", FIRST_VFIO_FD + 1)),
            "{args:?}"
        );
        assert!(!args.iter().any(|word| word.contains("host=0000:31:00.3")));

        let jail = QemuJail {
            launcher: "/p/guesthouse-jail".into(),
            namespaces: true,
            qemu_sandbox: true,
            sound_socket: None,
            backing_files: Vec::new(),
        };
        let jail_plan = plan.qemu_jail_plan(&jail);
        assert!(
            !jail_plan
                .paths
                .iter()
                .any(|(_, path)| path.starts_with("/dev/vfio") || path == Path::new("/dev/iommu")),
            "pre-opened FDs need zero /dev/vfio or /dev/iommu jail grants: {:?}",
            jail_plan.paths
        );
    }

    #[test]
    fn standalone_args_use_host_bdf_and_install_omits_pci_devices() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = windows_with_pci();
        let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0)
            .standalone(memory_files_in(Path::new("/dev/shm"), slots::first()), Path::new("/dev/disk/by-id"));
        let args = plan.qemu_arguments();
        assert!(args.contains(&"vfio-pci,id=vfio0,host=0000:31:00.3".to_owned()), "{args:?}");
        assert!(args.contains(&"vfio-pci,id=vfio1,host=f312:00:00.0".to_owned()), "{args:?}");
        assert!(!args.iter().any(|word| word.contains("iommufd")));

        let installing = Machine { installing: true, ..machine };
        let install_plan = VmPlan::new(
            &context,
            &installing,
            Boot::Install { iso: "/m/win.iso".into(), answer: "/m/answer.iso".into() },
            slots::first(),
            0,
        );
        assert!(install_plan.pci_devices.is_empty());
        assert!(!install_plan.qemu_arguments().iter().any(|word| word.contains("vfio-pci")));

        let plain = Machine { kind: Kind::Plain, ..windows_with_pci() };
        let plain_plan = VmPlan::new(&context, &plain, Boot::Plain { iso: String::new() }, slots::first(), 0);
        assert_eq!(plain_plan.pci_devices.len(), 2);
    }
}
