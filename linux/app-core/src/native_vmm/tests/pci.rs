// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native `guesthouse-vmm` VFIO / `iommufd` PCI passthrough launcher and FD handover tests.

use super::*;
use crate::host_drives::FIRST_DRIVE_FD;
use crate::machine::{Drive, MAX_DRIVES};
use crate::vm_args::{SERIAL_FD, THROWAWAY_FDS};
use guesthouse_daemon::handover::KEPT_ABOVE;

#[test]
fn native_vmm_emits_iommufd_and_vfio_fd_args_without_fd_collisions_or_dev_vfio_binds() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Windows,
        drives: vec![Drive::new("usb-1"), Drive::new("usb-2")],
        pci_devices: vec!["0000:31:00.3".into(), "0000:31:00.4".into()],
        ..Machine::new("win", "Windows", "/vm/disk.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();

    let vfio0 = FIRST_VFIO_FD.to_string();
    let vfio1 = (FIRST_VFIO_FD + 1).to_string();
    let iommu = IOMMUFD_FD.to_string();
    assert_eq!(flag_value(&native.args, "--iommufd"), Some(iommu.as_str()));
    assert_eq!(flag_values(&native.args, "--vfio-fd"), vec![vfio0.as_str(), vfio1.as_str()]);

    // Verify zero FD overlap across GPU-PV memfds, host drives, throwaway, serial, iommufd, and VFIO.
    let mut used = BTreeSet::new();
    for fd in [Part::Window.descriptor(), Part::Ram.descriptor(), SERIAL_FD, IOMMUFD_FD] {
        assert!(used.insert(fd), "duplicate inherited FD {fd}");
    }
    for i in 0..MAX_DRIVES {
        assert!(used.insert(FIRST_DRIVE_FD + i as RawFd), "drive FD collision");
    }
    for fd in THROWAWAY_FDS {
        assert!(used.insert(fd), "throwaway FD collision");
    }
    for i in 0..MAX_PCI_DEVICES {
        let fd = FIRST_VFIO_FD + i as RawFd;
        assert!(fd < KEPT_ABOVE, "VFIO FD {fd} must stay below KEPT_ABOVE ({KEPT_ABOVE})");
        assert!(used.insert(fd), "VFIO FD {fd} collided with another inherited FD");
    }

    // Even under bubblewrap, zero /dev/vfio or /dev/iommu path binds are added.
    let bwrap_host = NamespaceHost {
        direct_namespaces: false,
        bwrap_namespaces: true,
        bwrap: Some(PathBuf::from("/usr/bin/bwrap")),
        landlock_abi: SIGNAL_SCOPE_ABI,
        seccomp: true,
    };
    let wrapped = NativeVmmLaunchPlan::build_with_namespaces(&plan, &machine, &bins, &bwrap_host).unwrap();
    assert_eq!(flag_value(&wrapped.args, "--iommufd"), Some(iommu.as_str()));
    assert_eq!(flag_values(&wrapped.args, "--vfio-fd"), vec![vfio0.as_str(), vfio1.as_str()]);
    assert!(
        !wrapped.args.iter().any(|arg| arg.contains("/dev/vfio") || arg.contains("/dev/iommu")),
        "bwrap must never bind /dev/vfio or /dev/iommu: {:?}",
        wrapped.args
    );
}

#[test]
fn native_vmm_omits_vfio_args_when_empty_and_rejects_over_limit() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine =
        Machine { kind: Kind::Plain, ..Machine::new("plain", "Plain", "/vm/disk.raw", "/vm/vars.fd") };
    let plain_plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let native = NativeVmmLaunchPlan::build(&plain_plan, &machine, &bins).unwrap();
    assert_eq!(flag_value(&native.args, "--iommufd"), None);
    assert!(flag_values(&native.args, "--vfio-fd").is_empty());

    let too_many = VmPlan {
        pci_devices: (0..=MAX_PCI_DEVICES).map(|i| format!("0000:31:00.{i}")).collect(),
        ..plain_plan
    };
    let err = NativeVmmLaunchPlan::build(&too_many, &machine, &bins).unwrap_err();
    assert!(err.0.contains("at most"), "{err}");
}
