// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Transfers on a usbfs that is made up, which writes to them as the kernel does.

use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct Kernel {
    running: Vec<*mut Urb>,
    ended: VecDeque<*mut Urb>,
    unplugged: bool,
    keeps_discarded: bool,
    /// How much room there is, if there is a limit.
    room: Option<usize>,
    /// The length of each piece it was given.
    given: Vec<usize>,
}

impl Kernel {
    fn holds(&self) -> usize {
        // SAFETY: `Urbs` keeps every transfer it hasn't got back.
        self.running.iter().chain(&self.ended).map(|urb| unsafe { (**urb).buffer_length } as usize).sum()
    }
}

#[derive(Default)]
struct FakeUsbfs(RefCell<Kernel>);

fn errno(code: c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

impl Usbfs for FakeUsbfs {
    fn submit(&self, urb: *mut Urb) -> io::Result<()> {
        let mut kernel = self.0.borrow_mut();
        if kernel.unplugged {
            return Err(errno(libc::ENODEV));
        }
        // SAFETY: It is live, or it wouldn't be given.
        let length = unsafe { (*urb).buffer_length } as usize;
        if kernel.room.is_some_and(|room| kernel.holds() + length > room) {
            return Err(errno(libc::ENOMEM));
        }
        kernel.given.push(length);
        kernel.running.push(urb);
        Ok(())
    }

    fn discard(&self, urb: *mut Urb) -> io::Result<()> {
        let mut kernel = self.0.borrow_mut();
        let Some(at) = kernel.running.iter().position(|u| *u == urb) else {
            return Err(errno(libc::EINVAL));
        };
        if !kernel.keeps_discarded {
            kernel.running.remove(at);
            // SAFETY: `Urbs` keeps every transfer it hasn't got back.
            unsafe { (*urb).status = -libc::ENOENT };
            kernel.ended.push_back(urb);
        }
        Ok(())
    }

    fn reap(&self) -> io::Result<*mut Urb> {
        let mut kernel = self.0.borrow_mut();
        let none = if kernel.unplugged { libc::ENODEV } else { libc::EAGAIN };
        kernel.ended.pop_front().ok_or_else(|| errno(none))
    }
}

impl FakeUsbfs {
    /// The device moves this much of a transfer, and with a status the transfer ends there.
    fn moves(&self, endpoint: u8, data: &[u8], status: Option<c_int>) {
        let mut kernel = self.0.borrow_mut();
        // SAFETY: `Urbs` keeps every transfer it hasn't got back, with the buffer its length is of.
        unsafe {
            let at = kernel.running.iter().position(|urb| (**urb).endpoint == endpoint).expect("no transfer");
            let urb = &mut *kernel.running[at];
            let head = if urb.kind == TYPE_CONTROL { SETUP_BYTES } else { 0 };
            let start = head + urb.actual_length as usize;
            assert!(start + data.len() <= urb.buffer_length as usize);
            std::ptr::copy_nonoverlapping(data.as_ptr(), urb.buffer.cast::<u8>().add(start), data.len());
            urb.actual_length += data.len() as c_int;
            if let Some(status) = status {
                urb.status = status;
                let urb = kernel.running.remove(at);
                kernel.ended.push_back(urb);
            }
        }
    }

    fn given(&self) -> Vec<usize> {
        std::mem::take(&mut self.0.borrow_mut().given)
    }

    /// Inspect the submitted `Urb` and its trailing `IsoPacketDesc` array for `endpoint`.
    fn inspect_iso(&self, endpoint: u8) -> (u8, c_uint, c_int, Vec<IsoPacketDesc>) {
        let kernel = self.0.borrow();
        // SAFETY: `Urbs` keeps every submitted URB live until reaped, with `number_of_packets`
        // trailing `IsoPacketDesc` entries allocated immediately after `Urb`.
        unsafe {
            let urb_ptr =
                kernel.running.iter().copied().find(|&u| (*u).endpoint == endpoint).expect("no transfer");
            let urb = &*urb_ptr;
            let n = usize::try_from(urb.number_of_packets).unwrap_or(0);
            let pkts = std::slice::from_raw_parts(
                urb_ptr.cast::<u8>().add(size_of::<Urb>()).cast::<IsoPacketDesc>(),
                n,
            );
            (urb.kind, urb.flags, urb.buffer_length, pkts.to_vec())
        }
    }

    /// Complete an in-flight isochronous URB, writing sparse per-packet IN payloads into their
    /// packet slots (or reading OUT bytes) and filling per-packet `actual_length` and `status`.
    fn complete_iso(
        &self,
        endpoint: u8,
        urb_status: c_int,
        frames: &[(&[u8], c_uint, c_int)],
        set_urb_actual: bool,
    ) -> Vec<u8> {
        let mut kernel = self.0.borrow_mut();
        let mut out_bytes = Vec::new();
        // SAFETY: `Urbs` keeps every submitted ISO URB and its buffer live until reaped.
        unsafe {
            let at = kernel.running.iter().position(|urb| (**urb).endpoint == endpoint).expect("no transfer");
            let urb_ptr = kernel.running.remove(at);
            let urb = &mut *urb_ptr;
            assert_eq!(urb.kind, TYPE_ISO);
            assert_eq!(urb.flags, USBDEVFS_URB_ISO_ASAP);
            let n = usize::try_from(urb.number_of_packets).unwrap();
            assert_eq!(n, frames.len());
            let pkts = std::slice::from_raw_parts_mut(
                urb_ptr.cast::<u8>().add(size_of::<Urb>()).cast::<IsoPacketDesc>(),
                n,
            );
            let is_in = endpoint & 0x80 != 0;
            let mut offset = 0usize;
            let mut total_actual = 0usize;
            for (desc, &(payload, reported_actual, pkt_status)) in pkts.iter_mut().zip(frames) {
                let slot_len = desc.length as usize;
                assert!(offset + slot_len <= urb.buffer_length as usize);
                if is_in {
                    assert!(payload.len() <= slot_len);
                    if !payload.is_empty() {
                        std::ptr::copy_nonoverlapping(
                            payload.as_ptr(),
                            urb.buffer.cast::<u8>().add(offset),
                            payload.len(),
                        );
                    }
                } else if slot_len > 0 {
                    out_bytes.extend_from_slice(std::slice::from_raw_parts(
                        urb.buffer.cast::<u8>().add(offset),
                        slot_len,
                    ));
                }
                desc.actual_length = reported_actual;
                desc.status = pkt_status as c_uint;
                total_actual += reported_actual as usize;
                offset += slot_len;
            }
            assert_eq!(offset, urb.buffer_length as usize);
            urb.actual_length = if set_urb_actual { total_actual as c_int } else { 0 };
            urb.status = urb_status;
            kernel.ended.push_back(urb_ptr);
        }
        out_bytes
    }

    fn unplug(&self) {
        let mut kernel = self.0.borrow_mut();
        kernel.unplugged = true;
        // As usbfs does with what is still open when the device goes: it is never given back.
        kernel.running.clear();
    }
}

fn read(urbs: &mut Urbs, usbfs: &FakeUsbfs, endpoint: u8, length: usize) -> UsbTransferReply {
    urbs.start(usbfs, endpoint, Kind::Bulk, 512, vec![0; length], MAX_KERNEL_BYTES).unwrap()
}

fn data(bytes: &[u8]) -> UsbTransferReply {
    UsbTransferReply::Data(bytes.to_vec())
}

#[test]
#[cfg(target_pointer_width = "64")]
fn a_urb_is_laid_out_as_the_kernel_reads_it() {
    use std::mem::offset_of;

    assert_eq!(size_of::<Urb>(), 56);
    let offsets = [
        offset_of!(Urb, endpoint),
        offset_of!(Urb, status),
        offset_of!(Urb, flags),
        offset_of!(Urb, buffer),
        offset_of!(Urb, buffer_length),
        offset_of!(Urb, actual_length),
        offset_of!(Urb, start_frame),
        offset_of!(Urb, number_of_packets),
        offset_of!(Urb, error_count),
        offset_of!(Urb, signr),
        offset_of!(Urb, usercontext),
    ];
    assert_eq!(offsets, [1, 4, 8, 16, 24, 28, 32, 36, 40, 44, 48]);
    assert_eq!(size_of::<IsoPacketDesc>(), 12);
    assert_eq!(align_of::<IsoPacketDesc>(), 4);
    assert_eq!(offset_of!(IsoPacketDesc, length), 0);
    assert_eq!(offset_of!(IsoPacketDesc, actual_length), 4);
    assert_eq!(offset_of!(IsoPacketDesc, status), 8);
    let (layout, tail_offset) = UrbBox::layout(4).unwrap();
    assert_eq!(tail_offset, 56);
    assert_eq!(layout.align(), align_of::<Urb>());
    assert_eq!(layout.size(), 56 + 4 * 12);
    assert_eq!(USBDEVFS_SUBMITURB as u32, 0x8038_550a);
    assert_eq!(USBDEVFS_DISCARDURB as u32, 0x0000_550b);
    assert_eq!(USBDEVFS_REAPURBNDELAY as u32, 0x4008_550d);
}

#[test]
fn a_read_stays_open_until_the_device_answers() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    assert_eq!(read(&mut urbs, &usbfs, 0x81, 2048), UsbTransferReply::Pending);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    // More than one packet, and the last of them short.
    usbfs.moves(0x81, &[7; 512], None);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    usbfs.moves(0x81, &[8; 4], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x81, data(&[&[7; 512][..], &[8; 4]].concat()))));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(urbs.bytes(), 0);
}

#[test]
fn an_endpoint_has_one_transfer_at_a_time() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    assert_eq!(read(&mut urbs, &usbfs, 0x81, 8), UsbTransferReply::Pending);
    let second = urbs.start(&usbfs, 0x81, Kind::Bulk, 512, vec![0; 8], MAX_KERNEL_BYTES);
    assert_eq!(second.unwrap_err().kind(), io::ErrorKind::ResourceBusy);
    assert_eq!(read(&mut urbs, &usbfs, 0x82, 8), UsbTransferReply::Pending);
    assert_eq!(urbs.bytes(), 16);
}

#[test]
fn control_requests_and_writes_end_with_what_the_device_said() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let setup = [0x80, 6, 0, 1, 0, 0, 18, 0];
    let mut buffer = setup.to_vec();
    buffer.resize(8 + 18, 0);
    urbs.start(&usbfs, 0, Kind::Control, 1, buffer, MAX_KERNEL_BYTES).unwrap();
    usbfs.moves(0, &[18, 1, 0, 2], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0, data(&[18, 1, 0, 2]))));

    for (moved, status, reply) in [
        (4, 0, data(&[])),
        (3, 0, UsbTransferReply::Stall),
        (0, -libc::EPIPE, UsbTransferReply::Stall),
        (0, -libc::EPROTO, UsbTransferReply::Stall),
    ] {
        urbs.start(&usbfs, 0x02, Kind::Interrupt, 512, vec![1; 4], MAX_KERNEL_BYTES).unwrap();
        usbfs.moves(0x02, &vec![1; moved], Some(status));
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x02, reply)));
    }
}

#[test]
fn a_stopped_read_goes_on_with_what_it_had_got() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    // Stopped after the first of its packets.
    read(&mut urbs, &usbfs, 0x81, 1024);
    usbfs.moves(0x81, &[1; 512], None);
    urbs.cancel(&usbfs, 0x81, true);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(read(&mut urbs, &usbfs, 0x81, 1024), UsbTransferReply::Pending);
    usbfs.moves(0x81, &[2; 4], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x81, data(&[&[1; 512][..], &[2; 4]].concat()))));

    // The device had answered just before.
    read(&mut urbs, &usbfs, 0x81, 1024);
    usbfs.moves(0x81, &[3; 4], Some(0));
    urbs.cancel(&usbfs, 0x81, true);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(read(&mut urbs, &usbfs, 0x81, 1024), data(&[3; 4]));

    // Another transfer than the one that was stopped starts with nothing.
    read(&mut urbs, &usbfs, 0x81, 1024);
    usbfs.moves(0x81, &[4; 4], Some(0));
    urbs.cancel(&usbfs, 0x81, true);
    assert_eq!(read(&mut urbs, &usbfs, 0x81, 64), UsbTransferReply::Pending);
}

fn ask(urbs: &mut Urbs, usbfs: &FakeUsbfs, setup: [u8; SETUP_BYTES]) -> UsbTransferReply {
    let mut buffer = setup.to_vec();
    buffer.resize(SETUP_BYTES + usize::from(u16::from_le_bytes([setup[6], setup[7]])), 0);
    urbs.start(usbfs, 0, Kind::Control, 1, buffer, MAX_KERNEL_BYTES).unwrap()
}

#[test]
fn an_answer_that_comes_as_its_request_is_stopped_is_there_for_the_same_request() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let status = [0xc1, 1, 0, 0, 0, 0, 4, 0];
    let stopped = |urbs: &mut Urbs, answer: &[u8], ended| {
        assert_eq!(ask(urbs, &usbfs, status), UsbTransferReply::Pending);
        usbfs.moves(0, answer, ended);
        urbs.cancel(&usbfs, 0, true);
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    };
    stopped(&mut urbs, &[1, 2, 3], Some(0));
    assert_eq!(ask(&mut urbs, &usbfs, status), data(&[1, 2, 3]));
    assert_eq!(urbs.bytes(), 0);

    // Another request of the same length is not that one, and nor is the same one after it.
    stopped(&mut urbs, &[1, 2, 3], Some(0));
    for value in [1, 0] {
        assert_eq!(ask(&mut urbs, &usbfs, [0xc1, 1, value, 0, 0, 0, 4, 0]), UsbTransferReply::Pending);
        urbs.cancel(&usbfs, 0, false);
    }

    // The device says all of it again after a part, or a refusal.
    for (answer, ended) in [(&[1, 2][..], None), (&[], Some(-libc::EPIPE))] {
        stopped(&mut urbs, answer, ended);
        assert_eq!(urbs.bytes(), 0);
        assert_eq!(ask(&mut urbs, &usbfs, status), UsbTransferReply::Pending);
        urbs.cancel(&usbfs, 0, false);
    }
}

/// A read that no device answers.
pub(in super::super) fn open_read(urbs: &mut Urbs, endpoint: u8, length: usize) {
    assert_eq!(read(urbs, &FakeUsbfs::default(), endpoint, length), UsbTransferReply::Pending);
}

/// A read of a device that had sent all of it when the guest stopped the endpoint.
pub(in super::super) fn stopped_read(urbs: &mut Urbs, endpoint: u8, length: usize) {
    let usbfs = FakeUsbfs::default();
    assert_eq!(read(urbs, &usbfs, endpoint, length), UsbTransferReply::Pending);
    for piece in vec![7; length].chunks(length.min(MAX_KERNEL_BYTES / SHARE)) {
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        usbfs.moves(endpoint, piece, Some(0));
    }
    urbs.cancel(&usbfs, endpoint, true);
}

#[test]
fn all_of_a_read_counts_however_often_it_stops() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    for part in 0..3 {
        read(&mut urbs, &usbfs, 0x81, 4096);
        assert_eq!(urbs.bytes(), 4096);
        usbfs.moves(0x81, &[part; 512], None);
        urbs.cancel(&usbfs, 0x81, true);
        assert_eq!(urbs.bytes(), 4096);
        // To go on needs nothing more, and another transfer takes its place.
        assert_eq!(urbs.bytes_with(0x81, 4096), 4096);
        assert_eq!(urbs.bytes_with(0x81, 64), 64);
        assert_eq!(urbs.bytes_with(0x82, 64), 4096 + 64);
    }
    // Also while the kernel doesn't give it back.
    read(&mut urbs, &usbfs, 0x81, 4096);
    usbfs.0.borrow_mut().keeps_discarded = true;
    urbs.cancel(&usbfs, 0x81, true);
    assert_eq!(urbs.bytes(), 4096);
    usbfs.moves(0x81, &[3; 4], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(urbs.bytes(), 0);
}

#[test]
fn a_cancelled_transfer_leaves_nothing_behind() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    for ended in [None, Some(0)] {
        read(&mut urbs, &usbfs, 0x81, 1024);
        usbfs.moves(0x81, &[1; 512], ended);
        urbs.cancel(&usbfs, 0x81, false);
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        // The guest gives a stopped one up.
        read(&mut urbs, &usbfs, 0x81, 1024);
        usbfs.moves(0x81, &[1; 512], ended);
        urbs.cancel(&usbfs, 0x81, true);
        urbs.cancel(&usbfs, 0x81, false);
        assert_eq!(urbs.bytes(), 0);
        assert_eq!(read(&mut urbs, &usbfs, 0x81, 1024), UsbTransferReply::Pending);
        urbs.cancel(&usbfs, 0x81, false);
    }
    // Data for the device is never sent twice.
    urbs.start(&usbfs, 0x02, Kind::Bulk, 512, vec![1; 1024], MAX_KERNEL_BYTES).unwrap();
    usbfs.moves(0x02, &[1; 512], None);
    urbs.cancel(&usbfs, 0x02, true);
    assert_eq!(urbs.bytes(), 0);
}

#[test]
fn transfers_the_kernel_takes_away_with_an_interface_have_failed() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    for endpoint in [0x81, 0x82] {
        read(&mut urbs, &usbfs, endpoint, 8);
    }
    urbs.end_where(&usbfs, |endpoint| endpoint == 0x82);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x82, UsbTransferReply::Stall)));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    usbfs.moves(0x81, &[1; 8], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x81, data(&[1; 8]))));
}

#[test]
fn an_unplugged_device_is_noticed_with_and_without_a_transfer() {
    for open in [false, true] {
        let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
        if open {
            read(&mut urbs, &usbfs, 0x81, 8);
        }
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        assert!(!urbs.unplugged());
        usbfs.unplug();
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        assert!(urbs.unplugged());
        let refused = urbs.start(&usbfs, 0x02, Kind::Bulk, 512, vec![1; 4], MAX_KERNEL_BYTES).unwrap_err();
        assert!(super::super::is_gone(&refused));
    }
}

#[test]
fn what_the_kernel_does_not_give_back_stays_until_the_device_is_closed() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    usbfs.0.borrow_mut().keeps_discarded = true;
    read(&mut urbs, &usbfs, 0x81, 8);
    urbs.cancel(&usbfs, 0x81, false);
    assert_eq!(urbs.bytes(), 8);
    // The kernel still writes to it, and it is told of nobody.
    usbfs.moves(0x81, &[1; 8], Some(0));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(urbs.bytes(), 0);
}

const MIB: usize = 1024 * 1024;

/// Bytes that show where in the transfer they belong.
fn numbered(length: usize) -> Vec<u8> {
    (0..length).map(|at| (at / 512 % 251) as u8).collect()
}

#[test]
fn a_long_read_goes_to_the_kernel_in_pieces_and_is_told_whole() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let sent = numbered(3 * MIB);
    read(&mut urbs, &usbfs, 0x81, 3 * MIB);
    for at in 0..3 {
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        assert_eq!(usbfs.given(), [MIB]);
        usbfs.moves(0x81, &sent[at * MIB..(at + 1) * MIB], Some(0));
    }
    assert!(urbs.next(&usbfs, MAX_KERNEL_BYTES) == Some((0x81, data(&sent))));

    // The device has less, and says so in the middle of a piece or with an empty packet at its end.
    for last in [700, 0] {
        read(&mut urbs, &usbfs, 0x81, 3 * MIB);
        usbfs.moves(0x81, &sent[..MIB], Some(0));
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        usbfs.moves(0x81, &sent[MIB..MIB + last], Some(0));
        assert!(urbs.next(&usbfs, MAX_KERNEL_BYTES) == Some((0x81, data(&sent[..MIB + last]))));
        assert_eq!(usbfs.given().len(), 2);
    }

    // As much as a disk is usually asked for is one piece.
    read(&mut urbs, &usbfs, 0x81, MIB);
    assert_eq!(usbfs.given(), [MIB]);
}

#[test]
fn a_long_write_goes_out_in_order_and_once() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let sent = numbered(2 * MIB + 100);
    let start =
        |urbs: &mut Urbs| urbs.start(&usbfs, 0x02, Kind::Bulk, 512, sent.clone(), MAX_KERNEL_BYTES).unwrap();
    assert_eq!(start(&mut urbs), UsbTransferReply::Pending);
    let mut taken = Vec::new();
    for length in [MIB, MIB, 100] {
        assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
        assert_eq!(usbfs.given(), [length]);
        let piece = {
            let kernel = usbfs.0.borrow();
            // SAFETY: The piece is running, and its buffer as long as it says.
            unsafe { std::slice::from_raw_parts((*kernel.running[0]).buffer.cast::<u8>(), length) }.to_vec()
        };
        usbfs.moves(0x02, &piece, Some(0));
        taken.extend(piece);
    }
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x02, data(&[]))));
    assert!(taken == sent);

    // One that is stopped between two pieces doesn't go on.
    start(&mut urbs);
    usbfs.moves(0x02, &sent[..MIB], Some(0));
    urbs.cancel(&usbfs, 0x02, true);
    usbfs.given();
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert!(usbfs.given().is_empty());
    assert_eq!(urbs.bytes(), 0);
}

#[test]
fn a_long_read_that_is_stopped_goes_on_where_it_was() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let sent = numbered(2 * MIB);
    read(&mut urbs, &usbfs, 0x81, 2 * MIB);
    usbfs.moves(0x81, &sent[..MIB], Some(0));
    // Stopped before the next piece, and in the middle of it.
    urbs.cancel(&usbfs, 0x81, true);
    read(&mut urbs, &usbfs, 0x81, 2 * MIB);
    usbfs.moves(0x81, &sent[MIB..MIB + 512], None);
    urbs.cancel(&usbfs, 0x81, true);
    read(&mut urbs, &usbfs, 0x81, 2 * MIB);
    usbfs.moves(0x81, &sent[MIB + 512..], Some(0));
    assert!(urbs.next(&usbfs, MAX_KERNEL_BYTES) == Some((0x81, data(&sent))));
}

#[test]
fn pieces_end_with_a_whole_packet() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    // Of a slow device with odd packets.
    urbs.start(&usbfs, 0x81, Kind::Interrupt, 10, vec![0; 1000], 1024).unwrap();
    assert_eq!(usbfs.given(), [250]);
    urbs.start(&usbfs, 0x82, Kind::Interrupt, 10, vec![0; 1000], 1024).unwrap();
    assert_eq!(usbfs.given(), [190]);
}

#[test]
fn reads_without_end_leave_room_for_others_and_never_take_more_than_the_limit() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    for endpoint in 0x81..=0x8f {
        assert_eq!(read(&mut urbs, &usbfs, endpoint, 4 * MIB), UsbTransferReply::Pending);
    }
    assert_eq!(usbfs.given().len(), 15);
    let held = usbfs.0.borrow().holds();
    assert_eq!(urbs.in_kernel(), held);
    assert!(held < MAX_KERNEL_BYTES);
    urbs.start(&usbfs, 0x02, Kind::Bulk, 512, vec![1; 4096], MAX_KERNEL_BYTES).unwrap();
    let mut request = vec![0x80, 6, 0, 1, 0, 0, 18, 0];
    request.resize(8 + 18, 0);
    urbs.start(&usbfs, 0, Kind::Control, 1, request, MAX_KERNEL_BYTES).unwrap();
    assert_eq!(usbfs.given(), [4096, 26]);
    assert!(!urbs.waits_for_room());
}

#[test]
fn each_endpoint_gets_at_least_a_packet_however_much_the_others_hold() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let limit = 64 * 1024;
    // A device that is silent until it is told what to say.
    for endpoint in 0x81..=0x8f {
        let started = urbs.start(&usbfs, endpoint, Kind::Bulk, 512, vec![0; MIB], limit).unwrap();
        assert_eq!(started, UsbTransferReply::Pending);
    }
    assert!(!urbs.waits_for_room());
    assert!(limit - urbs.in_kernel() < SHARE * 512, "{} are held", urbs.in_kernel());
    usbfs.given();

    urbs.start(&usbfs, 0x02, Kind::Bulk, 512, vec![1; 1100], limit).unwrap();
    for (length, ends) in [(512, None), (512, None), (76, Some((0x02, data(&[]))))] {
        assert_eq!(usbfs.given(), [length]);
        usbfs.moves(0x02, &vec![1; length], Some(0));
        assert_eq!(urbs.next(&usbfs, limit), ends);
    }
    let mut request = vec![0x80, 6, 0, 1, 0, 0, 0, 16];
    request.resize(SETUP_BYTES + 4096, 0);
    urbs.start(&usbfs, 0, Kind::Control, 1, request, limit).unwrap();
    assert_eq!(usbfs.given(), [SETUP_BYTES + 4096]);
    assert!(urbs.in_kernel() <= limit + 16 * 512 + SETUP_BYTES + 4096);

    // The kernel itself may have no room for even that, and has some later.
    usbfs.0.borrow_mut().room = Some(0);
    urbs.start(&usbfs, 0x02, Kind::Bulk, 512, vec![1; 1024], limit).unwrap();
    assert!(urbs.waits_for_room());
    usbfs.0.borrow_mut().room = None;
    assert_eq!(urbs.next(&usbfs, limit), None);
    assert_eq!(usbfs.given(), [512]);
}

#[test]
fn a_transfer_the_kernel_has_no_room_for_waits_and_does_not_fail() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());
    let next = |urbs: &mut Urbs| urbs.next(&usbfs, MAX_KERNEL_BYTES);
    let room = |bytes| usbfs.0.borrow_mut().room = Some(bytes);
    // Other programs have nearly all of it: a smaller piece does.
    room(300 * 1024);
    read(&mut urbs, &usbfs, 0x81, MIB);
    assert_eq!(usbfs.given(), [256 * 1024]);
    assert!(!urbs.waits_for_room());
    usbfs.moves(0x81, &vec![1; 256 * 1024], Some(0));
    // And then all of it.
    room(0);
    assert_eq!(next(&mut urbs), None);
    let mut request = vec![0x80, 6, 0, 1, 0, 0, 4, 0];
    request.resize(8 + 4, 0);
    let asked = urbs.start(&usbfs, 0, Kind::Control, 1, request, MAX_KERNEL_BYTES).unwrap();
    assert_eq!(asked, UsbTransferReply::Pending);
    assert_eq!(next(&mut urbs), None);
    assert!(usbfs.given().is_empty() && urbs.waits_for_room());

    // The guest stops the read and goes on with it, and nothing of it is lost.
    urbs.cancel(&usbfs, 0x81, true);
    assert_eq!(read(&mut urbs, &usbfs, 0x81, MIB), UsbTransferReply::Pending);
    room(2 * MIB);
    assert_eq!(next(&mut urbs), None);
    assert!(!urbs.waits_for_room());
    assert_eq!(usbfs.given(), [12, 768 * 1024]);
    usbfs.moves(0, &[1, 2, 3, 4], Some(0));
    assert_eq!(next(&mut urbs), Some((0, data(&[1, 2, 3, 4]))));
    usbfs.moves(0x81, &[2; 5], Some(0));
    assert!(next(&mut urbs) == Some((0x81, data(&[vec![1; 256 * 1024], vec![2; 5]].concat()))));

    // One that waits ends with its device, and is told of if its interface goes.
    room(0);
    read(&mut urbs, &usbfs, 0x81, 8);
    urbs.end_where(&usbfs, |_| true);
    assert_eq!(next(&mut urbs), Some((0x81, UsbTransferReply::Stall)));
    read(&mut urbs, &usbfs, 0x81, 8);
    usbfs.unplug();
    assert_eq!(next(&mut urbs), None);
    assert!(urbs.unplugged() && !urbs.waits_for_room());
}

#[test]
fn iso_packet_count_and_urb_box_packing_handle_boundaries() {
    assert_eq!(iso_packet_count(0, 192), 1);
    assert_eq!(iso_packet_count(192, 192), 1);
    assert_eq!(iso_packet_count(193, 192), 2);
    assert_eq!(iso_packet_count(500, 192), 3);
    assert_eq!(iso_packet_count(1024 * 512, 1024), MAX_ISO_PACKETS);

    // Odd packet count pads deallocation layout to `align_of::<Urb>()` cleanly.
    let (layout, offset) = UrbBox::layout(3).unwrap();
    assert_eq!(offset, size_of::<Urb>());
    assert!(layout.size().is_multiple_of(align_of::<Urb>()));
    let mut urb_box = UrbBox::new(
        Urb {
            kind: TYPE_ISO,
            endpoint: 0x83,
            status: 0,
            flags: USBDEVFS_URB_ISO_ASAP,
            buffer: std::ptr::null_mut(),
            buffer_length: 0,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 3,
            error_count: 0,
            signr: 0,
            usercontext: std::ptr::null_mut(),
        },
        3,
    );
    {
        let (urb, pkts) = urb_box.urb_and_packets_mut();
        assert_eq!(urb.kind, TYPE_ISO);
        assert_eq!(pkts.len(), 3);
        pkts[0].length = 192;
        pkts[1].length = 192;
        pkts[2].length = 64;
    }
    assert_eq!(urb_box.urb().number_of_packets, 3);
}

#[test]
fn isochronous_in_compacts_sparse_packets_and_maps_errors() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());

    // Sparse IN: 3 packets (192, 192, 64) with short data, silence, and a partial -EXDEV frame.
    assert_eq!(
        urbs.start(&usbfs, 0x83, Kind::Isochronous, 192, vec![0; 448], MAX_KERNEL_BYTES).unwrap(),
        UsbTransferReply::Pending
    );
    let (kind, flags, buf_len, pkts) = usbfs.inspect_iso(0x83);
    assert_eq!((kind, flags, buf_len), (TYPE_ISO, USBDEVFS_URB_ISO_ASAP, 448));
    assert_eq!(pkts.iter().map(|p| p.length).collect::<Vec<_>>(), vec![192, 192, 64]);

    usbfs.complete_iso(
        0x83,
        -libc::EXDEV,
        &[
            (b"abc".as_slice(), 3, 0),
            (b"".as_slice(), 0, -libc::EPROTO),
            (b"defgh".as_slice(), 5, -libc::EREMOTEIO),
        ],
        true,
    );
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, data(b"abcdefgh"))));
    assert_eq!(urbs.bytes(), 0);

    // Kernel returning an oversized per-packet actual_length is clamped to the packet's slot length.
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 4, vec![0; 8], MAX_KERNEL_BYTES).unwrap();
    usbfs.complete_iso(0x83, 0, &[(b"1234".as_slice(), 999, 0), (b"56".as_slice(), 2, 0)], false);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, data(b"123456"))));

    // Missed microframe (-EXDEV) on all packets yields empty Data (not a stream-halting Stall).
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 64, vec![0; 64], MAX_KERNEL_BYTES).unwrap();
    usbfs.complete_iso(0x83, -libc::EXDEV, &[(b"".as_slice(), 0, -libc::EXDEV)], false);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, data(&[]))));

    // Hard error on every packet maps to Stall.
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 64, vec![0; 128], MAX_KERNEL_BYTES).unwrap();
    usbfs.complete_iso(
        0x83,
        0,
        &[(b"".as_slice(), 0, -libc::EPROTO), (b"".as_slice(), 0, -libc::EILSEQ)],
        false,
    );
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, UsbTransferReply::Stall)));

    // Hard URB-level error maps to Stall.
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 64, vec![0; 64], MAX_KERNEL_BYTES).unwrap();
    usbfs.complete_iso(0x83, -libc::EPIPE, &[(b"".as_slice(), 0, -libc::EPIPE)], false);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, UsbTransferReply::Stall)));

    // Zero-length isochronous IN sends 1 zero-length packet and completes cleanly.
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 192, Vec::new(), MAX_KERNEL_BYTES).unwrap();
    let (_, _, buf_len, pkts) = usbfs.inspect_iso(0x83);
    assert_eq!((buf_len, pkts.len(), pkts[0].length), (0, 1, 0));
    usbfs.complete_iso(0x83, 0, &[(b"".as_slice(), 0, 0)], true);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, data(&[]))));
}

#[test]
fn isochronous_out_handles_multipiece_hcd_zero_actual_and_enomem_retry() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());

    // 130 packets of 16 bytes exceeds MAX_ISO_PACKETS (128), so it splits into 128 + 2 packets.
    let payload: Vec<u8> = (0..(130 * 16)).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        urbs.start(&usbfs, 0x04, Kind::Isochronous, 16, payload.clone(), MAX_KERNEL_BYTES).unwrap(),
        UsbTransferReply::Pending
    );
    let mut sent = Vec::new();
    let (_, _, len1, pkts1) = usbfs.inspect_iso(0x04);
    assert_eq!((len1 as usize, pkts1.len()), (MAX_ISO_PACKETS * 16, MAX_ISO_PACKETS));
    let ok128 = vec![(&[][..], 0u32, 0); MAX_ISO_PACKETS];
    // Simulate an HCD that leaves urb.actual_length = 0 on ISO OUT.
    sent.extend(usbfs.complete_iso(0x04, 0, &ok128, false));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);

    let (_, _, len2, pkts2) = usbfs.inspect_iso(0x04);
    assert_eq!((len2 as usize, pkts2.len()), (2 * 16, 2));
    sent.extend(usbfs.complete_iso(0x04, -libc::EXDEV, &[(&[], 16, 0), (&[], 0, -libc::EXDEV)], true));
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x04, data(&[]))));
    assert_eq!(sent, payload);

    // ENOMEM forces halving the ISO piece to a packet multiple.
    usbfs.0.borrow_mut().room = Some(400);
    urbs.start(&usbfs, 0x04, Kind::Isochronous, 192, vec![0xaa; 768], MAX_KERNEL_BYTES).unwrap();
    let (_, _, len, pkts) = usbfs.inspect_iso(0x04);
    assert_eq!((len, pkts.len()), (384, 2));
    usbfs.0.borrow_mut().room = None;
    usbfs.complete_iso(0x04, 0, &[(&[], 192, 0), (&[], 192, 0)], true);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    usbfs.complete_iso(0x04, 0, &[(&[], 192, 0), (&[], 192, 0)], true);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x04, data(&[]))));

    // Hard error on every OUT packet maps to Stall.
    urbs.start(&usbfs, 0x04, Kind::Isochronous, 64, vec![1; 64], MAX_KERNEL_BYTES).unwrap();
    usbfs.complete_iso(0x04, 0, &[(&[], 0, -libc::EPROTO)], false);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x04, UsbTransferReply::Stall)));
}

#[test]
fn isochronous_cancel_orphan_and_interface_switch_cleanup() {
    let (mut urbs, usbfs) = (Urbs::default(), FakeUsbfs::default());

    // Normal discard reaps and frees cleanly.
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 192, vec![0; 384], MAX_KERNEL_BYTES).unwrap();
    urbs.cancel(&usbfs, 0x83, false);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(urbs.bytes(), 0);

    // Orphaned ISO URB stays allocated until the kernel later returns it on reap.
    usbfs.0.borrow_mut().keeps_discarded = true;
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 192, vec![0; 384], MAX_KERNEL_BYTES).unwrap();
    urbs.cancel(&usbfs, 0x83, false);
    assert_eq!(urbs.bytes(), 384);
    usbfs.complete_iso(
        0x83,
        -libc::ENOENT,
        &[(b"".as_slice(), 0, -libc::ENOENT), (b"".as_slice(), 0, -libc::ENOENT)],
        false,
    );
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), None);
    assert_eq!(urbs.bytes(), 0);

    // SET_INTERFACE / release_all cancels in-flight ISO transfers via end_where.
    usbfs.0.borrow_mut().keeps_discarded = false;
    urbs.start(&usbfs, 0x83, Kind::Isochronous, 192, vec![0; 384], MAX_KERNEL_BYTES).unwrap();
    urbs.end_where(&usbfs, |ep| ep == 0x83);
    assert_eq!(urbs.next(&usbfs, MAX_KERNEL_BYTES), Some((0x83, UsbTransferReply::Stall)));
    assert_eq!(urbs.bytes(), 0);
}
