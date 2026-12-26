//! View-model for the Hardware tab's PCI Passthrough card.

use super::{button, is_off, note};
use crate::actions::devices::Asked;
use crate::actions::devices::pci::PciState;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::pci::PciGroupInfo;
use guesthouse_app_core::tasks::Status;
use guesthouse_app_core::vmm_backend::runs_native;
use guesthouse_ui::areas::devices::{CardVm, DevicesAction, DevicesRow, QuestionVm};

pub(super) fn card(
    machine: &Machine,
    status: &Status,
    state: &PciState,
    asked: Option<&Asked>,
) -> Option<CardVm<DevicesRow>> {
    if machine.macos() || machine.android() {
        return None;
    }
    let off = is_off(status);
    let native = runs_native(machine);
    let facts = state.facts.as_ref().filter(|facts| facts.machine == machine.id);
    let mut rows = Vec::new();

    if native {
        rows.push(DevicesRow::Note(note(
            "pci-native",
            "QEMU backend required",
            "Switch this machine to the QEMU backend to pass through PCI devices.",
            "",
        )));
    }

    for bdf in &machine.pci_devices {
        let found = facts.and_then(|f| f.devices.iter().find(|(info, _)| info.device.bdf == *bdf));
        let (title, subtitle, info_text, needs_setup) = match found {
            Some((info, ready)) => (
                format!("{} · {}", info.device.name, bdf),
                attached_subtitle(info, *ready),
                device_help(info),
                !*ready && info.hard_blocks().is_empty(),
            ),
            None => (bdf.clone(), "Assigned to this machine".to_owned(), String::new(), false),
        };
        let mut row = note(&format!("pci-assigned-{bdf}"), &title, &subtitle, &info_text);
        if needs_setup {
            row.buttons.push(button("Setup", DevicesAction::PciSetup(bdf.clone()), true));
        }
        row.buttons.push(button("Remove", DevicesAction::RemovePci(bdf.clone()), off));
        rows.push(DevicesRow::Note(row));
    }

    if let Some(facts) = facts {
        for (info, ready) in &facts.devices {
            let bdf = &info.device.bdf;
            if machine.pci_devices.contains(bdf) {
                continue;
            }
            let hard = info.hard_blocks();
            let subtitle = host_subtitle(info, *ready, &hard);
            let mut row = note(
                &format!("pci-host-{bdf}"),
                &format!("{} · {bdf}", info.device.name),
                &subtitle,
                &device_help(info),
            );
            if hard.is_empty() && !native {
                if !*ready {
                    row.buttons.push(button("Setup", DevicesAction::PciSetup(bdf.clone()), true));
                }
                row.buttons.push(button("Add", DevicesAction::AddPci(bdf.clone()), off));
            }
            rows.push(DevicesRow::Note(row));
        }
    }

    let mut refresh = note("pci-refresh", "Host PCI devices", "Scan IOMMU groups and VFIO status.", "");
    refresh.buttons.push(button("Look Again", DevicesAction::LookAtPci, true));
    rows.push(DevicesRow::Note(refresh));

    if let Some(Asked::PciSetup { body, commands }) = asked {
        rows.push(DevicesRow::Question(QuestionVm {
            id: "pci-root-setup".to_owned(),
            title: "One Step Needs Root".to_owned(),
            body: body.clone(),
            block: Some(commands.clone()),
            confirm: None,
        }));
    }

    let card_note = if off {
        "Passes a whole PCI device (such as a dedicated USB controller) directly to QEMU via VFIO."
    } else {
        "Shut the VM down to add or remove PCI devices."
    };
    Some(CardVm { title: "PCI Passthrough".to_owned(), note: card_note.to_owned(), rows })
}

fn attached_subtitle(info: &PciGroupInfo, ready: bool) -> String {
    if let Some(block) = info.hard_blocks().into_iter().next() {
        format!("Blocked: {}", block.message())
    } else if ready {
        "Ready for VFIO passthrough".to_owned()
    } else {
        "Needs host VFIO setup before starting".to_owned()
    }
}

fn host_subtitle(
    info: &PciGroupInfo,
    ready: bool,
    hard: &[&guesthouse_app_core::pci::SafetyBlock],
) -> String {
    let mut parts = vec![info.device.class_label().to_owned()];
    if let Some(group) = info.device.iommu_group {
        parts.push(format!("IOMMU group {group}"));
    }
    if let Some(summary) = &info.device.usb_summary
        && !summary.devices.is_empty()
    {
        let names: Vec<&str> = summary.devices.iter().map(|d| d.name.as_str()).collect();
        parts.push(format!("USB: {}", names.join(", ")));
    }
    if let Some(block) = hard.first() {
        parts.push(format!("Blocked: {}", block.message()));
    } else if ready {
        parts.push("Ready".to_owned());
    } else {
        let driver = info.device.driver.as_deref().unwrap_or("none");
        parts.push(format!("Driver: {driver}"));
    }
    parts.join(" · ")
}

fn device_help(info: &PciGroupInfo) -> String {
    if info.peers.is_empty() {
        return String::new();
    }
    let peers: Vec<String> = info
        .peers
        .iter()
        .map(|peer| format!("{} ({})", peer.bdf, peer.driver.as_deref().unwrap_or("no driver")))
        .collect();
    format!("IOMMU group peers: {}.", peers.join(", "))
}
