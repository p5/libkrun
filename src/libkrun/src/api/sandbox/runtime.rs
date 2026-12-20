// SPDX-License-Identifier: Apache-2.0

use std::io::{self, Error};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};

use devices::virtio::{DeviceQueue, InterruptTransport, Queue, VirtioDevice};
use utils::eventfd::{EFD_NONBLOCK, EventFd};
use vm_memory::{GuestAddress, GuestMemoryMmap, GuestRegionMmap, mmap::MmapRegion};

use super::{
    Plan,
    config::{Backend, Sandbox},
    driver::{Dma, Driver, Linux, Machine, Mapping},
    events::{self, Workspace},
    invalid,
    transport::{self, Events, Ready},
};

impl Sandbox {
    pub(crate) fn run(self) -> io::Result<i32> {
        self.run_with_driver(&Linux::open("/dev/nitro_enclaves")?)
    }

    pub(super) fn run_with_driver(self, driver: &impl Driver) -> io::Result<i32> {
        let mut machine = Machine::prepare(driver, &self.plan, &self.image)?;
        drop(self.image);
        machine.allocate_buffers(
            driver,
            self.devices.entries.iter().map(|entry| entry.dmb_size_mib),
        )?;
        let devices = self
            .devices
            .entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| {
                Attached::attach(
                    match entry.device {
                        Backend::Block(block) => Arc::new(Mutex::new(block.into_block()?)),
                        #[cfg(feature = "net")]
                        Backend::Net(net) => net.inner,
                    },
                    &machine,
                    &self.plan,
                    driver,
                    index,
                )
            })
            .collect::<io::Result<Vec<_>>>()?;
        machine.start(driver)?;
        if let Err(error) = events::run(&machine, &self.plan, devices, self.devices.timeouts) {
            log::error!("Nitro Sandbox event loop failed: {error}");
            return Ok(1);
        }
        Ok(0)
    }
}

struct Attached<'a> {
    backend: Arc<Mutex<dyn VirtioDevice>>,
    sizes: Vec<u16>,
    features: u64,
    dma: Dma<'a>,
    plan: &'a Plan,
    kicks: Vec<Arc<EventFd>>,
    calls: Vec<Arc<EventFd>>,
    info: EventFd,
    uid: u64,
}

impl<'a> Attached<'a> {
    fn attach(
        backend: Arc<Mutex<dyn VirtioDevice>>,
        machine: &'a Machine,
        plan: &'a Plan,
        driver: &impl Driver,
        index: usize,
    ) -> io::Result<Self> {
        let device = backend.lock().unwrap();
        let sizes: Vec<_> = device.queue_config().iter().map(|q| q.size).collect();
        let features = device.avail_features();
        let eventfds = || {
            sizes
                .iter()
                .map(|_| EventFd::new(EFD_NONBLOCK).map(Arc::new))
                .collect::<io::Result<Vec<_>>>()
        };
        let kicks = eventfds()?;
        let calls = eventfds()?;
        let info = EventFd::new(EFD_NONBLOCK)?;
        let mut bytes = vec![0; device.config_len().unwrap_or_default() as usize];
        device.read_config(0, &mut bytes);
        let queues: Vec<_> = kicks
            .iter()
            .zip(&calls)
            .map(|(kick, call)| (kick.as_raw_fd(), call.as_raw_fd()))
            .collect();
        let events = Events {
            queues: &queues,
            info: info.as_raw_fd(),
        };
        let dma = machine.dma(index);
        let uid = transport::register(
            driver,
            &machine.vm,
            device.device_type(),
            features,
            &bytes,
            events,
            dma.buffer(),
        )?;
        drop(device);
        Ok(Self {
            backend,
            sizes,
            features,
            dma,
            plan,
            kicks,
            calls,
            info,
            uid,
        })
    }
}

impl Workspace for Attached<'_> {
    fn event(&self) -> RawFd {
        self.info.as_raw_fd()
    }
    fn buffer_len(&self) -> Option<usize> {
        self.dma.buffer().map(|buffer| buffer.len)
    }
    fn drain(&self) -> io::Result<()> {
        self.info.read().map(|_| ())
    }
    fn negotiation(&self) -> (u64, u64, &[u16]) {
        (self.uid, self.features, &self.sizes)
    }
    fn activate(&mut self, ready: &Ready) -> io::Result<()> {
        let mut regions = Vec::new();
        let mut map = |ram: &Mapping, base| -> io::Result<()> {
            // build_raw borrows the driver's mapping. Attached::drop must stop all
            // consumers before Machine can unmap it.
            let mapping = unsafe {
                MmapRegion::build_raw(
                    ram.addr,
                    ram.len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                )
            }
            .map_err(|e| Error::other(format!("guest mapping: {e:?}")))?;
            regions.push(
                GuestRegionMmap::new(mapping, GuestAddress(base))
                    .ok_or_else(|| invalid("invalid RAM region"))?,
            );
            Ok(())
        };
        match self.dma {
            Dma::Direct(ram) => {
                for (mapping, layout) in ram.iter().zip(&self.plan.regions) {
                    map(mapping, layout.base as u64)?;
                }
            }
            Dma::Buffer(buffer) => map(buffer, 0)?,
        }
        let memory = GuestMemoryMmap::from_regions(regions)
            .map_err(|e| Error::other(format!("guest memory: {e:?}")))?;
        let mut queues = Vec::with_capacity(self.sizes.len());
        for ((layout, &size), kick) in ready.queues.iter().zip(&self.sizes).zip(&self.kicks) {
            let mut q = Queue::new(size);
            q.size = layout.size;
            q.ready = true;
            q.desc_table = GuestAddress(layout.desc);
            q.avail_ring = GuestAddress(layout.avail);
            q.used_ring = GuestAddress(layout.used);
            if !q.is_valid(&memory) {
                return Err(invalid("invalid virtqueue"));
            }
            const EVENT_IDX: u64 = 1 << 29;
            q.set_event_idx(ready.features & EVENT_IDX != 0);
            queues.push(DeviceQueue::new(q, kick.clone()));
        }
        let mut device = self.backend.lock().unwrap();
        device.set_acked_features(ready.features);
        let interrupt = InterruptTransport::queue_events(self.calls.clone());
        device
            .activate(memory, interrupt, queues)
            .map_err(|e| Error::other(format!("device activation: {e:?}")))?;
        for kick in &self.kicks {
            kick.write(1)?;
        }
        Ok(())
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Mode, driver::tests::Recorder, fixture};
    use super::*;
    use crate::api::{BlockDevice, DiskFormat, SyncMode};
    use std::fs::File;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;

    use std::slice;

    const READ: u32 = 0;
    const WRITE: u32 = 1;
    const FLUSH: u32 = 4;

    // Publish the entire batch before activation so the test can inspect RAM after the worker joins.
    fn request(file: &File, op: u32, read_only: bool, mode: Mode) {
        let driver = Recorder::new(mode);
        let image = fixture();
        let plan = Plan::for_ram(2, 2, image.len(), mode).unwrap();
        let mut machine = Machine::prepare(&driver, &plan, &image).unwrap();
        machine.allocate_buffers(&driver, [None]).unwrap();
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let mut device = BlockDevice::new("data", &path, DiskFormat::Raw).unwrap();
        device.set_sync_mode(SyncMode::Full);
        device.set_read_only(read_only);
        device.set_parallel_reads(op == READ);
        device.set_read_pool_size(2);
        let block = Arc::new(Mutex::new(device.into_block().unwrap()));
        assert_eq!(block.lock().unwrap().is_read_only(), read_only);
        let mut disk = Attached::attach(block, &machine, &plan, &driver, 0).unwrap();
        let (ram, base) = match machine.dma(0) {
            Dma::Direct(regions) => (&regions[0], plan.regions[0].base as u64),
            Dma::Buffer(buffer) => (buffer, 0),
        };
        let queue = Ready {
            reset: 0,
            features: (1 << 32) | (1 << 9) | (u64::from(read_only) << 5),
            queues: vec![transport::QueueLayout {
                size: 8,
                desc: base + 4096,
                avail: base + 8192,
                used: base + 12288,
            }],
        };
        {
            // The worker has no access to this writable mapping until activation.
            let mem = unsafe { slice::from_raw_parts_mut(ram.addr, ram.len) };
            let mut descriptor = |index: usize, addr: u64, len: u32, flags: u16, next: u16| {
                let pos = 4096 + 16 * index;
                mem[pos..pos + 8].copy_from_slice(&(base + addr).to_le_bytes());
                mem[pos + 8..pos + 12].copy_from_slice(&len.to_le_bytes());
                mem[pos + 12..pos + 14].copy_from_slice(&flags.to_le_bytes());
                mem[pos + 14..pos + 16].copy_from_slice(&next.to_le_bytes());
            };
            descriptor(0, 16384, 16, 1, 1);
            descriptor(1, 20480, 512, if op == READ { 3 } else { 1 }, 2);
            descriptor(2, 24576, 1, 2, 0);
            if op == WRITE {
                descriptor(3, 28672, 16, 1, 4);
                descriptor(4, 32768, 1, 2, 0);
            }
            mem[16384..16388].copy_from_slice(&op.to_le_bytes());
            mem[24576] = 255;
            mem[8194] = 1;
            if op == WRITE {
                mem[20480..20992].fill(if read_only { 0xff } else { 0x5a });
                mem[28672..28676].copy_from_slice(&FLUSH.to_le_bytes());
                mem[32768] = 255;
                mem[8198] = 3;
                mem[8194] = 2;
            }
        }
        disk.activate(&queue).unwrap();
        let mut fd = libc::pollfd {
            fd: disk.calls[0].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let expected = if op == WRITE { 2 } else { 1 };
        let mut completed = 0;
        while completed < expected {
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
            completed += disk.calls[0].read().unwrap();
        }
        assert_eq!(completed, expected);
        drop(disk);
        let mem = unsafe { slice::from_raw_parts(ram.addr, ram.len) };
        assert_eq!(mem[24576], u8::from(op == WRITE && read_only));
        if op == WRITE {
            assert_eq!(mem[32768], 0);
        } else {
            assert_eq!(&mem[20480..20992], &[0x5a; 512]);
        }
    }

    #[cfg(feature = "net")]
    #[test]
    fn network_uses_distinct_rx_and_tx_vectors() {
        use crate::api::{NetDevice, NetFlags};
        use std::os::unix::net::UnixDatagram;
        use std::time::Duration;
        for mode in [Mode::Direct, Mode::Confidential] {
            let driver = Recorder::new(mode);
            let image = fixture();
            let plan = Plan::for_ram(1, 2, image.len(), mode).unwrap();
            let mut machine = Machine::prepare(&driver, &plan, &image).unwrap();
            machine.allocate_buffers(&driver, [Some(2)]).unwrap();
            let (fd, peer) = UnixDatagram::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let net = NetDevice::new_unixgram_fd(
                "net",
                fd.into(),
                [2, 0, 0, 0, 0, 1],
                0,
                NetFlags::empty(),
            )
            .unwrap();
            let mut device = Attached::attach(net.inner, &machine, &plan, &driver, 0).unwrap();
            let (ram, base) = match device.dma {
                Dma::Direct(regions) => (&regions[0], plan.regions[0].base as u64),
                Dma::Buffer(buffer) => (buffer, 0),
            };
            // Publish both queues before the worker obtains access to the mapping.
            let mem = unsafe { slice::from_raw_parts_mut(ram.addr, ram.len) };
            let queues = (0..2)
                .map(|i| {
                    let off = 4096 + i * 4096;
                    let addr = base + off as u64;
                    mem[off..off + 8].copy_from_slice(&(addr + 1024).to_le_bytes());
                    mem[off + 8] = 76;
                    mem[off + 12] = if i == 0 { 2 } else { 0 };
                    mem[off + 258] = 1;
                    transport::QueueLayout {
                        size: 8,
                        desc: addr,
                        avail: addr + 256,
                        used: addr + 512,
                    }
                })
                .collect();
            mem[8192 + 1036..8192 + 1100].fill(0x55);
            device
                .activate(&Ready {
                    reset: 0,
                    features: 1 << 32,
                    queues,
                })
                .unwrap();
            let mut packet = [0; 64];
            assert_eq!(peer.recv(&mut packet).unwrap(), 64);
            assert_eq!(packet, [0x55; 64]);
            peer.send(&[0xaa; 64]).unwrap();
            for call in &device.calls {
                let mut fd = libc::pollfd {
                    fd: call.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
                assert_eq!(call.read().unwrap(), 1);
            }
            drop(device);
            let mem = unsafe { slice::from_raw_parts(ram.addr, ram.len) };
            assert_eq!(&mem[4096 + 1036..4096 + 1100], &[0xaa; 64]);
        }
    }

    #[test]
    fn routes_independent_disks_by_uid_and_waits_for_both() {
        use std::cell::RefCell;
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        struct Probe<'a> {
            uid: u64,
            seen: &'a RefCell<Vec<(u64, u64)>>,
            exit: &'a UnixStream,
        }

        impl Workspace for Probe<'_> {
            fn event(&self) -> RawFd {
                -1
            }
            fn negotiation(&self) -> (u64, u64, &[u16]) {
                (self.uid, 1 << 32, &[8])
            }
            fn activate(&mut self, queue: &Ready) -> io::Result<()> {
                let mut seen = self.seen.borrow_mut();
                seen.push((self.uid, queue.queues[0].desc));
                if seen.len() == 2 {
                    self.exit.shutdown(Shutdown::Both)?;
                }
                Ok(())
            }
            fn drain(&self) -> io::Result<()> {
                unreachable!()
            }
        }

        let driver = Recorder::default();
        let image = fixture();
        let plan = Plan::new(1, 2, &image).unwrap();
        let mut machine = Machine::prepare(&driver, &plan, &image).unwrap();
        let (vm, exit) = UnixStream::pair().unwrap();
        machine.vm = vm.into();
        // Only the fake driver provides a writable mirror, before event processing begins.
        let page = unsafe { slice::from_raw_parts_mut(machine.info.addr, machine.info.len) };
        page[..4].copy_from_slice(b"NICS");
        page[8] = 2;
        let base = plan.regions[0].base as u64;
        for (index, uid) in [41, 42].into_iter().enumerate() {
            let entry = 16 + 48 * index;
            let offset = 4096 * (index + 1);
            page[entry] = 2;
            page[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_le_bytes());
            page[entry + 8..entry + 16].copy_from_slice(&2344u64.to_le_bytes());
            page[entry + 16] = uid;
            let mirror = &mut page[offset + 128..];
            for (i, value) in [(18, 1), (20, 15), (24, 8), (28, 1), (2084, 1)] {
                mirror[i] = value;
            }
            for (i, addr) in [(32, 0), (40, 256), (48, 512)] {
                mirror[i..i + 8].copy_from_slice(&(base + offset as u64 + addr).to_le_bytes());
            }
        }
        let seen = RefCell::new(Vec::new());
        let disks = [42, 41]
            .into_iter()
            .map(|uid| Probe {
                uid,
                seen: &seen,
                exit: &exit,
            })
            .collect();
        events::run(
            &machine,
            &plan,
            disks,
            events::Timeouts {
                activation: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .unwrap();
        let mut seen = seen.into_inner();
        seen.sort_unstable();
        assert_eq!(seen, [(41, base + 4096), (42, base + 8192)]);
    }

    #[test]
    fn block_worker_write_flush_and_read_across_attachments() {
        let fd = unsafe { libc::memfd_create(c"nitro-disk".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(4096).unwrap();
        for mode in [Mode::Direct, Mode::Confidential] {
            file.write_all_at(&[0; 512], 0).unwrap();
            request(&file, WRITE, false, mode);
            request(&file, WRITE, true, mode);
            let mut bytes = [0; 512];
            file.read_exact_at(&mut bytes, 0).unwrap();
            assert_eq!(bytes, [0x5a; 512]);
            request(&file, READ, true, mode);
        }
    }
}
