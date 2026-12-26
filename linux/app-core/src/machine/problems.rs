//! Validation of a machine's saved settings, independent of host state.

use super::drive::drive_name_problem;
use super::{
    Kind, MAX_DRIVES, MAX_REFRESH_HZ, MIN_CORES, MIN_RAM_GIB, MIN_REFRESH_HZ, Machine, SCREENS,
    refresh_limits, valid_id,
};
use crate::{account, network, pci};
use std::path::Path;

impl Machine {
    /// Says what is wrong with these settings, whatever the host. `max_vram_gib` is what the card allows.
    pub fn problems(&self, max_vram_gib: u32) -> Vec<String> {
        let mut found = Vec::new();
        if !valid_id(&self.id) {
            found.push("The machine's id can only hold small letters, digits and dashes.".to_owned());
        }
        if self.name.trim().is_empty() || self.name.chars().any(guesthouse_basics::text::is_hidden) {
            found.push("The machine needs a name.".to_owned());
        }
        found.extend(account::name_problem(self.kind, &self.user));
        if self.windows_server.is_some() && (self.kind != Kind::Windows || !self.installing) {
            found.push("A Windows Server image is only for a pending Windows install.".to_owned());
        }
        // Windows has its limits, and the daemon needs its share. A plain machine only needs to boot.
        let (least_cores, least_ram) =
            if self.kind == Kind::Windows { (MIN_CORES, MIN_RAM_GIB) } else { (1, 1) };
        if self.cores < least_cores {
            found.push(format!("Cores must be a whole number, at least {least_cores}."));
        }
        if self.ram_gib < least_ram {
            found.push(format!("RAM must be a whole number of GiB, at least {least_ram}."));
        }
        if !SCREENS.contains(&self.screen.as_str()) {
            found.push(format!("The screen size must be one of {}.", SCREENS.join(", ")));
        }
        if !(MIN_REFRESH_HZ..=MAX_REFRESH_HZ).contains(&self.refresh_hz)
            || self.macos()
                && self.macos_refresh_hz.is_some_and(|hz| !(MIN_REFRESH_HZ..=MAX_REFRESH_HZ).contains(&hz))
        {
            found.push(refresh_limits());
        }
        for path in [&self.disk, &self.vars, &self.iso, &self.share] {
            if !path.is_empty() && !Path::new(path).is_absolute() {
                found.push(format!("{path} must be a full path on this PC."));
            }
        }
        found.extend(self.network_problems());
        found.extend(self.drive_problems());
        found.extend(self.pci_problems());
        found.extend(self.system_drive_problems());
        if self.vram_gib > max_vram_gib {
            found.push(format!("The video memory cap must be a whole number up to {max_vram_gib} GiB."));
        }
        found
    }

    /// What is wrong with the list of host PCI devices, independent of host sysfs state.
    fn pci_problems(&self) -> Vec<String> {
        let mut found = Vec::new();
        if (self.macos() || self.android()) && !self.pci_devices.is_empty() {
            found.push("PCI passthrough is not supported on macOS or Android machines.".to_owned());
        }
        if self.pci_devices.len() > pci::MAX_PCI_DEVICES {
            found.push(format!("A machine can have {} PCI devices at most.", pci::MAX_PCI_DEVICES));
        }
        for (at, bdf) in self.pci_devices.iter().enumerate() {
            if let Some(problem) = pci::bdf_problem(bdf) {
                found.push(problem);
            } else if self.pci_devices[..at].iter().any(|before| before == bdf) {
                found.push(format!("PCI device {bdf} is given twice."));
            }
        }
        found
    }

    /// What is wrong with the list of drives and extra virtual disks, whatever the host has.
    fn drive_problems(&self) -> Vec<String> {
        let mut found = Vec::new();
        // Ubuntu's machine line has no AHCI controller to put them on.
        if self.kind == Kind::Linux && !self.drives.is_empty() {
            found.push("Drives are for Windows and plain machines.".to_owned());
        }
        if (self.kind == Kind::Linux || self.android()) && !self.extra_disks.is_empty() {
            found.push("Extra virtual disks are for Windows, plain, and macOS machines.".to_owned());
        }
        if self.drives.len() + self.extra_disks.len() > MAX_DRIVES {
            found.push(format!("A machine can have {MAX_DRIVES} drives at most."));
        }
        for (at, drive) in self.drives.iter().enumerate() {
            found.extend(drive.partition_problems());
            let named_before = self.drives[..at].iter().any(|before| before.id == drive.id);
            if let Some(problem) = drive_name_problem(&drive.id) {
                found.push(problem);
            } else if named_before {
                // Some of a drive and some more of it would be two disks with one GUID.
                found.push(format!("{} is given twice.", drive.id));
            }
        }
        for (at, disk) in self.extra_disks.iter().enumerate() {
            let path = Path::new(&disk.path);
            if disk.path.is_empty() || !path.is_absolute() {
                found.push(format!("{} must be a full path on this PC.", disk.path));
            } else if disk.path == self.disk {
                found.push(format!("{} is already this machine's main disk.", disk.path));
            } else if self.extra_disks[..at].iter().any(|before| before.path == disk.path) {
                found.push(format!("{} is attached twice.", disk.path));
            }
        }
        found
    }

    pub fn network_problems(&self) -> Vec<String> {
        let mut found = network::forward_list_problems(&self.forwards);
        if let Some(problem) = network::bridge_name_problem(&self.bridge) {
            found.push(problem);
        } else if let Some(problem) =
            Some(&self.mac).filter(|mac| !mac.is_empty()).and_then(|mac| network::mac_problem(mac))
        {
            found.push(problem);
        } else if self.network_mode == network::Mode::Bridged && self.mac.is_empty() {
            found.push("A bridged machine needs its own MAC address.".to_owned());
        }
        found.extend(network::interface_name_problem(&self.only_through));
        found.extend(network::dns_problem(&self.dns));
        found
    }
}
