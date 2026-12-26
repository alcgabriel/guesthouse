//! PCI device inspection, safety checks, setup commands, and VFIO FD handover for QEMU.
//!
//! Each device is identified by its canonical lowercase BDF (`dddd:bb:dd.f`, supporting any 16-bit
//! PCI domain). Before passing a device to jailed QEMU, Guesthouse opens `/dev/iommu` and each
//! device's `/dev/vfio/devices/vfioN` cdev in the parent process and passes them as inherited file
//! descriptors so bubblewrap and Landlock need no `/dev/vfio` path grants.

mod inspect;
mod open;
mod setup;
#[cfg(test)]
mod tests;

pub use inspect::{
    PciDevice, PciGroupInfo, SafetyBlock, UsbAttached, UsbControllerSummary, inspect_device, pci_devices,
};
pub use open::OpenPciDevices;
pub use setup::{access_command, vfio_access_ready};

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::native_limits::check_pci_devices;
use crate::vmm_backend::runs_native;
use std::collections::BTreeSet;
use std::os::fd::RawFd;

/// Maximum PCI devices per machine. Fits in inherited FDs 58..=63 below `KEPT_ABOVE` (64).
pub const MAX_PCI_DEVICES: usize = 6;
/// Inherited FD for `/dev/iommu`, clear of serial (56) and below `KEPT_ABOVE` (64).
pub const IOMMUFD_FD: RawFd = 57;
/// First inherited FD for `/dev/vfio/devices/vfioN` cdevs (`58..64`).
pub const FIRST_VFIO_FD: RawFd = 58;
/// QEMU QOM object id for the shared `iommufd` backend.
pub const IOMMUFD_ID: &str = "iommufd0";
pub const VFIO_DRIVER: &str = "vfio-pci";
pub const IOMMU_DEV: &str = "/dev/iommu";
pub const VFIO_DEVICES_DIR: &str = "/dev/vfio/devices";

/// Validates and canonicalizes a PCI BDF (`dddd:bb:dd.f`) to lowercase.
///
/// Accepts any 16-bit domain (`0000`..`ffff`), 8-bit bus (`00`..`ff`), 5-bit device (`00`..`1f`),
/// and 3-bit function (`0`..`7`).
pub fn parse_bdf(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let mut colon = trimmed.split(':');
    let domain_str = colon.next()?;
    let bus_str = colon.next()?;
    let dev_fn_str = colon.next()?;
    if colon.next().is_some() {
        return None;
    }
    let (dev_str, func_str) = dev_fn_str.split_once('.')?;
    if domain_str.len() != 4 || bus_str.len() != 2 || dev_str.len() != 2 || func_str.len() != 1 {
        return None;
    }
    if !domain_str.bytes().all(|b| b.is_ascii_hexdigit())
        || !bus_str.bytes().all(|b| b.is_ascii_hexdigit())
        || !dev_str.bytes().all(|b| b.is_ascii_hexdigit())
        || !matches!(func_str.as_bytes()[0], b'0'..=b'7')
    {
        return None;
    }
    let domain = u16::from_str_radix(domain_str, 16).ok()?;
    let bus = u8::from_str_radix(bus_str, 16).ok()?;
    let dev = u8::from_str_radix(dev_str, 16).ok()?;
    if dev > 0x1f {
        return None;
    }
    let func = func_str.as_bytes()[0] - b'0';
    Some(format!("{domain:04x}:{bus:02x}:{dev:02x}.{func}"))
}

/// Whether `text` is already in canonical lowercase `dddd:bb:dd.f` form.
pub fn is_canonical_bdf(text: &str) -> bool {
    parse_bdf(text).as_deref() == Some(text)
}

/// Explains why `text` is not a valid canonical PCI BDF, if it is not.
pub fn bdf_problem(text: &str) -> Option<String> {
    (!is_canonical_bdf(text)).then(|| {
        format!("{text} is not a valid PCI address. Expected lowercase dddd:bb:dd.f, like 0000:31:00.3.")
    })
}

/// Adds a PCI device to `machine` after validating BDF format, backend support, and safety blocks.
///
/// Setup-solvable issues (not yet bound to `vfio-pci` or missing udev permissions) are allowed here
/// so the user can configure the device and run the generated `sudo` commands before starting.
pub fn add_pci_device(context: &Context, machine: &mut Machine, raw_bdf: &str) -> Result<PciGroupInfo> {
    let bdf = parse_bdf(raw_bdf).ok_or_else(|| {
        Failure(format!(
            "{} is not a valid PCI address. Expected dddd:bb:dd.f, like 0000:31:00.3.",
            raw_bdf.trim()
        ))
    })?;
    if runs_native(machine) {
        let mut probe = machine.clone();
        probe.pci_devices.push(bdf.clone());
        check_pci_devices(&probe)?;
    }
    if machine.macos() || machine.android() {
        return Err(Failure::new("PCI passthrough is not supported on macOS or Android machines."));
    }
    if machine.pci_devices.contains(&bdf) {
        return Err(Failure(format!("PCI device {bdf} is already attached to {}.", machine.name)));
    }
    if machine.pci_devices.len() >= MAX_PCI_DEVICES {
        return Err(Failure(format!("A machine can have {MAX_PCI_DEVICES} PCI devices at most.")));
    }
    let info =
        inspect_device(context, &bdf).ok_or_else(|| Failure(format!("No PCI device was found at {bdf}.")))?;
    if let Some(block) = info.hard_blocks().into_iter().next() {
        return Err(Failure(block.message()));
    }
    let before = machine.pci_devices.clone();
    machine.pci_devices.push(bdf);
    if let Err(error) = machine.save(context) {
        machine.pci_devices = before;
        return Err(error);
    }
    Ok(info)
}

/// Removes a PCI device from `machine`.
pub fn remove_pci_device(context: &Context, machine: &mut Machine, raw_bdf: &str) -> Result<()> {
    let canonical = parse_bdf(raw_bdf);
    let before = machine.pci_devices.len();
    machine.pci_devices.retain(|item| item != raw_bdf && canonical.as_deref() != Some(item.as_str()));
    if machine.pci_devices.len() == before {
        return Err(Failure(format!("PCI device {} is not attached to {}.", raw_bdf.trim(), machine.name)));
    }
    machine.save(context)
}

/// Checks every reason `machine.pci_devices` prevents starting right now.
pub fn pci_start_problems(context: &Context, machine: &Machine, running_others: &[Machine]) -> Vec<String> {
    if machine.pci_devices.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    if runs_native(machine) {
        if let Err(failure) = check_pci_devices(machine) {
            found.push(failure.0);
        }
        return found;
    }
    let other_groups = running_pci_groups(context, running_others);
    let mut checked_iommu_dev = false;
    for bdf in &machine.pci_devices {
        if let Some(problem) = bdf_problem(bdf) {
            found.push(problem);
            continue;
        }
        let Some(info) = inspect_device(context, bdf) else {
            found.push(format!(
                "PCI device {bdf} is missing. Check the address or remove it from the machine's settings."
            ));
            continue;
        };
        if let Some((owner, conflict)) = running_conflict(&info, running_others, &other_groups) {
            found.push(format!("PCI device {bdf} {conflict} in use by {owner}, which is running."));
            continue;
        }
        let mut blocked = false;
        for block in &info.blocks {
            found.push(block.message());
            blocked = true;
        }
        if !info.device.bound_to_vfio() {
            let current = info.device.driver.as_deref().unwrap_or("no driver");
            found.push(format!(
                "PCI device {bdf} is bound to {current}, not {VFIO_DRIVER}. Run `guesthouse-vm pci setup {bdf}` first."
            ));
            blocked = true;
        }
        if blocked {
            continue;
        }
        if !checked_iommu_dev {
            checked_iommu_dev = true;
            if !context.iommu_dev.exists() {
                found.push(format!(
                    "{} is missing. Jailed PCI passthrough needs Linux 6.2+ with CONFIG_IOMMUFD enabled.",
                    context.iommu_dev.display()
                ));
            } else if !(context.may_open)(&context.iommu_dev) {
                found.push(format!(
                    "This user cannot open {}. Run `guesthouse-vm pci setup {bdf}` to grant access.",
                    context.iommu_dev.display()
                ));
            }
        }
        match &info.device.vfio_cdev {
            None => found.push(format!(
                "PCI device {bdf} has no VFIO character device under vfio-dev. Ensure CONFIG_VFIO_DEVICE_CDEV is enabled and the device is bound to {VFIO_DRIVER}."
            )),
            Some(cdev) => {
                let node = context.vfio_devices.join(cdev);
                if !node.exists() {
                    found.push(format!(
                        "VFIO device node {} is missing for {bdf}.",
                        node.display()
                    ));
                } else if !(context.may_open)(&node) {
                    found.push(format!(
                        "This user cannot open {} for {bdf}. Run `guesthouse-vm pci setup {bdf}` to grant access.",
                        node.display()
                    ));
                }
            }
        }
    }
    found
}

fn running_pci_groups(context: &Context, running: &[Machine]) -> Vec<(String, BTreeSet<u32>)> {
    running
        .iter()
        .filter(|other| !other.pci_devices.is_empty())
        .map(|other| {
            let groups = other
                .pci_devices
                .iter()
                .filter_map(|bdf| inspect_device(context, bdf).and_then(|info| info.device.iommu_group))
                .collect();
            (other.name.clone(), groups)
        })
        .collect()
}

fn running_conflict<'a>(
    info: &PciGroupInfo,
    running: &'a [Machine],
    other_groups: &'a [(String, BTreeSet<u32>)],
) -> Option<(&'a str, &'static str)> {
    if let Some(other) = running.iter().find(|other| other.pci_devices.contains(&info.device.bdf)) {
        return Some((&other.name, "is"));
    }
    let group = info.device.iommu_group?;
    other_groups
        .iter()
        .find(|(_, groups)| groups.contains(&group))
        .map(|(name, _)| (name.as_str(), "shares an IOMMU group with a device"))
}
