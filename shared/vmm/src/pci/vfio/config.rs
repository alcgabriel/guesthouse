// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtualized PCI configuration space and MSI/MSI-X capability/table state for VFIO PCI devices.
//!
//! Reads pass through to `VFIO_PCI_CONFIG_REGION_INDEX` (`pread64`), while Command (`0x04..0x06`),
//! BARs (`0x10..0x28`), Expansion ROM (`0x30..0x34`), Interrupt Line/Pin (`0x3c..0x3e`), and
//! MSI (`0x05`) / MSI-X (`0x11`) capabilities are virtualized so guest writes never program raw
//! guest addresses into physical hardware registers.

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::RawFd;
use std::sync::Mutex;

use super::ioctl::{pread_exact, pwrite_all};
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY};
use crate::pci::msi::PCI_CAP_ID_MSI;
use crate::pci::msix::PCI_CAP_ID_MSIX;
use crate::pci::{read_le_bytes, write_le_bytes};

const PCI_STATUS_OFFSET: usize = 0x06;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
const PCI_CAP_PTR_OFFSET: usize = 0x34;
const PCI_INT_LINE_OFFSET: u16 = 0x3c;
const PCI_INT_PIN_OFFSET: u16 = 0x3d;
const PCI_CAP_MIN_OFFSET: u16 = 0x40;
const PCI_MAX_CAPS: usize = 48;

const MSI_CTRL_ENABLE: u16 = 1 << 0;
const MSI_CTRL_MMC_MASK: u16 = 0x7 << 1;
const MSI_CTRL_MMC_SHIFT: u16 = 1;
const MSI_CTRL_MME_MASK: u16 = 0x7 << 4;
const MSI_CTRL_MME_SHIFT: u16 = 4;
const MSI_CTRL_64BIT: u16 = 1 << 7;
const MSI_CTRL_PVM: u16 = 1 << 8;

const MSIX_CTRL_ENABLE: u16 = 1 << 15;
const MSIX_CTRL_FUNC_MASK: u16 = 1 << 14;
const MSIX_CTRL_SIZE_MASK: u16 = 0x07ff;
const MSIX_VEC_CTRL_MASKED: u32 = 1 << 0;

/// Abstraction over `VFIO_PCI_CONFIG_REGION_INDEX` `pread`/`pwrite` for unit testing.
pub trait ConfigBacking: Send + Sync {
    fn size(&self) -> u64;
    fn read(&self, offset: u16, buf: &mut [u8]) -> io::Result<()>;
    fn write(&self, offset: u16, buf: &[u8]) -> io::Result<()>;
}

/// Live VFIO PCI config space backed by `pread64`/`pwrite64` on the device cdev FD.
pub struct VfioFdConfig {
    dev_fd: RawFd,
    region_offset: u64,
    region_size: u64,
}

impl VfioFdConfig {
    pub const fn new(dev_fd: RawFd, region_offset: u64, region_size: u64) -> Self {
        Self { dev_fd, region_offset, region_size }
    }
}

impl ConfigBacking for VfioFdConfig {
    fn size(&self) -> u64 {
        self.region_size
    }

    fn read(&self, offset: u16, buf: &mut [u8]) -> io::Result<()> {
        let off = u64::from(offset);
        let end =
            off.checked_add(buf.len() as u64).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.region_size {
            buf.fill(0xff);
            return Ok(());
        }
        pread_exact(self.dev_fd, self.region_offset + off, buf)
    }

    fn write(&self, offset: u16, buf: &[u8]) -> io::Result<()> {
        let off = u64::from(offset);
        let end =
            off.checked_add(buf.len() as u64).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.region_size {
            return Ok(());
        }
        pwrite_all(self.dev_fd, self.region_offset + off, buf)
    }
}

/// Discovered PCI MSI capability layout and virtualized register state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioMsiCap {
    pub offset: u16,
    pub next_cap: u8,
    pub is_64bit: bool,
    pub has_pvm: bool,
    pub mmc: u16,
    pub enabled: bool,
    pub mme: u16,
    pub msg_addr_lo: u32,
    pub msg_addr_hi: u32,
    pub msg_data: u16,
    pub mask_bits: u32,
}

impl VfioMsiCap {
    pub const fn size(&self) -> u16 {
        match (self.is_64bit, self.has_pvm) {
            (false, false) => 10,
            (false, true) => 20,
            (true, false) => 14,
            (true, true) => 24,
        }
    }

    pub const fn max_vectors(&self) -> u32 {
        let shift = if self.mmc > 5 { 5 } else { self.mmc };
        1u32 << shift
    }

    pub const fn enabled_vectors(&self) -> u32 {
        if !self.enabled {
            return 0;
        }
        let eff = if self.mme <= self.mmc { self.mme } else { self.mmc };
        let shift = if eff > 5 { 5 } else { eff };
        1u32 << shift
    }

    pub const fn msg_addr(&self) -> u64 {
        if self.is_64bit {
            ((self.msg_addr_hi as u64) << 32) | (self.msg_addr_lo as u64)
        } else {
            self.msg_addr_lo as u64
        }
    }

    pub const fn vector_data(&self, vector: u32) -> u32 {
        let count = self.enabled_vectors();
        if count == 0 {
            return self.msg_data as u32;
        }
        ((self.msg_data as u32) & !(count - 1)) | vector
    }

    pub const fn is_vector_masked(&self, vector: u32) -> bool {
        self.has_pvm && vector < 32 && ((self.mask_bits >> vector) & 1) != 0
    }

    fn ctrl_word(&self) -> u16 {
        let mut ctrl = (self.mmc << MSI_CTRL_MMC_SHIFT) & MSI_CTRL_MMC_MASK;
        if self.is_64bit {
            ctrl |= MSI_CTRL_64BIT;
        }
        if self.has_pvm {
            ctrl |= MSI_CTRL_PVM;
        }
        if self.enabled {
            ctrl |= MSI_CTRL_ENABLE;
        }
        ctrl |= (self.mme.min(self.mmc) << MSI_CTRL_MME_SHIFT) & MSI_CTRL_MME_MASK;
        ctrl
    }

    fn to_bytes(&self) -> [u8; 24] {
        let mut raw = [0u8; 24];
        raw[0] = PCI_CAP_ID_MSI;
        raw[1] = self.next_cap;
        raw[2..4].copy_from_slice(&self.ctrl_word().to_le_bytes());
        raw[4..8].copy_from_slice(&self.msg_addr_lo.to_le_bytes());
        if self.is_64bit {
            raw[8..12].copy_from_slice(&self.msg_addr_hi.to_le_bytes());
            raw[12..14].copy_from_slice(&self.msg_data.to_le_bytes());
            if self.has_pvm {
                raw[16..20].copy_from_slice(&self.mask_bits.to_le_bytes());
            }
        } else {
            raw[8..10].copy_from_slice(&self.msg_data.to_le_bytes());
            if self.has_pvm {
                raw[12..16].copy_from_slice(&self.mask_bits.to_le_bytes());
            }
        }
        raw
    }

    pub fn read(&self, rel_off: u16, size: usize) -> u64 {
        let raw = self.to_bytes();
        read_le_bytes(&raw[..usize::from(self.size())], usize::from(rel_off), size)
    }

    /// Apply a guest write to the MSI capability. Returns `true` if IRQ state changed.
    pub fn write(&mut self, rel_off: u16, size: usize, value: u64) -> bool {
        let cap_len = usize::from(self.size());
        let mut raw = self.to_bytes();
        let before = raw;
        write_le_bytes(&mut raw[..cap_len], usize::from(rel_off), size.min(4), value);

        let new_ctrl = u16::from_le_bytes([raw[2], raw[3]]);
        self.enabled = (new_ctrl & MSI_CTRL_ENABLE) != 0;
        self.mme = ((new_ctrl & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
        self.msg_addr_lo = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) & !0x3;
        if self.is_64bit {
            self.msg_addr_hi = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
            self.msg_data = u16::from_le_bytes([raw[12], raw[13]]);
            if self.has_pvm {
                let valid =
                    if self.max_vectors() >= 32 { u32::MAX } else { (1u32 << self.max_vectors()) - 1 };
                self.mask_bits = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]) & valid;
            }
        } else {
            self.msg_data = u16::from_le_bytes([raw[8], raw[9]]);
            if self.has_pvm {
                let valid =
                    if self.max_vectors() >= 32 { u32::MAX } else { (1u32 << self.max_vectors()) - 1 };
                self.mask_bits = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) & valid;
            }
        }
        self.to_bytes() != before
    }

    pub fn reset(&mut self) {
        self.enabled = false;
        self.mme = 0;
        self.msg_addr_lo = 0;
        self.msg_addr_hi = 0;
        self.msg_data = 0;
        self.mask_bits = 0;
    }
}

/// One virtualized MSI-X table entry (`16` bytes in BAR MMIO space).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VfioMsixEntry {
    pub msg_addr_lo: u32,
    pub msg_addr_hi: u32,
    pub msg_data: u32,
    pub vector_ctrl: u32,
}

impl Default for VfioMsixEntry {
    fn default() -> Self {
        Self { msg_addr_lo: 0, msg_addr_hi: 0, msg_data: 0, vector_ctrl: MSIX_VEC_CTRL_MASKED }
    }
}

impl VfioMsixEntry {
    #[inline]
    pub const fn addr(&self) -> u64 {
        ((self.msg_addr_hi as u64) << 32) | (self.msg_addr_lo as u64)
    }

    #[inline]
    pub const fn is_masked(&self) -> bool {
        (self.vector_ctrl & MSIX_VEC_CTRL_MASKED) != 0
    }
}

/// Discovered PCI MSI-X capability, virtualized table, and PBA layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioMsixCap {
    pub offset: u16,
    pub next_cap: u8,
    pub num_vectors: u16,
    pub table_bar: u8,
    pub table_offset: u32,
    pub pba_bar: u8,
    pub pba_offset: u32,
    pub enabled: bool,
    pub function_masked: bool,
    pub entries: Vec<VfioMsixEntry>,
}

impl VfioMsixCap {
    pub const CAP_SIZE: u16 = 12;

    pub const fn table_size(&self) -> u64 {
        (self.num_vectors as u64) * 16
    }

    pub const fn pba_size(&self) -> u64 {
        (self.num_vectors as u64).div_ceil(64) * 8
    }

    /// MSI-X table and PBA `(offset, size)` ranges located inside `bar`.
    pub fn holes_in_bar(&self, bar: u8) -> Vec<(u64, u64)> {
        let mut holes = Vec::new();
        if self.table_bar == bar && self.table_size() > 0 {
            holes.push((u64::from(self.table_offset), self.table_size()));
        }
        if self.pba_bar == bar && self.pba_size() > 0 {
            holes.push((u64::from(self.pba_offset), self.pba_size()));
        }
        holes
    }

    pub fn cap_read(&self, rel_off: u16, size: usize) -> u64 {
        let mut raw = [0u8; 12];
        raw[0] = PCI_CAP_ID_MSIX;
        raw[1] = self.next_cap;
        let mut ctrl = (self.num_vectors - 1) & MSIX_CTRL_SIZE_MASK;
        if self.enabled {
            ctrl |= MSIX_CTRL_ENABLE;
        }
        if self.function_masked {
            ctrl |= MSIX_CTRL_FUNC_MASK;
        }
        raw[2..4].copy_from_slice(&ctrl.to_le_bytes());
        raw[4..8].copy_from_slice(&(self.table_offset | u32::from(self.table_bar)).to_le_bytes());
        raw[8..12].copy_from_slice(&(self.pba_offset | u32::from(self.pba_bar)).to_le_bytes());
        read_le_bytes(&raw, usize::from(rel_off), size)
    }

    /// Apply a guest write to the MSI-X capability. Returns `true` if enable/mask changed.
    pub fn cap_write(&mut self, rel_off: u16, size: usize, value: u64) -> bool {
        let mut ctrl_word = (self.num_vectors - 1) & MSIX_CTRL_SIZE_MASK;
        if self.enabled {
            ctrl_word |= MSIX_CTRL_ENABLE;
        }
        if self.function_masked {
            ctrl_word |= MSIX_CTRL_FUNC_MASK;
        }
        let mut raw = [0u8; 12];
        raw[2..4].copy_from_slice(&ctrl_word.to_le_bytes());
        write_le_bytes(&mut raw, usize::from(rel_off), size.min(4), value);
        let next_ctrl = u16::from_le_bytes([raw[2], raw[3]]);
        let new_enabled = (next_ctrl & MSIX_CTRL_ENABLE) != 0;
        let new_func_masked = (next_ctrl & MSIX_CTRL_FUNC_MASK) != 0;
        let changed = new_enabled != self.enabled || new_func_masked != self.function_masked;
        self.enabled = new_enabled;
        self.function_masked = new_func_masked;
        changed
    }

    pub fn table_contains(&self, bar: u8, offset: u64) -> Option<u64> {
        if self.table_bar != bar {
            return None;
        }
        let start = u64::from(self.table_offset);
        let rel = offset.checked_sub(start)?;
        (rel < self.table_size()).then_some(rel)
    }

    pub fn pba_contains(&self, bar: u8, offset: u64) -> Option<u64> {
        if self.pba_bar != bar {
            return None;
        }
        let start = u64::from(self.pba_offset);
        let rel = offset.checked_sub(start)?;
        (rel < self.pba_size()).then_some(rel)
    }

    pub fn table_read(&self, table_rel: u64, size: usize) -> u64 {
        let idx = (table_rel / 16) as usize;
        let Some(entry) = self.entries.get(idx) else {
            return 0;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        read_le_bytes(&raw, (table_rel % 16) as usize, size)
    }

    /// Write to the virtualized MSI-X table. Returns `Some(vector_index)` if the entry changed.
    pub fn table_write(&mut self, table_rel: u64, size: usize, value: u64) -> Option<u16> {
        let idx = (table_rel / 16) as usize;
        let entry = self.entries.get_mut(idx)?;
        let before = *entry;
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        write_le_bytes(&mut raw, (table_rel % 16) as usize, size.min(8), value);
        entry.msg_addr_lo = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) & !0x3;
        entry.msg_addr_hi = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        entry.msg_data = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        entry.vector_ctrl = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) & MSIX_VEC_CTRL_MASKED;
        (*entry != before).then_some(idx as u16)
    }

    pub fn reset(&mut self) {
        self.enabled = false;
        self.function_masked = false;
        for entry in &mut self.entries {
            *entry = VfioMsixEntry::default();
        }
    }
}

/// What changed after a guest config write.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigWriteEffect {
    pub msi_changed: bool,
    pub msix_changed: bool,
}

/// Discovered PCI BAR definitions from hardware config header + VFIO region sizes.
pub fn discover_bars(header: &[u8; 256], region_sizes: &[u64; 6]) -> Vec<BarDef> {
    let mut defs = Vec::new();
    let mut idx = 0usize;
    while idx < 6 {
        let raw_size = region_sizes[idx];
        if raw_size == 0 {
            idx += 1;
            continue;
        }
        let bar_off = 0x10 + idx * 4;
        let bar_val = u32::from_le_bytes([
            header[bar_off],
            header[bar_off + 1],
            header[bar_off + 2],
            header[bar_off + 3],
        ]);
        // Skip legacy PIO BARs (bit 0 == 1); PciBus handles MMIO BARs.
        if (bar_val & 0x1) != 0 {
            idx += 1;
            continue;
        }
        let is_64 = ((bar_val >> 1) & 0x3) == 0x2 && idx < 5;
        let prefetchable = (bar_val & 0x8) != 0;
        let aligned_size = raw_size.max(4096).next_power_of_two();
        let kind = if is_64 { BarKind::Mem64 { prefetchable } } else { BarKind::Mem32 };
        defs.push(BarDef { index: idx as u8, size: aligned_size, kind });
        idx += if is_64 { 2 } else { 1 };
    }
    defs
}

/// Walk the 256-byte standard PCI configuration header capability list and parse MSI / MSI-X.
pub fn parse_pci_capabilities(header: &[u8; 256]) -> (Option<VfioMsiCap>, Option<VfioMsixCap>) {
    let status = u16::from_le_bytes([header[PCI_STATUS_OFFSET], header[PCI_STATUS_OFFSET + 1]]);
    if (status & PCI_STATUS_CAP_LIST) == 0 {
        return (None, None);
    }

    let mut msi = None;
    let mut msix = None;
    let mut visited = [false; 64];
    let mut ptr = header[PCI_CAP_PTR_OFFSET] & !0x3;
    let mut steps = 0usize;

    while ptr >= PCI_CAP_MIN_OFFSET as u8 && steps < PCI_MAX_CAPS {
        steps += 1;
        let slot = (ptr / 4) as usize;
        if visited[slot] {
            break;
        }
        visited[slot] = true;

        let off = usize::from(ptr);
        if off + 4 > header.len() {
            break;
        }
        let cap_id = header[off];
        let next_cap = header[off + 1] & !0x3;
        let ctrl = u16::from_le_bytes([header[off + 2], header[off + 3]]);

        if cap_id == PCI_CAP_ID_MSI && msi.is_none() {
            let mmc = ((ctrl & MSI_CTRL_MMC_MASK) >> MSI_CTRL_MMC_SHIFT).min(5);
            let is_64bit = (ctrl & MSI_CTRL_64BIT) != 0;
            let has_pvm = (ctrl & MSI_CTRL_PVM) != 0;
            msi = Some(VfioMsiCap {
                offset: u16::from(ptr),
                next_cap,
                is_64bit,
                has_pvm,
                mmc,
                enabled: false,
                mme: 0,
                msg_addr_lo: 0,
                msg_addr_hi: 0,
                msg_data: 0,
                mask_bits: 0,
            });
        } else if cap_id == PCI_CAP_ID_MSIX && msix.is_none() && off + 12 <= header.len() {
            let num_vectors = ((ctrl & MSIX_CTRL_SIZE_MASK) + 1).max(1);
            let table_bir =
                u32::from_le_bytes([header[off + 4], header[off + 5], header[off + 6], header[off + 7]]);
            let pba_bir =
                u32::from_le_bytes([header[off + 8], header[off + 9], header[off + 10], header[off + 11]]);
            msix = Some(VfioMsixCap {
                offset: u16::from(ptr),
                next_cap,
                num_vectors,
                table_bar: (table_bir & 0x7) as u8,
                table_offset: table_bir & !0x7,
                pba_bar: (pba_bir & 0x7) as u8,
                pba_offset: pba_bir & !0x7,
                enabled: false,
                function_masked: false,
                entries: vec![VfioMsixEntry::default(); usize::from(num_vectors)],
            });
        }

        ptr = next_cap;
    }

    (msi, msix)
}

struct VirtualConfigState {
    int_line: u8,
    int_pin: u8,
    guest_command: u16,
    msi: Option<VfioMsiCap>,
    msix: Option<VfioMsixCap>,
}

/// Virtualized PCI configuration space backed by a physical VFIO config region.
pub struct VfioConfigSpace {
    backing: Box<dyn ConfigBacking>,
    state: Mutex<VirtualConfigState>,
}

impl VfioConfigSpace {
    /// Inspect the initial 256-byte PCI header from `backing` and initialize virtualized
    /// capability state.
    pub fn new(backing: Box<dyn ConfigBacking>, has_intx: bool) -> io::Result<(Self, [u8; 256])> {
        let mut header = [0u8; 256];
        backing.read(0, &mut header)?;
        let (msi, msix) = parse_pci_capabilities(&header);
        let hw_pin = header[PCI_INT_PIN_OFFSET as usize];
        let int_pin = if has_intx && hw_pin != 0 { 1 } else { 0 };
        let cfg = Self {
            backing,
            state: Mutex::new(VirtualConfigState { int_line: 0, int_pin, guest_command: 0, msi, msix }),
        };
        Ok((cfg, header))
    }

    pub fn msi_snapshot(&self) -> Option<VfioMsiCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).msi.clone()
    }

    pub fn msix_snapshot(&self) -> Option<VfioMsixCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).msix.clone()
    }

    pub fn guest_command(&self) -> u16 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).guest_command
    }

    pub fn has_intx(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).int_pin != 0
    }

    /// Read `size` (`1`, `2`, or `4`) bytes of virtualized PCI configuration space.
    ///
    /// Returns `0` for `0x04..=0x05` (Command) because [`crate::pci::PciBus`] ORs its own
    /// guest-managed Command register into those bytes.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        let n = size.clamp(1, 4);
        let mut buf = [0xffu8; 4];
        if self.backing.read(offset, &mut buf[..n]).is_err() {
            return read_le_bytes(&buf, 0, n);
        }

        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (i, byte_slot) in buf.iter_mut().take(n).enumerate() {
            let pos = offset.saturating_add(i as u16);
            match pos {
                // PciBus owns guest-visible Command bits and ORs them onto what config_read returns.
                0x04 | 0x05 => *byte_slot = 0,
                // Single-function endpoint on virtual bus 0; clear multi-function bit 7.
                0x0e => *byte_slot &= !0x80,
                // BARs and Expansion ROM BAR are owned by PciBus.
                0x10..=0x27 | 0x30..=0x33 => *byte_slot = 0,
                PCI_INT_LINE_OFFSET => *byte_slot = state.int_line,
                PCI_INT_PIN_OFFSET => *byte_slot = state.int_pin,
                _ => {
                    if let Some(ref msi) = state.msi
                        && pos >= msi.offset
                        && pos < msi.offset + msi.size()
                    {
                        *byte_slot = msi.read(pos - msi.offset, 1) as u8;
                    } else if let Some(ref msix) = state.msix
                        && pos >= msix.offset
                        && pos < msix.offset + VfioMsixCap::CAP_SIZE
                    {
                        *byte_slot = msix.cap_read(pos - msix.offset, 1) as u8;
                    }
                }
            }
        }
        read_le_bytes(&buf, 0, n)
    }

    /// Handle a guest write to PCI config space (for registers outside `PciBus`'s Command/BARs).
    pub fn write(&self, offset: u16, size: usize, value: u64) -> ConfigWriteEffect {
        let n = size.clamp(1, 4);
        let val_bytes = value.to_le_bytes();
        let mut effect = ConfigWriteEffect::default();

        // Intercept virtualized registers and check if any byte should pass through to hardware.
        let mut passthrough_bytes = Vec::with_capacity(n);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut msi_overlap = false;
            let mut msix_overlap = false;
            for (i, &b) in val_bytes.iter().take(n).enumerate() {
                let pos = offset.saturating_add(i as u16);
                if matches!(pos, 0x00..=0x05 | 0x08..=0x0f | 0x10..=0x27 | 0x30..=0x34 | PCI_INT_PIN_OFFSET) {
                    continue;
                }
                if pos == PCI_INT_LINE_OFFSET {
                    state.int_line = b;
                    continue;
                }
                if let Some(ref msi) = state.msi
                    && pos >= msi.offset
                    && pos < msi.offset + msi.size()
                {
                    msi_overlap = true;
                    continue;
                }
                if let Some(ref msix) = state.msix
                    && pos >= msix.offset
                    && pos < msix.offset + VfioMsixCap::CAP_SIZE
                {
                    msix_overlap = true;
                    continue;
                }
                passthrough_bytes.push((pos, b));
            }
            if msi_overlap && let Some(ref mut msi) = state.msi {
                let start = offset.max(msi.offset);
                let end = offset.saturating_add(n as u16).min(msi.offset + msi.size());
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.msi_changed = msi.write(start - msi.offset, sub_len, value >> shift);
            }
            if msix_overlap && let Some(ref mut msix) = state.msix {
                let start = offset.max(msix.offset);
                let end = offset.saturating_add(n as u16).min(msix.offset + VfioMsixCap::CAP_SIZE);
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.msix_changed = msix.cap_write(start - msix.offset, sub_len, value >> shift);
            }
        }

        // Forward remaining non-virtualized bytes (e.g. PCIe device control, PM CSR) to hardware.
        if passthrough_bytes.len() == n {
            let _ = self.backing.write(offset, &val_bytes[..n]);
        } else {
            for (pos, b) in passthrough_bytes {
                let _ = self.backing.write(pos, &[b]);
            }
        }
        effect
    }

    /// Synchronize physical PCI Command register (`0x04`) with guest `command` (`MEMORY`,
    /// `MASTER`, and `INTX_DISABLE` forced on whenever MSI or MSI-X is active).
    pub fn apply_command(&self, command: u16) {
        let msi_or_msix_active = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.guest_command = command;
            state.msi.as_ref().is_some_and(|m| m.enabled) || state.msix.as_ref().is_some_and(|m| m.enabled)
        };
        let mut raw = [0u8; 2];
        if self.backing.read(0x04, &mut raw).is_err() {
            return;
        }
        let hw_cmd = u16::from_le_bytes(raw);
        let managed = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE;
        let mut next = (hw_cmd & !managed) | (command & (PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
        if msi_or_msix_active || (command & PCI_COMMAND_INTX_DISABLE) != 0 {
            next |= PCI_COMMAND_INTX_DISABLE;
        }
        if next != hw_cmd {
            let _ = self.backing.write(0x04, &next.to_le_bytes());
        }
    }

    /// Handle an MMIO read targeting the virtualized MSI-X table or PBA if `(bar, offset)` matches.
    pub fn try_msix_bar_read(&self, bar: u8, offset: u64, size: usize) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let msix = state.msix.as_ref()?;
        if let Some(rel) = msix.table_contains(bar, offset) {
            return Some(msix.table_read(rel, size));
        }
        if msix.pba_contains(bar, offset).is_some() {
            return Some(0);
        }
        None
    }

    /// Handle an MMIO write targeting the virtualized MSI-X table or PBA.
    /// Returns `Some(Some(vec_idx))` if a table entry changed, `Some(None)` if handled with no
    /// change (or read-only PBA write), or `None` if `(bar, offset)` is outside MSI-X regions.
    pub fn try_msix_bar_write(&self, bar: u8, offset: u64, size: usize, value: u64) -> Option<Option<u16>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let msix = state.msix.as_mut()?;
        if let Some(rel) = msix.table_contains(bar, offset) {
            return Some(msix.table_write(rel, size, value));
        }
        if msix.pba_contains(bar, offset).is_some() {
            return Some(None);
        }
        None
    }

    /// Reset all virtualized config and MSI/MSI-X state to power-on defaults.
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.int_line = 0;
        state.guest_command = 0;
        if let Some(ref mut msi) = state.msi {
            msi.reset();
        }
        if let Some(ref mut msix) = state.msix {
            msix.reset();
        }
    }
}
