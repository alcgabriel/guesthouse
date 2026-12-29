//! `pci`: list host PCI devices, manage PCI passthrough on a machine, and print VFIO setup steps.

use super::args::PciChange;
use super::pick::find;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::pci::{
    PciGroupInfo, access_command, add_pci_device, inspect_device, pci_devices, remove_pci_device,
    vfio_access_ready,
};
use crate::tasks::{State, status};
use std::io::Write;

pub(super) fn run(context: &Context, change: &PciChange<'_>, out: &mut dyn Write) -> Result<()> {
    match change {
        PciChange::List { machine: None } => list_host(context, out),
        PciChange::List { machine: Some(name) } => list_machine(context, name, out),
        PciChange::Add { machine, bdf } => add(context, machine, bdf, out),
        PciChange::Remove { machine, bdf } => remove(context, machine, bdf, out),
        PciChange::Setup { bdf } => setup(context, bdf, out),
    }
}

fn list_host(context: &Context, out: &mut dyn Write) -> Result<()> {
    let found = pci_devices(context);
    if found.is_empty() {
        return Ok(writeln!(out, "No PCI devices were found.")?);
    }
    for info in &found {
        write_device_line(context, info, out)?;
    }
    Ok(())
}

fn list_machine(context: &Context, name: &str, out: &mut dyn Write) -> Result<()> {
    let machine = find(context, name)?;
    if machine.pci_devices.is_empty() {
        return Ok(writeln!(out, "{} has no PCI passthrough devices.", machine.name)?);
    }
    for bdf in &machine.pci_devices {
        match inspect_device(context, bdf) {
            Some(info) => write_device_line(context, &info, out)?,
            None => writeln!(out, "{bdf} (missing)")?,
        }
    }
    Ok(())
}

fn add(context: &Context, name: &str, bdf: &str, out: &mut dyn Write) -> Result<()> {
    let mut machine = find(context, name)?;
    if status(context, &machine).state != State::Off {
        return Err(Failure::new("The VM must be off to change PCI passthrough devices."));
    }
    let info = add_pci_device(context, &mut machine, bdf)?;
    writeln!(out, "Added PCI device {} ({}) to {}.", info.device.bdf, info.device.name, machine.name)?;
    if !info.ready_for_vfio() || !vfio_access_ready(context, &info) {
        writeln!(out, "\nRun these host setup commands before starting the VM:\n")?;
        writeln!(out, "{}", access_command(&info))?;
    }
    Ok(())
}

fn remove(context: &Context, name: &str, bdf: &str, out: &mut dyn Write) -> Result<()> {
    let mut machine = find(context, name)?;
    if status(context, &machine).state != State::Off {
        return Err(Failure::new("The VM must be off to change PCI passthrough devices."));
    }
    remove_pci_device(context, &mut machine, bdf)?;
    Ok(writeln!(out, "Removed PCI device {} from {}.", bdf.trim(), machine.name)?)
}

fn setup(context: &Context, bdf: &str, out: &mut dyn Write) -> Result<()> {
    let info = inspect_device(context, bdf)
        .ok_or_else(|| Failure(format!("No PCI device was found at {}.", bdf.trim())))?;
    if let Some(block) = info.hard_blocks().into_iter().next() {
        return Err(Failure(block.message()));
    }
    writeln!(out, "# VFIO + iommufd setup for {} ({})", info.device.bdf, info.device.name)?;
    if !info.peers.is_empty() {
        let peers: Vec<&str> = info.peers.iter().map(|peer| peer.bdf.as_str()).collect();
        writeln!(out, "# Includes IOMMU group peers: {}", peers.join(", "))?;
    }
    writeln!(out, "{}", access_command(&info))?;
    Ok(())
}

fn write_device_line(context: &Context, info: &PciGroupInfo, out: &mut dyn Write) -> Result<()> {
    let dev = &info.device;
    let driver = dev.driver.as_deref().unwrap_or("none");
    let group = dev.iommu_group.map_or_else(|| "none".to_owned(), |g| g.to_string());
    let status_text = if let Some(block) = info.hard_blocks().into_iter().next() {
        format!("blocked: {}", block.message())
    } else if info.ready_for_vfio() && vfio_access_ready(context, info) {
        "ready".to_owned()
    } else {
        "needs setup".to_owned()
    };
    writeln!(out, "{} {} (driver={driver}, iommu={group}) [{status_text}]", dev.bdf, dev.name)?;
    if let Some(summary) = &dev.usb_summary
        && !summary.devices.is_empty()
    {
        let names: Vec<&str> = summary.devices.iter().map(|usb| usb.name.as_str()).collect();
        writeln!(out, "\tusb: {}", names.join(", "))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::headless::run;
    use crate::machine::Machine;
    use crate::testing::{Scratch, scratch_context};
    use std::fs;
    use std::os::unix::fs::symlink;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn say(context: &crate::context::Context, command: &str) -> String {
        let mut out = Vec::new();
        run(context, &words(command), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn cli_pci_list_add_setup_show_and_remove_round_trip() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let disk = context.paths.machines.join("win/disk.qcow2");
        let vars = context.paths.machines.join("win/vars.fd");
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        Machine::new("win", "Win", &disk.to_string_lossy(), &vars.to_string_lossy()).save(&context).unwrap();

        scratch.write("pci/0000:31:00.3/vendor", "0x1022\n");
        scratch.write("pci/0000:31:00.3/device", "0x149c\n");
        scratch.write("pci/0000:31:00.3/class", "0x0c0330\n");
        let group_dir = scratch.path("iommu_groups/15");
        fs::create_dir_all(group_dir.join("devices")).unwrap();
        symlink(&group_dir, scratch.path("pci/0000:31:00.3/iommu_group")).unwrap();
        symlink(scratch.path("pci/0000:31:00.3"), group_dir.join("devices/0000:31:00.3")).unwrap();

        let listed = say(&context, "pci list");
        assert!(listed.contains("0000:31:00.3"), "{listed}");
        let added = say(&context, "pci add win 0000:31:00.3");
        assert!(added.contains("Added PCI device 0000:31:00.3"), "{added}");
        assert!(added.contains("sudo modprobe -a vfio-pci iommufd"), "{added}");
        let shown = say(&context, "show win");
        assert!(shown.contains("pci") && shown.contains("0000:31:00.3"), "{shown}");
        assert!(say(&context, "pci list win").contains("0000:31:00.3"));
        assert!(say(&context, "pci setup 0000:31:00.3").contains("70-guesthouse-vfio-0000-31-00-3.rules"));
        say(&context, "pci remove win 0000:31:00.3");
        assert!(say(&context, "pci list win").contains("no PCI passthrough devices"));
    }
}
