//! Host PCI passthrough actions for the Devices area.

use super::{Asked, DevicesMsg};
use crate::app::{App, Message};
use guesthouse_app_core::machine::{Machine, load};
use guesthouse_app_core::pci::{
    PciGroupInfo, access_command, add_pci_device, inspect_device, pci_devices, remove_pci_device,
    vfio_access_ready,
};
use guesthouse_ui::areas::placement::{CardId, tab_of};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PciFacts {
    pub machine: String,
    pub devices: Vec<(PciGroupInfo, bool)>,
}

#[derive(Debug, Clone)]
pub struct PciChanged {
    pub machine: Machine,
    pub setup: Option<(String, String)>,
}

#[derive(Debug, Default)]
pub struct PciState {
    pub facts: Option<PciFacts>,
    reading: bool,
    asked_for: Option<String>,
}

/// Refreshes host PCI devices when the Hardware tab shows a new machine.
pub fn tick(app: &mut App) {
    if tab_of(CardId::Pci) != Some(app.tab) || !app.window.open {
        app.areas.devices.pci.asked_for = None;
        return;
    }
    let Some(entry) = app.current() else { return };
    if app.areas.devices.pci.asked_for.as_deref() != Some(entry.machine.id.as_str()) {
        read(app);
    }
}

pub fn read(app: &mut App) {
    let Some(entry) = app.current() else { return };
    let id = entry.machine.id.clone();
    let pci = &mut app.areas.devices.pci;
    pci.asked_for = Some(id.clone());
    if pci.reading {
        return;
    }
    pci.reading = true;
    app.jobs.spawn(format!("pci devices {id}"), move |context| {
        let devices = pci_devices(context)
            .into_iter()
            .map(|info| {
                let ready = info.ready_for_vfio() && vfio_access_ready(context, &info);
                (info, ready)
            })
            .collect();
        Message::Devices(DevicesMsg::Pci(Box::new(PciFacts { machine: id, devices })))
    });
}

pub fn took(app: &mut App, facts: PciFacts) {
    let pci = &mut app.areas.devices.pci;
    pci.reading = false;
    let stale = pci.asked_for.as_deref() != Some(facts.machine.as_str());
    pci.facts = Some(facts);
    if stale {
        read(app);
    }
}

pub fn add(app: &mut App, machine: &Machine, bdf: String) {
    let id = machine.id.clone();
    app.jobs.spawn(format!("add pci {id} {bdf}"), move |context| {
        let result = load(context, &id).and_then(|mut current| {
            let info = add_pci_device(context, &mut current, &bdf)?;
            let needs_setup = !info.ready_for_vfio() || !vfio_access_ready(context, &info);
            let setup = needs_setup.then(|| setup_prompt(&info));
            Ok(Box::new(PciChanged { machine: current, setup }))
        });
        Message::Devices(DevicesMsg::PciChanged(id, result.map_err(|err| err.0)))
    });
}

pub fn remove(app: &mut App, machine: &Machine, bdf: String) {
    let id = machine.id.clone();
    app.jobs.spawn(format!("remove pci {id} {bdf}"), move |context| {
        let result = load(context, &id).and_then(|mut current| {
            remove_pci_device(context, &mut current, &bdf)?;
            Ok(Box::new(PciChanged { machine: current, setup: None }))
        });
        Message::Devices(DevicesMsg::PciChanged(id, result.map_err(|err| err.0)))
    });
}

pub fn changed(app: &mut App, id: String, done: Result<Box<PciChanged>, String>) {
    match done {
        Ok(changed) => {
            let PciChanged { machine: saved, setup } = *changed;
            app.update(Message::Saved(id.clone(), Ok(Box::new(saved))));
            if let Some((body, commands)) = setup {
                app.areas.devices.question = Some((id, Asked::PciSetup { body, commands }));
            }
            read(app);
        }
        Err(problem) => app.problem(problem),
    }
}

pub fn setup(app: &mut App, machine: &Machine, bdf: &str) {
    let info = app
        .areas
        .devices
        .pci
        .facts
        .as_ref()
        .and_then(|facts| {
            facts.devices.iter().find(|(info, _)| info.device.bdf == bdf).map(|(i, _)| i.clone())
        })
        .or_else(|| inspect_device(&app.context, bdf));
    let Some(info) = info else {
        app.problem(format!("No PCI device was found at {bdf}."));
        return;
    };
    let (body, commands) = setup_prompt(&info);
    app.areas.devices.question = Some((machine.id.clone(), Asked::PciSetup { body, commands }));
}

fn setup_prompt(info: &PciGroupInfo) -> (String, String) {
    let peers = if info.peers.is_empty() {
        String::new()
    } else {
        let list: Vec<&str> = info.peers.iter().map(|peer| peer.bdf.as_str()).collect();
        format!(" This also binds its IOMMU group peers ({}).", list.join(", "))
    };
    let body = format!(
        "Run these commands in a terminal to bind {} ({}) to vfio-pci, grant this user access to \
         /dev/iommu and its VFIO device node, and raise the memlock limit.{peers}",
        info.device.bdf, info.device.name
    );
    (body, access_command(info))
}
