//! Sysfs inspection for host PCI devices, IOMMU groups, USB controllers, and safety blocks.

use super::{VFIO_DRIVER, parse_bdf};
use crate::context::Context;
use crate::machine::sorted_names;
use crate::usb::{sysfs_text, usb_devices};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

const CLASS_STORAGE: u32 = 0x01;
const CLASS_DISPLAY: u32 = 0x03;
const CLASS_BRIDGE: u32 = 0x06;
const SUBCLASS_USB: u32 = 0x0c03;
const VFIO_CDEV_PREFIX: &str = "vfio";

/// A USB device currently attached beneath a PCI USB host controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbAttached {
    pub bus: u32,
    pub address: u32,
    pub name: String,
    pub roles: Vec<String>,
}

/// Summary of USB buses and non-hub devices attached to a PCI USB controller (`0c03xx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbControllerSummary {
    pub buses: Vec<u32>,
    pub devices: Vec<UsbAttached>,
}

impl UsbControllerSummary {
    /// Whether this controller currently carries an active host keyboard or mouse.
    pub fn host_hid_devices(&self) -> Vec<String> {
        self.devices
            .iter()
            .filter(|dev| dev.roles.iter().any(|role| role == "keyboard" || role == "mouse"))
            .map(|dev| dev.name.clone())
            .collect()
    }

    pub fn has_host_hid(&self) -> bool {
        !self.host_hid_devices().is_empty()
    }
}

/// One PCI device read from `/sys/bus/pci/devices/<bdf>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciDevice {
    pub bdf: String,
    pub vendor: u16,
    pub device: u16,
    /// Full 24-bit PCI class code (base class, subclass, prog-if).
    pub class: u32,
    pub name: String,
    pub driver: Option<String>,
    pub iommu_group: Option<u32>,
    /// Character device name under `/dev/vfio/devices/` (like `vfio0`), when bound to `vfio-pci`.
    pub vfio_cdev: Option<String>,
    pub usb_summary: Option<UsbControllerSummary>,
}

impl PciDevice {
    pub fn base_class(&self) -> u32 {
        (self.class >> 16) & 0xff
    }

    pub fn is_bridge(&self) -> bool {
        self.base_class() == CLASS_BRIDGE
    }

    pub fn is_display(&self) -> bool {
        self.base_class() == CLASS_DISPLAY
    }

    pub fn is_storage(&self) -> bool {
        self.base_class() == CLASS_STORAGE
    }

    pub fn is_usb_controller(&self) -> bool {
        ((self.class >> 8) & 0xffff) == SUBCLASS_USB
    }

    pub fn bound_to_vfio(&self) -> bool {
        self.driver.as_deref() == Some(VFIO_DRIVER)
    }

    pub fn class_label(&self) -> &'static str {
        if self.is_usb_controller() {
            "USB controller"
        } else if self.is_display() {
            "Display controller"
        } else if self.is_storage() {
            "Storage controller"
        } else if self.is_bridge() {
            "PCI bridge"
        } else {
            match self.base_class() {
                0x02 => "Network controller",
                0x04 => "Multimedia controller",
                0x0c => "Serial bus controller",
                _ => "PCI device",
            }
        }
    }
}

/// Reasons a PCI device is unsafe or not ready for VFIO passthrough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafetyBlock {
    Bridge,
    DisplayController { bdf: String, is_peer: bool },
    MountedStorage { bdf: String, is_peer: bool, mount_point: String },
    HostInputUsb { bdf: String, is_peer: bool, devices: Vec<String> },
    NoIommuGroup,
    UnboundPeer { bdf: String, driver: Option<String> },
}

impl SafetyBlock {
    /// Whether this block makes passing the device through inherently unsafe even after `vfio-pci` binding.
    pub fn is_hard_block(&self) -> bool {
        !matches!(self, Self::UnboundPeer { .. })
    }

    pub fn message(&self) -> String {
        match self {
            Self::Bridge => "PCI bridges cannot be passed through to a VM.".to_owned(),
            Self::DisplayController { bdf, is_peer: false } => {
                format!(
                    "PCI device {bdf} is a host display controller (GPU) and is blocked from VFIO passthrough."
                )
            }
            Self::DisplayController { bdf, is_peer: true } => format!(
                "IOMMU group peer {bdf} is a host display controller (GPU), so this group cannot be passed through."
            ),
            Self::MountedStorage { bdf, is_peer: false, mount_point } => format!(
                "Storage controller {bdf} holds a mounted host filesystem ({mount_point}) and cannot be passed through."
            ),
            Self::MountedStorage { bdf, is_peer: true, mount_point } => format!(
                "IOMMU group peer {bdf} is a storage controller holding a mounted host filesystem ({mount_point}), so this group cannot be passed through."
            ),
            Self::HostInputUsb { bdf, is_peer: false, devices } => format!(
                "USB controller {bdf} carries active host input devices ({}). Move them to another USB port first.",
                devices.join(", ")
            ),
            Self::HostInputUsb { bdf, is_peer: true, devices } => format!(
                "IOMMU group peer {bdf} is a USB controller carrying active host input devices ({}). Move them to another USB port first.",
                devices.join(", ")
            ),
            Self::NoIommuGroup => {
                "No IOMMU group was found for this device. Enable VT-d or AMD-Vi in BIOS and the kernel."
                    .to_owned()
            }
            Self::UnboundPeer { bdf, driver } => {
                let current = driver.as_deref().unwrap_or("no driver");
                format!(
                    "IOMMU group peer {bdf} is bound to {current}, not {VFIO_DRIVER}. All non-bridge devices in the group must be bound to {VFIO_DRIVER}."
                )
            }
        }
    }
}

/// Full inspection result for one PCI device, including IOMMU group peers and safety checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciGroupInfo {
    pub device: PciDevice,
    /// Other non-bridge devices in the same IOMMU group.
    pub peers: Vec<PciDevice>,
    pub blocks: Vec<SafetyBlock>,
}

impl PciGroupInfo {
    /// Inherent safety blocks that prevent adding or passing through this device at all.
    pub fn hard_blocks(&self) -> Vec<&SafetyBlock> {
        self.blocks.iter().filter(|block| block.is_hard_block()).collect()
    }

    /// Every non-bridge BDF in the group (self plus peers), sorted.
    pub fn group_bdfs(&self) -> Vec<String> {
        let mut bdfs = BTreeSet::new();
        bdfs.insert(self.device.bdf.clone());
        for peer in &self.peers {
            bdfs.insert(peer.bdf.clone());
        }
        bdfs.into_iter().collect()
    }

    /// Whether the device and all non-bridge group peers have no blocks and are bound to `vfio-pci`.
    pub fn ready_for_vfio(&self) -> bool {
        self.blocks.is_empty() && self.device.bound_to_vfio() && self.device.vfio_cdev.is_some()
    }
}

/// Lists all non-bridge PCI devices on the host, sorted with USB controllers first and then by BDF.
pub fn pci_devices(context: &Context) -> Vec<PciGroupInfo> {
    let mut found = Vec::new();
    let mounted = mounted_pci_devices(context);
    for entry in sorted_names(&context.pci_devices) {
        let Some(bdf) = parse_bdf(&entry) else { continue };
        let Some(info) = inspect_with_mounts(context, &bdf, &mounted) else { continue };
        if info.device.is_bridge() {
            continue;
        }
        found.push(info);
    }
    found.sort_by(|a, b| {
        b.device
            .is_usb_controller()
            .cmp(&a.device.is_usb_controller())
            .then_with(|| a.device.bdf.cmp(&b.device.bdf))
    });
    found
}

/// Inspects a single PCI device, its IOMMU group peers, USB summary, and safety blocks.
pub fn inspect_device(context: &Context, raw_bdf: &str) -> Option<PciGroupInfo> {
    let bdf = parse_bdf(raw_bdf)?;
    let mounted = mounted_pci_devices(context);
    inspect_with_mounts(context, &bdf, &mounted)
}

fn inspect_with_mounts(
    context: &Context,
    bdf: &str,
    mounted: &BTreeMap<String, String>,
) -> Option<PciGroupInfo> {
    let device = read_pci_device(context, bdf)?;
    let peers = read_group_peers(context, &device);
    let blocks = evaluate_safety(&device, &peers, mounted);
    Some(PciGroupInfo { device, peers, blocks })
}

fn read_pci_device(context: &Context, bdf: &str) -> Option<PciDevice> {
    let dir = context.pci_devices.join(bdf);
    if !dir.is_dir() {
        return None;
    }
    let vendor = hex_u32(&sysfs_text(&dir.join("vendor"))).and_then(|v| u16::try_from(v).ok())?;
    let device = hex_u32(&sysfs_text(&dir.join("device"))).and_then(|v| u16::try_from(v).ok())?;
    let class = hex_u32(&sysfs_text(&dir.join("class")))?;
    let driver = symlink_basename(&dir.join("driver"));
    let iommu_group = symlink_basename(&dir.join("iommu_group")).and_then(|name| name.parse().ok());
    let vfio_cdev =
        sorted_names(&dir.join("vfio-dev")).into_iter().find(|name| name.starts_with(VFIO_CDEV_PREFIX));
    let name = pci_name(vendor, device, &context.pci_names);
    let mut info = PciDevice {
        bdf: bdf.to_owned(),
        vendor,
        device,
        class,
        name,
        driver,
        iommu_group,
        vfio_cdev,
        usb_summary: None,
    };
    if info.is_usb_controller() {
        info.usb_summary = Some(read_usb_summary(context, bdf, &dir));
    }
    Some(info)
}

fn read_group_peers(context: &Context, device: &PciDevice) -> Vec<PciDevice> {
    if device.iommu_group.is_none() {
        return Vec::new();
    }
    let group_devices = context.pci_devices.join(&device.bdf).join("iommu_group/devices");
    let mut peers = Vec::new();
    for name in sorted_names(&group_devices) {
        let Some(peer_bdf) = parse_bdf(&name) else { continue };
        if peer_bdf == device.bdf {
            continue;
        }
        if let Some(peer) = read_pci_device(context, &peer_bdf)
            && !peer.is_bridge()
        {
            peers.push(peer);
        }
    }
    peers
}

fn evaluate_safety(
    device: &PciDevice,
    peers: &[PciDevice],
    mounted: &BTreeMap<String, String>,
) -> Vec<SafetyBlock> {
    let mut blocks = Vec::new();
    if device.is_bridge() {
        blocks.push(SafetyBlock::Bridge);
        return blocks;
    }
    if device.iommu_group.is_none() {
        blocks.push(SafetyBlock::NoIommuGroup);
    }
    check_one(device, false, mounted, &mut blocks);
    for peer in peers {
        check_one(peer, true, mounted, &mut blocks);
        if !peer.bound_to_vfio() {
            blocks.push(SafetyBlock::UnboundPeer { bdf: peer.bdf.clone(), driver: peer.driver.clone() });
        }
    }
    blocks
}

fn check_one(
    dev: &PciDevice,
    is_peer: bool,
    mounted: &BTreeMap<String, String>,
    blocks: &mut Vec<SafetyBlock>,
) {
    if dev.is_display() {
        blocks.push(SafetyBlock::DisplayController { bdf: dev.bdf.clone(), is_peer });
    }
    if dev.is_storage()
        && let Some(mount_point) = mounted.get(&dev.bdf)
    {
        blocks.push(SafetyBlock::MountedStorage {
            bdf: dev.bdf.clone(),
            is_peer,
            mount_point: mount_point.clone(),
        });
    }
    if let Some(summary) = &dev.usb_summary {
        let hid = summary.host_hid_devices();
        if !hid.is_empty() {
            blocks.push(SafetyBlock::HostInputUsb { bdf: dev.bdf.clone(), is_peer, devices: hid });
        }
    }
}

/// Finds USB buses owned by PCI controller `bdf` and returns non-hub devices attached to them.
fn read_usb_summary(context: &Context, bdf: &str, pci_dir: &Path) -> UsbControllerSummary {
    let mut buses = BTreeSet::new();
    for entry in sorted_names(pci_dir) {
        if entry.starts_with("usb")
            && let Ok(bus) = sysfs_text(&pci_dir.join(&entry).join("busnum")).parse::<u32>()
        {
            buses.insert(bus);
        }
    }
    for entry in sorted_names(&context.usb_devices) {
        if !entry.starts_with("usb") || entry.contains(':') {
            continue;
        }
        let folder = context.usb_devices.join(&entry);
        let linked = fs::canonicalize(&folder).or_else(|_| fs::read_link(&folder)).ok();
        let belongs = linked.as_deref().is_some_and(|path| path_contains_bdf(path, bdf));
        if belongs && let Ok(bus) = sysfs_text(&folder.join("busnum")).parse::<u32>() {
            buses.insert(bus);
        }
    }
    let devices = usb_devices(context)
        .into_iter()
        .filter(|dev| buses.contains(&dev.bus))
        .map(|dev| UsbAttached { bus: dev.bus, address: dev.address, name: dev.name, roles: dev.roles })
        .collect();
    UsbControllerSummary { buses: buses.into_iter().collect(), devices }
}

/// Maps PCI storage controller BDFs to the first host mount point (or `"swap"`) backed by them.
fn mounted_pci_devices(context: &Context) -> BTreeMap<String, String> {
    let mount_table = fs::read_to_string(&context.mount_table).unwrap_or_default();
    let swaps_table = fs::read_to_string(&context.swaps).unwrap_or_default();
    let mut active_devnums: BTreeMap<String, String> = BTreeMap::new();
    let mut active_nodes: BTreeMap<String, String> = BTreeMap::new();
    for line in mount_table.lines() {
        if let Some((devnum, source, point)) = parse_mountinfo_line(line) {
            active_devnums.entry(devnum).or_insert_with(|| point.clone());
            active_nodes.entry(source).or_insert(point);
        }
    }
    for line in swaps_table.lines().skip(1) {
        if let Some(source) = line.split_whitespace().next() {
            active_nodes.entry(source.to_owned()).or_insert_with(|| "swap".to_owned());
        }
    }
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for name in sorted_names(&context.block_devices) {
        let block_dir = context.block_devices.join(&name);
        let devnum = sysfs_text(&block_dir.join("dev"));
        let node = format!("/dev/{name}");
        let mount = active_devnums.get(&devnum).or_else(|| active_nodes.get(&node));
        let Some(mount_point) = mount else { continue };
        let mut visited = BTreeSet::new();
        collect_backing_pci(context, &name, mount_point, &mut visited, &mut found);
    }
    found
}

fn collect_backing_pci(
    context: &Context,
    block_name: &str,
    mount_point: &str,
    visited: &mut BTreeSet<String>,
    found: &mut BTreeMap<String, String>,
) {
    if !visited.insert(block_name.to_owned()) {
        return;
    }
    let block_dir = context.block_devices.join(block_name);
    for candidate in [block_dir.clone(), block_dir.join("device")] {
        for resolved in
            [fs::canonicalize(&candidate).ok(), fs::read_link(&candidate).ok()].into_iter().flatten()
        {
            if let Some(bdf) = deepest_bdf_in_path(&resolved) {
                found.entry(bdf).or_insert_with(|| mount_point.to_owned());
            }
        }
    }
    for slave in sorted_names(&block_dir.join("slaves")) {
        collect_backing_pci(context, &slave, mount_point, visited, found);
    }
}

fn parse_mountinfo_line(line: &str) -> Option<(String, String, String)> {
    let (before, after) = line.split_once(" - ")?;
    let mut fields = before.split(' ');
    let devnum = fields.nth(2)?.to_owned();
    let point = fields.nth(1)?.to_owned();
    let source = after.split(' ').nth(1)?.to_owned();
    Some((devnum, source, point))
}

fn path_contains_bdf(path: &Path, wanted: &str) -> bool {
    path.components().any(|component| {
        matches!(component, Component::Normal(part) if part.to_str().and_then(parse_bdf).as_deref() == Some(wanted))
    })
}

/// Returns the deepest PCI BDF component in a sysfs path (closest to the leaf device).
fn deepest_bdf_in_path(path: &Path) -> Option<String> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str().and_then(parse_bdf),
            _ => None,
        })
        .next_back()
}

fn symlink_basename(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    Some(target.file_name()?.to_string_lossy().into_owned())
}

fn hex_u32(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

/// Looks up a human-readable vendor + device name in `pci.ids`.
pub(super) fn pci_name(vendor: u16, device: u16, names: &Path) -> String {
    let fallback = format!("PCI device {vendor:04x}:{device:04x}");
    let Ok(data) = fs::read(names) else { return fallback };
    let text = String::from_utf8_lossy(&data);
    let vendor_prefix = format!("{vendor:04x}  ");
    let device_prefix = format!("\t{device:04x}  ");
    let mut lines = text.lines();
    let Some(vendor_line) = lines.find_map(|line| line.strip_prefix(&vendor_prefix)) else {
        return fallback;
    };
    let vendor_name = vendor_line.trim();
    let product = lines
        .take_while(|line| line.starts_with('\t') || line.starts_with('#') || line.is_empty())
        .find_map(|line| line.strip_prefix(&device_prefix))
        .map(|line| {
            line.find('[')
                .and_then(|start| Some(&line[start + 1..start + line[start..].rfind(']')?]))
                .unwrap_or(line)
                .trim()
                .to_owned()
        });
    match product {
        Some(product) if !vendor_name.is_empty() => format!("{vendor_name} {product}"),
        Some(product) => product,
        None if !vendor_name.is_empty() => format!("{vendor_name} {vendor:04x}:{device:04x}"),
        None => fallback,
    }
}
