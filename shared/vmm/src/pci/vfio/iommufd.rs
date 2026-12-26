// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `iommufd` IOAS container managing guest-RAM-only DMA mappings for VFIO PCI devices.
//!
//! Opens zero paths inside the VMM: the launcher pre-opens `/dev/iommu` and hands the descriptor
//! across exec. Only guest RAM spans are mapped via `IOMMU_IOAS_MAP`; GPU-PV `gpio`/VMBus IOMEM
//! apertures, GPU-PV arenas, PCI MMIO windows, and firmware ROMs are explicitly excluded.

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Mutex;

use super::ioctl::{
    IOMMU_DESTROY, IOMMU_IOAS_ALLOC, IOMMU_IOAS_MAP, IOMMU_IOAS_MAP_FIXED_IOVA, IOMMU_IOAS_MAP_READABLE,
    IOMMU_IOAS_MAP_WRITEABLE, IOMMU_IOAS_UNMAP, IommuDestroy, IommuIoasAlloc, IommuIoasMap, IommuIoasUnmap,
    VFIO_DEVICE_ATTACH_IOMMUFD_PT, VFIO_DEVICE_BIND_IOMMUFD, VFIO_DEVICE_DETACH_IOMMUFD_PT,
    VfioDeviceAttachIommufdPt, VfioDeviceBindIommufd, VfioDeviceDetachIommufdPt, ioctl_mut,
};
use crate::error::VmmError;
use crate::mem::{GuestMemory, GuestRamSpan};
use crate::os::host_page_size;

/// One page-aligned guest RAM region to map into the `iommufd` IOAS for device DMA.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DmaRamRegion {
    pub gpa: u64,
    pub host_ptr: u64,
    pub size: u64,
}

impl DmaRamRegion {
    #[inline]
    pub const fn end(&self) -> u64 {
        self.gpa + self.size
    }
}

/// Filter `ram_spans` (from [`GuestMemory::ram_spans`]) to produce the exact guest-RAM-only
/// DMA mapping list, subtracting any `excluded` non-RAM apertures (such as the GPU-PV VMBus
/// IOMEM / `gpio` aperture, GPU-PV arena, and PCI MMIO32/MMIO64 windows).
pub fn select_dma_ram_regions_from_spans(
    ram_spans: &[GuestRamSpan],
    excluded: &[Range<u64>],
    page_size: u64,
) -> Result<Vec<DmaRamRegion>, VmmError> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(VmmError::bad_argument("invalid page size for iommufd DMA mapping"));
    }

    let mut cut_ranges: Vec<Range<u64>> = excluded
        .iter()
        .filter(|r| r.start < r.end)
        .map(|r| {
            let start = r.start & !(page_size - 1);
            let end = r.end.checked_add(page_size - 1).map_or(u64::MAX, |v| v & !(page_size - 1));
            start..end
        })
        .collect();
    cut_ranges.sort_by_key(|r| (r.start, r.end));

    let mut out = Vec::with_capacity(ram_spans.len());
    for span in ram_spans {
        if span.size == 0 {
            continue;
        }
        let size = span.size as u64;
        let host_base = span.host_ptr as u64;
        if host_base == 0
            || !host_base.is_multiple_of(page_size)
            || !span.gpa.is_multiple_of(page_size)
            || !size.is_multiple_of(page_size)
        {
            return Err(VmmError::bad_argument(format!(
                "guest RAM span gpa=0x{:x} size=0x{size:x} host_va=0x{host_base:x} is not {page_size}-byte aligned",
                span.gpa
            )));
        }
        let span_end = span
            .gpa
            .checked_add(size)
            .ok_or_else(|| VmmError::bad_argument("guest RAM span GPA overflow"))?;
        host_base
            .checked_add(size)
            .ok_or_else(|| VmmError::bad_argument("guest RAM span host VA overflow"))?;

        let mut cursor = span.gpa;
        for cut in &cut_ranges {
            if cut.end <= cursor {
                continue;
            }
            if cut.start >= span_end {
                break;
            }
            if cut.start > cursor {
                let len = cut.start - cursor;
                let delta = cursor - span.gpa;
                out.push(DmaRamRegion { gpa: cursor, host_ptr: host_base + delta, size: len });
            }
            cursor = cut.end.min(span_end);
        }
        if cursor < span_end {
            let len = span_end - cursor;
            let delta = cursor - span.gpa;
            out.push(DmaRamRegion { gpa: cursor, host_ptr: host_base + delta, size: len });
        }
    }

    out.sort_by_key(|r| r.gpa);
    for pair in out.windows(2) {
        if pair[0].end() > pair[1].gpa {
            return Err(VmmError::bad_argument("overlapping guest RAM spans for iommufd DMA mapping"));
        }
    }
    Ok(out)
}

/// Select the guest-RAM-only DMA regions from `mem`, excluding any non-RAM apertures.
pub fn select_dma_ram_regions(
    mem: &GuestMemory,
    excluded: &[Range<u64>],
) -> Result<Vec<DmaRamRegion>, VmmError> {
    let spans = mem.ram_spans();
    select_dma_ram_regions_from_spans(&spans, excluded, host_page_size() as u64)
}

/// Kernel ioctl interface for `iommufd` + VFIO cdev attachment, abstracted for unit tests.
pub(crate) trait IommufdOps: Send + Sync {
    fn ioas_alloc(&self, iommufd: RawFd) -> io::Result<u32>;
    fn ioas_map(&self, iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()>;
    fn ioas_unmap(&self, iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()>;
    fn destroy(&self, iommufd: RawFd, id: u32) -> io::Result<()>;
    fn bind_device(&self, dev_fd: RawFd, iommufd: RawFd) -> io::Result<u32>;
    fn attach_pt(&self, dev_fd: RawFd, pt_id: u32) -> io::Result<u32>;
    fn detach_pt(&self, dev_fd: RawFd) -> io::Result<()>;
}

struct SysIommufdOps;

impl IommufdOps for SysIommufdOps {
    fn ioas_alloc(&self, iommufd: RawFd) -> io::Result<u32> {
        let mut req = IommuIoasAlloc { size: size_of::<IommuIoasAlloc>() as u32, flags: 0, out_ioas_id: 0 };
        // SAFETY: `iommufd` is a live `/dev/iommu` descriptor and `req` matches `struct iommu_ioas_alloc`.
        unsafe { ioctl_mut(iommufd, IOMMU_IOAS_ALLOC, &mut req)? };
        Ok(req.out_ioas_id)
    }

    fn ioas_map(&self, iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()> {
        let mut req = IommuIoasMap {
            size: size_of::<IommuIoasMap>() as u32,
            flags: IOMMU_IOAS_MAP_FIXED_IOVA | IOMMU_IOAS_MAP_READABLE | IOMMU_IOAS_MAP_WRITEABLE,
            ioas_id,
            reserved: 0,
            user_va: region.host_ptr,
            length: region.size,
            iova: region.gpa,
        };
        // SAFETY: `iommufd` is live and `region` points to pinned guest RAM owned for VM lifetime.
        unsafe { ioctl_mut(iommufd, IOMMU_IOAS_MAP, &mut req) }
    }

    fn ioas_unmap(&self, iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()> {
        let mut req = IommuIoasUnmap {
            size: size_of::<IommuIoasUnmap>() as u32,
            ioas_id,
            iova: region.gpa,
            length: region.size,
        };
        // SAFETY: `iommufd` is live and `req` matches `struct iommu_ioas_unmap`.
        unsafe { ioctl_mut(iommufd, IOMMU_IOAS_UNMAP, &mut req) }
    }

    fn destroy(&self, iommufd: RawFd, id: u32) -> io::Result<()> {
        let mut req = IommuDestroy { size: size_of::<IommuDestroy>() as u32, id };
        // SAFETY: `iommufd` is live and `req` matches `struct iommu_destroy`.
        unsafe { ioctl_mut(iommufd, IOMMU_DESTROY, &mut req) }
    }

    fn bind_device(&self, dev_fd: RawFd, iommufd: RawFd) -> io::Result<u32> {
        let mut req = VfioDeviceBindIommufd {
            argsz: size_of::<VfioDeviceBindIommufd>() as u32,
            flags: 0,
            iommufd,
            out_devid: 0,
        };
        // SAFETY: `dev_fd` is a VFIO cdev and `iommufd` is a `/dev/iommu` descriptor.
        unsafe { ioctl_mut(dev_fd, VFIO_DEVICE_BIND_IOMMUFD, &mut req)? };
        Ok(req.out_devid)
    }

    fn attach_pt(&self, dev_fd: RawFd, pt_id: u32) -> io::Result<u32> {
        let mut req = VfioDeviceAttachIommufdPt {
            argsz: size_of::<VfioDeviceAttachIommufdPt>() as u32,
            flags: 0,
            pt_id,
        };
        // SAFETY: `dev_fd` is bound to `iommufd` and `req` matches `struct vfio_device_attach_iommufd_pt`.
        unsafe { ioctl_mut(dev_fd, VFIO_DEVICE_ATTACH_IOMMUFD_PT, &mut req)? };
        Ok(req.pt_id)
    }

    fn detach_pt(&self, dev_fd: RawFd) -> io::Result<()> {
        let mut req =
            VfioDeviceDetachIommufdPt { argsz: size_of::<VfioDeviceDetachIommufdPt>() as u32, flags: 0 };
        // SAFETY: `dev_fd` is attached to an `iommufd` page table.
        unsafe { ioctl_mut(dev_fd, VFIO_DEVICE_DETACH_IOMMUFD_PT, &mut req) }
    }
}

/// Shared `iommufd` container holding one allocated IOAS and the guest-RAM-only DMA mappings.
///
/// Every attached [`super::VfioPciDevice`] retains an `Arc<IommufdContainer>` so all devices
/// detach before the container unmaps RAM and destroys the IOAS on drop.
pub struct IommufdContainer {
    fd: OwnedFd,
    ioas_id: u32,
    ops: Box<dyn IommufdOps>,
    mapped: Mutex<Vec<DmaRamRegion>>,
}

impl IommufdContainer {
    /// Adopt a pre-opened `/dev/iommu` descriptor and allocate an IOAS.
    pub fn from_fd(fd: OwnedFd) -> Result<Self, VmmError> {
        Self::with_ops(fd, Box::new(SysIommufdOps))
    }

    pub(crate) fn with_ops(fd: OwnedFd, ops: Box<dyn IommufdOps>) -> Result<Self, VmmError> {
        let ioas_id = ops.ioas_alloc(fd.as_raw_fd())?;
        Ok(Self { fd, ioas_id, ops, mapped: Mutex::default() })
    }

    #[inline]
    pub const fn ioas_id(&self) -> u32 {
        self.ioas_id
    }

    #[inline]
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Map guest RAM regions into the IOAS via `IOMMU_IOAS_MAP`, excluding all non-RAM apertures
    /// (such as GPU-PV `gpio`/VMBus IOMEM and PCI MMIO). Rolls back any partial mappings on error.
    pub fn map_guest_ram(&self, mem: &GuestMemory, excluded: &[Range<u64>]) -> Result<(), VmmError> {
        let regions = select_dma_ram_regions(mem, excluded)?;
        self.map_regions(&regions)
    }

    pub(crate) fn map_regions(&self, regions: &[DmaRamRegion]) -> Result<(), VmmError> {
        let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
        let start_len = mapped.len();
        for &region in regions {
            if let Err(err) = self.ops.ioas_map(self.fd.as_raw_fd(), self.ioas_id, region) {
                for rollback in mapped.drain(start_len..).rev() {
                    let _ = self.ops.ioas_unmap(self.fd.as_raw_fd(), self.ioas_id, rollback);
                }
                return Err(VmmError::from(err));
            }
            mapped.push(region);
        }
        Ok(())
    }

    /// Snapshot of currently mapped guest RAM DMA regions.
    pub fn mapped_regions(&self) -> Vec<DmaRamRegion> {
        self.mapped.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Bind a pre-opened VFIO device cdev to this `iommufd` and attach it to our IOAS.
    pub fn bind_and_attach_device(&self, dev_fd: RawFd) -> Result<u32, VmmError> {
        let dev_id = self.ops.bind_device(dev_fd, self.fd.as_raw_fd())?;
        let _attached_pt = self.ops.attach_pt(dev_fd, self.ioas_id)?;
        Ok(dev_id)
    }

    /// Detach a VFIO device cdev from our IOAS.
    pub fn detach_device(&self, dev_fd: RawFd) -> Result<(), VmmError> {
        self.ops.detach_pt(dev_fd).map_err(VmmError::from)
    }
}

impl Drop for IommufdContainer {
    fn drop(&mut self) {
        let mapped = self.mapped.get_mut().unwrap_or_else(|e| e.into_inner());
        for region in mapped.drain(..).rev() {
            let _ = self.ops.ioas_unmap(self.fd.as_raw_fd(), self.ioas_id, region);
        }
        let _ = self.ops.destroy(self.fd.as_raw_fd(), self.ioas_id);
    }
}
