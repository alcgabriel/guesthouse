//! Pre-opening `/dev/iommu` and VFIO device cdevs for jailed QEMU and `guesthouse-vmm`.
//!
//! Opening both before spawning bubblewrap / `guesthouse-jail` and passing them at fixed descriptor
//! numbers (`IOMMUFD_FD`, `FIRST_VFIO_FD..`) means neither QEMU nor `guesthouse-vmm` needs
//! `/dev/vfio` or `/dev/iommu` path grants in bubblewrap or Landlock.

use super::{FIRST_VFIO_FD, IOMMUFD_FD, MAX_PCI_DEVICES, VFIO_DRIVER, inspect_device, parse_bdf};
use crate::context::Context;
use crate::failure::{Failure, Result};
use guesthouse_daemon::handover::{KEPT_ABOVE, leave_open_at};
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{OwnedFd, RawFd};
use std::path::Path;
use std::process::Command;

/// Opened `/dev/iommu` and `/dev/vfio/devices/vfioN` descriptors handed to QEMU or `guesthouse-vmm`.
#[derive(Debug, Default)]
pub struct OpenPciDevices {
    iommufd: Option<OwnedFd>,
    devices: Vec<OwnedFd>,
}

impl OpenPciDevices {
    /// Opens `/dev/iommu` and each configured PCI device's VFIO cdev. A failure leaves none open.
    pub fn open(context: &Context, bdfs: &[String]) -> Result<Self> {
        if bdfs.is_empty() {
            return Ok(Self::default());
        }
        if bdfs.len() > MAX_PCI_DEVICES {
            return Err(Failure(format!("A machine can have {MAX_PCI_DEVICES} PCI devices at most.")));
        }
        let iommufd = open_iommu_dev(&context.iommu_dev)?;
        let mut devices = Vec::with_capacity(bdfs.len());
        for raw_bdf in bdfs {
            let bdf = parse_bdf(raw_bdf)
                .ok_or_else(|| Failure(format!("{raw_bdf} is not a valid PCI address.")))?;
            let info = inspect_device(context, &bdf)
                .ok_or_else(|| Failure(format!("PCI device {bdf} is missing.")))?;
            if let Some(block) = info.blocks.first() {
                return Err(Failure(block.message()));
            }
            if !info.device.bound_to_vfio() {
                return Err(Failure(format!(
                    "PCI device {bdf} is not bound to {VFIO_DRIVER}. Run `guesthouse-vm pci setup {bdf}` first."
                )));
            }
            let cdev = info.device.vfio_cdev.ok_or_else(|| {
                Failure(format!(
                    "PCI device {bdf} has no VFIO character device under vfio-dev. Ensure CONFIG_VFIO_DEVICE_CDEV is enabled."
                ))
            })?;
            let node = context.vfio_devices.join(&cdev);
            devices.push(open_vfio_cdev(&bdf, &node)?);
        }
        Ok(Self { iommufd: Some(iommufd), devices })
    }

    /// Leaves `/dev/iommu` at [`IOMMUFD_FD`] and each VFIO cdev from [`FIRST_VFIO_FD`] on.
    pub fn hand_to(&self, command: &mut Command) {
        let Some(iommufd) = &self.iommufd else { return };
        let mut placed: Vec<(&OwnedFd, RawFd)> = Vec::with_capacity(1 + self.devices.len());
        placed.push((iommufd, IOMMUFD_FD));
        placed.extend(self.devices.iter().zip(FIRST_VFIO_FD..));
        leave_open_at(command, &placed);
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }
}

fn open_iommu_dev(path: &Path) -> Result<OwnedFd> {
    let file = OpenOptions::new().read(true).write(true).open(path).map_err(|error| {
        match Errno::from_io_error(&error) {
            Some(Errno::NOENT) => Failure(format!(
                "{} is missing. Jailed PCI passthrough needs Linux 6.2+ with CONFIG_IOMMUFD enabled.",
                path.display()
            )),
            Some(Errno::ACCESS | Errno::PERM) => Failure(format!(
                "This user cannot open {}. Run `guesthouse-vm pci setup <BDF>` to grant access.",
                path.display()
            )),
            _ => Failure(format!("Could not open {}: {error}.", path.display())),
        }
    })?;
    Ok(fcntl_dupfd_cloexec(&file, KEPT_ABOVE).map_err(io::Error::from)?)
}

fn open_vfio_cdev(bdf: &str, node: &Path) -> Result<OwnedFd> {
    let file = OpenOptions::new().read(true).write(true).open(node).map_err(|error| {
        match Errno::from_io_error(&error) {
            Some(Errno::BUSY) => {
                Failure(format!("PCI device {bdf} is already in use by another VM or process."))
            }
            Some(Errno::ACCESS | Errno::PERM) => Failure(format!(
                "This user cannot open {} for {bdf}. Run `guesthouse-vm pci setup {bdf}` to grant access.",
                node.display()
            )),
            Some(Errno::NOENT) => {
                Failure(format!("VFIO device node {} is missing for {bdf}.", node.display()))
            }
            _ => Failure(format!("Could not open {} for {bdf}: {error}.", node.display())),
        }
    })?;
    Ok(fcntl_dupfd_cloexec(&file, KEPT_ABOVE).map_err(io::Error::from)?)
}
