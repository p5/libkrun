// SPDX-License-Identifier: Apache-2.0
//! Single-queue block transport for the Nitro PCIe device ABI.

use std::io;
use std::mem::offset_of;
use std::os::fd::{OwnedFd, RawFd};

use vm_memory::{ByteValued, Bytes, VolatileSlice};

use super::driver::{Command, Driver};
use super::{Plan, invalid};

const BLOCK: u32 = 2;
const MAX_QUEUES: usize = 64;
const CONFIG_SIZE: usize = 256;
const VERSION_1: u64 = 1 << 32;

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

pub(super) struct Events {
    pub kick: RawFd,
    pub call: RawFd,
    pub info: RawFd,
}

pub(super) fn register(
    driver: &impl Driver,
    vm: &OwnedFd,
    features: u64,
    config: &[u8],
    events: Events,
) -> io::Result<u64> {
    if config.len() > CONFIG_SIZE || features & VERSION_1 == 0 {
        return Err(invalid("unsupported Nitro block configuration"));
    }
    let mut request = AddDevice {
        kind: BLOCK,
        queues: 1,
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
    request.features[..8].copy_from_slice(&features.to_le_bytes());
    driver.configure(vm, Command::AddDevice(&mut request))?;
    let uid = request.uid;
    let vector = request.vectors[0];
    driver.configure(
        vm,
        Command::SetKick(&mut Notification {
            uid,
            fd: events.kick,
            vector: vector.msix_entry,
            reserved: 0,
        }),
    )?;
    driver.configure(
        vm,
        Command::SetCall(&mut Notification {
            uid,
            fd: events.call,
            vector: vector.doorbell,
            reserved: 0,
        }),
    )?;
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

fn find_device(page: VolatileSlice<'_>, uid: u64) -> io::Result<Option<DeviceRecord>> {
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
        if entry.kind != DEVICE_ENTRY || entry.uid != uid {
            continue;
        }
        let offset = entry.offset as usize;
        let len = entry.size as usize;
        if len < size_of::<DeviceRecord>()
            || offset < end
            || offset > page.len()
            || len > page.len() - offset
        {
            return Err(invalid("invalid device mirror range"));
        }
        return page
            .read_obj(offset)
            .map(Some)
            .map_err(|_| invalid("invalid device mirror"));
    }
    Ok(None)
}

pub(super) fn ready(
    page: VolatileSlice<'_>,
    uid: u64,
    offered: u64,
    max_size: u16,
    plan: &Plan,
) -> io::Result<Option<Ready>> {
    let Some(record) = find_device(page, uid)? else {
        return Ok(None);
    };
    let status = record.status;
    if status & NEEDS_RESET_OR_FAILED != 0 {
        return Err(invalid("block device failed or needs reset"));
    }
    if status & DRIVER_OK == 0 {
        return Ok(None);
    }
    let features = record.driver_features;
    let queue = record.queues[0];
    if status & READY_STATUS != READY_STATUS
        || features & !offered != 0
        || features & VERSION_1 == 0
        || record.driver_features_ext != [0; 56]
        || record.queue_count != 1
        || queue.enabled != 1
    {
        return Err(invalid("invalid block negotiation"));
    }
    let size = queue.size;
    if !size.is_power_of_two() || size > max_size {
        return Err(invalid("invalid queue size"));
    }
    let n = u64::from(size);
    let ring = |start: u64, align: u64, len: u64| {
        if !start.is_multiple_of(align)
            || !plan.regions.iter().any(|r| {
                start >= r.base as u64
                    && start
                        .checked_add(len)
                        .is_some_and(|end| end <= (r.base + r.len) as u64)
            })
        {
            return Err(invalid("queue outside guest RAM or misaligned"));
        }
        Ok(start)
    };
    Ok(Some(Ready {
        reset: record.reset,
        features,
        size,
        desc: ring(queue.desc, 16, 16 * n)?,
        avail: ring(queue.avail, 2, 6 + 2 * n)?,
        used: ring(queue.used, 4, 6 + 8 * n)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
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
            find_device(page.as_mut_slice().into(), 1)
                .unwrap()
                .is_none()
        );
        let record = find_device(page.as_mut_slice().into(), 42)
            .unwrap()
            .unwrap();
        assert_eq!(record.reset, 7);
        page[68..72].copy_from_slice(&64u32.to_le_bytes());
        assert!(find_device(page.as_mut_slice().into(), 42).is_err());
    }

    #[test]
    fn decodes_single_queue_and_rejects_invalid_records() {
        let plan = Plan::new(2, 3072, &fixture()).unwrap();
        let parse = |page: &mut [u8]| ready(page.into(), 42, VERSION_1, 256, &plan);
        let mut page = vec![0u8; 4096];
        page[..4].copy_from_slice(b"NICS");
        page[8] = 1;
        page[16] = 2;
        page[20..24].copy_from_slice(&256u32.to_le_bytes());
        page[24..32].copy_from_slice(&2344u64.to_le_bytes());
        page[32] = 42;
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
        let q = parse(&mut page).unwrap().unwrap();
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
