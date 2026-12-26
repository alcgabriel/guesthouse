// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux UAPI definitions and thin syscall wrappers for VFIO cdev (`linux/vfio.h`) and
//! `iommufd` (`linux/iommufd.h`).

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

/// Shared `_IOC_TYPE` magic byte `';'` (`0x3b`) used by both VFIO and `iommufd`.
pub const VFIO_TYPE: u32 = b';' as u32;
pub const VFIO_BASE: u32 = 100;
pub const IOMMUFD_TYPE: u32 = b';' as u32;
pub const IOMMUFD_CMD_BASE: u32 = 0x80;

const fn ioc_none(ty: u32, nr: u32) -> u32 {
    (ty << 8) | nr
}

// Exact VFIO cdev ioctl request numbers (must match `shared/jail/src/filters/vmm.rs::VMM_VFIO_IOCTLS`).
pub const VFIO_DEVICE_GET_INFO: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 7);
pub const VFIO_DEVICE_GET_REGION_INFO: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 8);
pub const VFIO_DEVICE_GET_IRQ_INFO: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 9);
pub const VFIO_DEVICE_SET_IRQS: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 10);
pub const VFIO_DEVICE_RESET: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 11);
pub const VFIO_DEVICE_BIND_IOMMUFD: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 18);
pub const VFIO_DEVICE_ATTACH_IOMMUFD_PT: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 19);
pub const VFIO_DEVICE_DETACH_IOMMUFD_PT: u32 = ioc_none(VFIO_TYPE, VFIO_BASE + 20);

// Exact `iommufd` ioctl request numbers (must match `shared/jail/src/filters/vmm.rs::VMM_VFIO_IOCTLS`).
pub const IOMMU_DESTROY: u32 = ioc_none(IOMMUFD_TYPE, IOMMUFD_CMD_BASE);
pub const IOMMU_IOAS_ALLOC: u32 = ioc_none(IOMMUFD_TYPE, IOMMUFD_CMD_BASE + 1);
pub const IOMMU_IOAS_MAP: u32 = ioc_none(IOMMUFD_TYPE, IOMMUFD_CMD_BASE + 5);
pub const IOMMU_IOAS_UNMAP: u32 = ioc_none(IOMMUFD_TYPE, IOMMUFD_CMD_BASE + 6);

// `enum iommufd_ioas_map_flags`
pub const IOMMU_IOAS_MAP_FIXED_IOVA: u32 = 1 << 0;
pub const IOMMU_IOAS_MAP_WRITEABLE: u32 = 1 << 1;
pub const IOMMU_IOAS_MAP_READABLE: u32 = 1 << 2;

// `struct vfio_device_info.flags`
pub const VFIO_DEVICE_FLAGS_RESET: u32 = 1 << 0;
pub const VFIO_DEVICE_FLAGS_PCI: u32 = 1 << 1;

// `struct vfio_region_info.flags`
pub const VFIO_REGION_INFO_FLAG_READ: u32 = 1 << 0;
pub const VFIO_REGION_INFO_FLAG_WRITE: u32 = 1 << 1;
pub const VFIO_REGION_INFO_FLAG_MMAP: u32 = 1 << 2;
pub const VFIO_REGION_INFO_FLAG_CAPS: u32 = 1 << 3;

// VFIO region capability IDs
pub const VFIO_REGION_INFO_CAP_SPARSE_MMAP: u16 = 1;
pub const VFIO_REGION_INFO_CAP_MSIX_MAPPABLE: u16 = 3;

// VFIO PCI region indices
pub const VFIO_PCI_BAR0_REGION_INDEX: u32 = 0;
pub const VFIO_PCI_BAR5_REGION_INDEX: u32 = 5;
pub const VFIO_PCI_ROM_REGION_INDEX: u32 = 6;
pub const VFIO_PCI_CONFIG_REGION_INDEX: u32 = 7;

// VFIO PCI IRQ indices
pub const VFIO_PCI_INTX_IRQ_INDEX: u32 = 0;
pub const VFIO_PCI_MSI_IRQ_INDEX: u32 = 1;
pub const VFIO_PCI_MSIX_IRQ_INDEX: u32 = 2;

// `struct vfio_irq_info.flags`
pub const VFIO_IRQ_INFO_EVENTFD: u32 = 1 << 0;
pub const VFIO_IRQ_INFO_MASKABLE: u32 = 1 << 1;
pub const VFIO_IRQ_INFO_AUTOMASKED: u32 = 1 << 2;
pub const VFIO_IRQ_INFO_NORESIZE: u32 = 1 << 3;

// `struct vfio_irq_set.flags`
pub const VFIO_IRQ_SET_DATA_NONE: u32 = 1 << 0;
pub const VFIO_IRQ_SET_DATA_BOOL: u32 = 1 << 1;
pub const VFIO_IRQ_SET_DATA_EVENTFD: u32 = 1 << 2;
pub const VFIO_IRQ_SET_ACTION_MASK: u32 = 1 << 3;
pub const VFIO_IRQ_SET_ACTION_UNMASK: u32 = 1 << 4;
pub const VFIO_IRQ_SET_ACTION_TRIGGER: u32 = 1 << 5;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IommuDestroy {
    pub size: u32,
    pub id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IommuIoasAlloc {
    pub size: u32,
    pub flags: u32,
    pub out_ioas_id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IommuIoasMap {
    pub size: u32,
    pub flags: u32,
    pub ioas_id: u32,
    pub reserved: u32,
    pub user_va: u64,
    pub length: u64,
    pub iova: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IommuIoasUnmap {
    pub size: u32,
    pub ioas_id: u32,
    pub iova: u64,
    pub length: u64,
}

/// Core `struct vfio_device_bind_iommufd` (16 bytes, compatible with Linux 6.2+).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioDeviceBindIommufd {
    pub argsz: u32,
    pub flags: u32,
    pub iommufd: i32,
    pub out_devid: u32,
}

/// Core `struct vfio_device_attach_iommufd_pt` (12 bytes, compatible with Linux 6.2+).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioDeviceAttachIommufdPt {
    pub argsz: u32,
    pub flags: u32,
    pub pt_id: u32,
}

/// Core `struct vfio_device_detach_iommufd_pt` (8 bytes, compatible with Linux 6.2+).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioDeviceDetachIommufdPt {
    pub argsz: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioDeviceInfo {
    pub argsz: u32,
    pub flags: u32,
    pub num_regions: u32,
    pub num_irqs: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioRegionInfo {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub cap_offset: u32,
    pub size: u64,
    pub offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioInfoCapHeader {
    pub id: u16,
    pub version: u16,
    pub next: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioRegionSparseMmapArea {
    pub offset: u64,
    pub size: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioRegionInfoCapSparseMmap {
    pub header: VfioInfoCapHeader,
    pub nr_areas: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioIrqInfo {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub count: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioIrqSetHeader {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub start: u32,
    pub count: u32,
}

/// Execute an ioctl taking a mutable pointer to a `#[repr(C)]` struct.
///
/// # Safety
/// `fd` must be a valid open descriptor and `arg` must match the kernel UAPI type expected by
/// `request`.
pub unsafe fn ioctl_mut<T>(fd: RawFd, request: u32, arg: &mut T) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, arg as *mut T) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Execute an ioctl taking a raw pointer to a variable-length UAPI buffer.
///
/// # Safety
/// `fd` must be valid and `ptr` must point to a buffer sized according to the header's `argsz`.
pub unsafe fn ioctl_ptr(fd: RawFd, request: u32, ptr: *mut u8) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, ptr) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Execute a no-argument ioctl (such as `VFIO_DEVICE_RESET`).
///
/// # Safety
/// `fd` must be a valid open descriptor supporting `request`.
pub unsafe fn ioctl_none(fd: RawFd, request: u32) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Create a non-blocking, close-on-exec `eventfd` for VFIO/KVM interrupt wiring.
pub fn create_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: `eventfd` takes plain integer arguments and returns a new descriptor or -1.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is newly created and owned exclusively by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Read `buf.len()` bytes from a VFIO region at `offset` using `pread`.
pub fn pread_exact(fd: RawFd, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let off = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vfio pread offset overflow"))?;
    let mut done = 0usize;
    while done < buf.len() {
        // SAFETY: `buf[done..]` is writable for `buf.len() - done` bytes and `fd` is open.
        let n = unsafe {
            libc::pread(
                fd,
                buf.as_mut_ptr().add(done).cast(),
                buf.len() - done,
                off.saturating_add(done as libc::off_t),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short vfio pread"));
        }
        done += n as usize;
    }
    Ok(())
}

/// Write `buf` to a VFIO region at `offset` using `pwrite`.
pub fn pwrite_all(fd: RawFd, offset: u64, buf: &[u8]) -> io::Result<()> {
    let off = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vfio pwrite offset overflow"))?;
    let mut done = 0usize;
    while done < buf.len() {
        // SAFETY: `buf[done..]` is readable for `buf.len() - done` bytes and `fd` is open.
        let n = unsafe {
            libc::pwrite(
                fd,
                buf.as_ptr().add(done).cast(),
                buf.len() - done,
                off.saturating_add(done as libc::off_t),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short vfio pwrite"));
        }
        done += n as usize;
    }
    Ok(())
}
