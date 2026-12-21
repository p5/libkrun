// SPDX-License-Identifier: Apache-2.0
//! Virtio transport for the Nitro PCIe device ABI.

use std::io;
use std::mem::offset_of;
use std::os::fd::{OwnedFd, RawFd};
use std::ptr;

use vm_memory::{ByteValued, Bytes, VolatileSlice};

use super::driver::{Command, Driver, Mapping};
use super::{Plan, invalid};

const MAX_QUEUES: usize = 64;
const CONFIG_SIZE: usize = 256;
const VERSION_1: u64 = 1 << 32;
const IOMMU_PLATFORM: u64 = 1 << 33;
const VIRTIO_F_DMB: u64 = 1 << 42;
const VIRTIO_SHMEM_ID_DMB: u8 = 2;

#[repr(C)]
struct SharedRegion {
    id: u8,
    reserved: [u8; 7],
    addr: u64,
    size: u64,
}

const _: () = assert!(size_of::<SharedRegion>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Vector {
    msix_vector: u16,
    notify_index: u16,
    pub(super) msix_entry: u16,
    pub(super) doorbell: u16,
}

#[repr(C)]
pub(super) struct AddDevice {
    pub(super) kind: u32,
    pub(super) queues: u32,
    config_len: u32,
    pub(super) info_vector: u16,
    reserved: u16,
    pub(super) features: [u8; 64],
    config: [u8; CONFIG_SIZE],
    region_count: u32,
    padding: u32,
    regions: u64,
    pub(super) uid: u64,
    pub(super) vectors: [Vector; MAX_QUEUES],
}

const _: () = assert!(size_of::<AddDevice>() == 872);

#[cfg(test)]
impl AddDevice {
    pub(super) fn check_buffer(&self, confidential: bool) -> Option<(u64, u64)> {
        assert_eq!(self.features[4] & 2 != 0, confidential);
        assert_eq!(self.region_count, u32::from(confidential));
        assert_eq!(self.regions != 0, confidential);
        if confidential {
            // The fake driver inspects the record during the synchronous ioctl.
            let region = unsafe { &*(self.regions as *const SharedRegion) };
            assert_eq!(region.id, 2);
            assert_eq!(region.reserved, [0; 7]);
            Some((region.addr, region.size))
        } else {
            None
        }
    }
}

#[repr(C)]
pub(super) struct Notification {
    pub(super) uid: u64,
    fd: RawFd,
    pub(super) vector: u16,
    reserved: u16,
}

#[repr(C)]
pub(super) struct InfoEvent {
    fd: RawFd,
    pub(super) vector: u16,
    reserved: u16,
}

const _: () = {
    assert!(size_of::<Notification>() == 16);
    assert!(size_of::<InfoEvent>() == 8);
    assert!(size_of::<Vector>() == 8);
    assert!(offset_of!(AddDevice, uid) == 352);
    assert!(offset_of!(AddDevice, vectors) == 360);
};

pub(super) struct Events<'a> {
    pub queues: &'a [(RawFd, RawFd)],
    pub info: RawFd,
}

pub(super) fn register(
    driver: &impl Driver,
    vm: &OwnedFd,
    kind: u32,
    features: u64,
    config: &[u8],
    events: Events<'_>,
    buffer: Option<&Mapping>,
) -> io::Result<u64> {
    if !(1..=MAX_QUEUES).contains(&events.queues.len())
        || config.len() > CONFIG_SIZE
        || features & VERSION_1 == 0
    {
        return Err(invalid("unsupported Nitro device configuration"));
    }
    let mut request = AddDevice {
        kind,
        queues: events.queues.len() as u32,
        config_len: config.len() as u32,
        info_vector: 0,
        reserved: 0,
        features: [0; 64],
        config: [0; CONFIG_SIZE],
        region_count: 0,
        padding: 0,
        regions: 0,
        uid: 0,
        vectors: [Vector::default(); MAX_QUEUES],
    };
    request.config[..config.len()].copy_from_slice(config);
    // The kernel copies the pointed-to record synchronously in NE_ADD_DEVICE.
    let shared = buffer.map(|mapping| SharedRegion {
        id: VIRTIO_SHMEM_ID_DMB,
        reserved: [0; 7],
        addr: mapping.addr as u64,
        size: mapping.len as u64,
    });
    let mut offered = features;
    if let Some(region) = &shared {
        request.region_count = 1;
        request.regions = ptr::from_ref(region) as u64;
        offered |= IOMMU_PLATFORM;
    }
    request.features[..8].copy_from_slice(&offered.to_le_bytes());
    driver.configure(vm, Command::AddDevice(&mut request))?;
    let uid = request.uid;
    for (&(kick, call), vector) in events.queues.iter().zip(request.vectors) {
        driver.configure(
            vm,
            Command::SetKick(&mut Notification {
                uid,
                fd: kick,
                vector: vector.msix_entry,
                reserved: 0,
            }),
        )?;
        driver.configure(
            vm,
            Command::SetCall(&mut Notification {
                uid,
                fd: call,
                vector: vector.doorbell,
                reserved: 0,
            }),
        )?;
    }
    driver.configure(
        vm,
        Command::SetInfoEvent(&mut InfoEvent {
            fd: events.info,
            vector: request.info_vector,
            reserved: 0,
        }),
    )?;
    Ok(uid)
}

#[derive(Debug, PartialEq)]
pub(super) struct Ready {
    pub reset: u64,
    pub features: u64,
    pub queues: Vec<QueueLayout>,
}

#[derive(Debug, PartialEq)]
pub(super) struct QueueLayout {
    pub size: u16,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
}

const DEVICE_ENTRY: u16 = 2;
const DRIVER_OK: u8 = 4;
const READY_STATUS: u8 = 1 | 2 | DRIVER_OK | 8;
const NEEDS_RESET_OR_FAILED: u8 = 0xc0;

#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    magic: [u8; 4],
    version: u32,
    entries: u32,
    crc: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DirectoryEntry {
    kind: u16,
    flags: u16,
    offset: u32,
    size: u64,
    uid: u64,
    reserved: [u8; 24],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct QueueMirror {
    size: u16,
    msix_vector: u16,
    enabled: u16,
    notify_offset: u16,
    desc: u64,
    avail: u64,
    used: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceRecord {
    reset: u64,
    generation: u32,
    reserved: [u8; 116],
    feature_registers: [u32; 4],
    msix_config: u16,
    queue_count: u16,
    status: u8,
    config_generation: u8,
    queue_select: u16,
    queues: [QueueMirror; MAX_QUEUES],
    device_features: u64,
    driver_features: u64,
    device_type: u16,
    padding: [u8; 6],
    uid: u64,
    device_features_ext: [u8; 56],
    driver_features_ext: [u8; 56],
}

// These fixed-layout integer records have no implicit padding and accept every bit pattern.
unsafe impl ByteValued for Header {}
unsafe impl ByteValued for DirectoryEntry {}
unsafe impl ByteValued for DeviceRecord {}

const _: () = {
    assert!(size_of::<Header>() == 16);
    assert!(size_of::<DirectoryEntry>() == 48);
    assert!(offset_of!(DirectoryEntry, uid) == 16);
    assert!(size_of::<QueueMirror>() == 32);
    assert!(offset_of!(DeviceRecord, feature_registers) == 128);
    assert!(offset_of!(DeviceRecord, queues) == 152);
    assert!(offset_of!(DeviceRecord, driver_features) == 2208);
    assert!(size_of::<DeviceRecord>() == 2344);
};

fn find_entry(
    page: VolatileSlice<'_>,
    kind: u16,
    uid: Option<u64>,
) -> io::Result<Option<VolatileSlice<'_>>> {
    let Ok(header) = page.read_obj::<Header>(0) else {
        return Ok(None);
    };
    if header.magic != *b"NICS" {
        return Ok(None);
    }
    let start = size_of::<Header>();
    let stride = size_of::<DirectoryEntry>();
    let end = start + header.entries as usize * stride;
    if end > page.len() {
        return Err(invalid("invalid Nitro directory size"));
    }
    for pos in (start..end).step_by(stride) {
        let entry = page
            .read_obj::<DirectoryEntry>(pos)
            .map_err(|_| invalid("invalid Nitro directory entry"))?;
        if entry.kind != kind || uid.is_some_and(|id| entry.uid != id) {
            continue;
        }
        let offset = entry.offset as usize;
        let len = entry.size as usize;
        if offset < end || offset > page.len() || len > page.len() - offset {
            return Err(invalid("invalid Nitro directory range"));
        }
        return page
            .subslice(offset, len)
            .map(Some)
            .map_err(|_| invalid("invalid Nitro directory range"));
    }
    Ok(None)
}

pub(super) fn write_console(
    page: VolatileSlice<'_>,
    cursor: &mut u32,
    output: &mut impl io::Write,
) -> io::Result<()> {
    const SERIAL: u16 = 1;
    let Some(ring) = find_entry(page, SERIAL, None)? else {
        return Ok(());
    };
    let [end, capacity]: [u32; 2] = ring
        .read_obj(0)
        .map_err(|_| invalid("missing serial ring header"))?;
    if capacity == 0 || capacity as usize > ring.len() - 8 {
        return Err(invalid("invalid serial ring capacity"));
    }
    // The producer may have lapped us since the last poll.
    let mut remaining = end.wrapping_sub(*cursor).min(capacity);
    *cursor = end.wrapping_sub(remaining);
    let mut bytes = [0; 4096];
    while remaining > 0 {
        let pos = *cursor % capacity;
        let len = (remaining.min(capacity - pos) as usize).min(bytes.len());
        ring.read_slice(&mut bytes[..len], 8 + pos as usize)
            .map_err(|_| invalid("invalid serial ring"))?;
        let written = match output.write(&bytes[..len]) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                break;
            }
            result => result?,
        };
        *cursor = cursor.wrapping_add(written as u32);
        remaining -= written as u32;
        if written < len {
            break;
        }
    }
    Ok(())
}

pub(super) fn ready(
    page: VolatileSlice<'_>,
    uid: u64,
    offered: u64,
    sizes: &[u16],
    plan: &Plan,
    buffer_len: Option<usize>,
) -> io::Result<Option<Ready>> {
    let Some(entry) = find_entry(page, DEVICE_ENTRY, Some(uid))? else {
        return Ok(None);
    };
    let record: DeviceRecord = entry
        .read_obj(0)
        .map_err(|_| invalid("invalid device mirror"))?;
    let status = record.status;
    if status & NEEDS_RESET_OR_FAILED != 0 {
        return Err(invalid("device failed or needs reset"));
    }
    if status & DRIVER_OK == 0 {
        return Ok(None);
    }
    let mut features = record.driver_features;
    if buffer_len.is_some() {
        // IOMMU_PLATFORM alone does not tell us that the guest uses buffer offsets.
        // The Nitro guest driver enables those only after negotiating VIRTIO_F_DMB.
        let required = IOMMU_PLATFORM | VIRTIO_F_DMB;
        if features & required != required {
            return Err(invalid(
                "confidential device requires VIRTIO_F_IOMMU_PLATFORM and VIRTIO_F_DMB",
            ));
        }
        features &= !required;
    }
    if status & READY_STATUS != READY_STATUS
        || features & !offered != 0
        || features & VERSION_1 == 0
        || record.driver_features_ext != [0; 56]
        || usize::from(record.queue_count) != sizes.len()
        || sizes.is_empty()
        || sizes.len() > MAX_QUEUES
    {
        return Err(invalid("invalid virtio negotiation"));
    }
    let queues = record
        .queues
        .iter()
        .zip(sizes)
        .map(|(queue, &max_size)| {
            let size = queue.size;
            if queue.enabled != 1 || !size.is_power_of_two() || size > max_size {
                return Err(invalid("invalid queue size"));
            }
            let n = u64::from(size);
            let ring = |start: u64, align: u64, len: u64| {
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| invalid("queue address overflow"))?;
                let in_bounds = match buffer_len {
                    Some(size) => end <= size as u64,
                    None => plan
                        .regions
                        .iter()
                        .any(|r| start >= r.base as u64 && end <= (r.base + r.len) as u64),
                };
                if !start.is_multiple_of(align) || !in_bounds {
                    return Err(invalid("queue outside device DMA memory or misaligned"));
                }
                Ok(start)
            };
            Ok(QueueLayout {
                size,
                desc: ring(queue.desc, 16, 16 * n)?,
                avail: ring(queue.avail, 2, 6 + 2 * n)?,
                used: ring(queue.used, 4, 6 + 8 * n)?,
            })
        })
        .collect::<io::Result<_>>()?;
    Ok(Some(Ready {
        reset: record.reset,
        features,
        queues,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::{MIB, Mode, fixture};
    use super::*;
    #[test]
    fn selects_only_the_requested_device() {
        let mut page = [0u8; 4096];
        page[..4].copy_from_slice(b"NICS");
        page[8] = 2;
        page[16] = DEVICE_ENTRY as u8;
        page[64] = DEVICE_ENTRY as u8;
        page[68..72].copy_from_slice(&256u32.to_le_bytes());
        page[72..80].copy_from_slice(&2344u64.to_le_bytes());
        page[80] = 42;
        page[256] = 7;
        assert!(
            find_entry(page.as_mut_slice().into(), DEVICE_ENTRY, Some(1))
                .unwrap()
                .is_none()
        );
        let record = find_entry(page.as_mut_slice().into(), DEVICE_ENTRY, Some(42))
            .unwrap()
            .unwrap();
        assert_eq!(record.read_obj::<DeviceRecord>(0).unwrap().reset, 7);
        page[68..72].copy_from_slice(&64u32.to_le_bytes());
        assert!(find_entry(page.as_mut_slice().into(), DEVICE_ENTRY, Some(42)).is_err());
    }

    #[test]
    fn console_handles_overrun_partial_output_and_counter_wrap() {
        let mut page = vec![0; 76];
        page[..4].copy_from_slice(b"NICS");
        page[8] = 1;
        page[16] = 1;
        page[20] = 64;
        page[24] = 12;
        page[64] = 6;
        page[68] = 4;
        page[72..].copy_from_slice(b"efcd");
        let mut cursor = 0;
        let mut out = [0; 2];
        write_console(
            page.as_mut_slice().into(),
            &mut cursor,
            &mut out.as_mut_slice(),
        )
        .unwrap();
        assert_eq!(&out, b"cd");
        assert_eq!(cursor, 4);
        let mut output = Vec::new();
        write_console(page.as_mut_slice().into(), &mut cursor, &mut output).unwrap();
        assert_eq!(output, b"ef");
        cursor = u32::MAX;
        page[64] = 1;
        write_console(page.as_mut_slice().into(), &mut cursor, &mut output).unwrap();
        assert_eq!(output, b"efde");
        for bad in [0, 5] {
            page[68] = bad;
            assert!(write_console(page.as_mut_slice().into(), &mut cursor, &mut output).is_err());
        }
    }

    fn block_mirror() -> Vec<u8> {
        let mut page = vec![0u8; 4096];
        page[..4].copy_from_slice(b"NICS");
        page[8] = 1;
        page[16] = 2;
        page[20..24].copy_from_slice(&256u32.to_le_bytes());
        page[24..32].copy_from_slice(&2344u64.to_le_bytes());
        page[32] = 42;
        page
    }

    #[test]
    fn confidential_queue_requires_buffer_dma_and_fits_one_buffer() {
        let plan = Plan::for_ram(1, 64, 0, Mode::Confidential).unwrap();
        let parse =
            |page: &mut [u8]| ready(page.into(), 42, VERSION_1, &[256], &plan, Some(2 * MIB));
        let mut page = block_mirror();
        let m = 384;
        for (field, value) in [(18, 1), (20, 15), (24, 8), (28, 1)] {
            page[m + field] = value;
        }
        for (field, addr) in [(32, 4096u64), (40, 8192), (48, 12288)] {
            page[m + field..m + field + 8].copy_from_slice(&addr.to_le_bytes());
        }
        let flags = 256 + offset_of!(DeviceRecord, driver_features);
        for bits in [0, IOMMU_PLATFORM, VIRTIO_F_DMB] {
            page[flags..flags + 8].copy_from_slice(&(VERSION_1 | bits).to_le_bytes());
            assert!(parse(&mut page).is_err());
        }
        let negotiated = VERSION_1 | IOMMU_PLATFORM | VIRTIO_F_DMB;
        page[flags..flags + 8].copy_from_slice(&negotiated.to_le_bytes());
        assert_eq!(parse(&mut page).unwrap().unwrap().features, VERSION_1);
        let direct = Plan::new(1, 64, &fixture()).unwrap();
        assert!(
            ready(
                page.as_mut_slice().into(),
                42,
                VERSION_1,
                &[256],
                &direct,
                None
            )
            .is_err()
        );
        for field in [32, 40, 48] {
            let mut bad = page.clone();
            bad[m + field..m + field + 8].copy_from_slice(&(2 * MIB as u64 - 16).to_le_bytes());
            assert!(parse(&mut bad).is_err());
        }
    }

    #[test]
    fn validates_every_queue_against_its_own_limit() {
        let plan = Plan::new(1, 64, &fixture()).unwrap();
        let mut page = block_mirror();
        let parse = |page: &mut [u8]| ready(page.into(), 42, VERSION_1, &[8, 16, 32], &plan, None);
        page[384 + 18] = 3;
        page[384 + 20] = 15;
        page[384 + 2084] = 1;
        for i in 0..3 {
            let pos = 384 + 24 + i * 32;
            page[pos] = 8 << i;
            page[pos + 4] = 1;
            for (field, offset) in [(8, 0), (16, 1024), (24, 2048)] {
                let addr = (plan.regions[0].base + i * 4096 + offset) as u64;
                page[pos + field..pos + field + 8].copy_from_slice(&addr.to_le_bytes());
            }
        }
        let result = parse(&mut page).unwrap().unwrap();
        assert_eq!(result.queues[2].size, 32);
        for (offset, value) in [(18, 2), (56, 32), (92, 0), (96, 1)] {
            let mut bad = page.clone();
            bad[384 + offset] = value;
            assert!(parse(&mut bad).is_err());
        }
    }

    #[test]
    fn decodes_single_queue_and_rejects_invalid_records() {
        let plan = Plan::new(2, 3072, &fixture()).unwrap();
        let parse = |page: &mut [u8]| ready(page.into(), 42, VERSION_1, &[256], &plan, None);
        let mut page = block_mirror();
        assert_eq!(parse(&mut page).unwrap(), None);
        let m = 384;
        for (field, value) in [(18, 1), (20, 15), (24, 8), (28, 1), (2084, 1)] {
            page[m + field] = value;
        }
        let low = plan.regions[0].base as u64;
        let high = plan.regions[1].base as u64;
        for (field, addr) in [(32, low + 4096), (40, low + 8192), (48, high)] {
            page[m + field..m + field + 8].copy_from_slice(&addr.to_le_bytes());
        }
        let q = &parse(&mut page).unwrap().unwrap().queues[0];
        assert_eq!(
            (q.size, q.desc, q.avail, q.used),
            (8, low + 4096, low + 8192, high)
        );
        let mut extended = page.clone();
        extended[m + 2160] = 1;
        assert!(parse(&mut extended).is_err());
        for index in [11, 23, 31, m + 18, m + 20, m + 24, m + 28, m + 32, m + 2080] {
            let mut bad = page.clone();
            bad[index] = 255;
            assert!(parse(&mut bad).is_err(), "{index}");
        }
        #[cfg(target_arch = "aarch64")]
        for address in [0u64, 0x3fff_fff0, 0x1_0000_0000] {
            page[m + 32..m + 40].copy_from_slice(&address.to_le_bytes());
            assert!(parse(&mut page).is_err());
        }
        for address in [0x8000_0000u64, 0x7fff_fff0, u64::MAX - 15] {
            page[m + 32..m + 40].copy_from_slice(&address.to_le_bytes());
            assert!(parse(&mut page).is_err());
        }
        for len in 0..page.len() {
            let _ = parse(&mut page[..len]);
        }
    }
}
