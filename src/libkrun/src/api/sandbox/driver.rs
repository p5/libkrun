// SPDX-License-Identifier: Apache-2.0
//! Linux Nitro Sandbox driver interface.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Error};
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::mpsc;
use std::thread::{self, sleep};
use std::time::Duration;

use super::transport::{AddDevice, InfoEvent, Notification};
use super::{CPU_ACCOUNTING, CPU_FLAGS, MIB, Mode, PCIE_VIRTIO, Plan, image_flags, invalid};

const ALIGN: usize = 2 * MIB;
const DIRECT: u32 = 1 << 1;
const READ: u32 = 2;
const WRITE: u32 = 1;
const RW: u32 = READ | WRITE;

#[repr(C)]
struct CreateVm {
    flags: u32,
    padding: u32,
    slot_uid: u64,
}

#[repr(C)]
pub(super) struct InfoPage {
    addr: u64,
    size: u64,
}

#[repr(C)]
pub(super) struct ImageLoad {
    flags: u64,
    offset: u64,
}

#[repr(C)]
pub(super) struct MemoryRegion {
    flags: u64,
    size: u64,
    addr: u64,
}

#[repr(C)]
pub(super) struct Start {
    flags: u64,
    cid: u64,
}

const _: () = {
    assert!(size_of::<CreateVm>() == 16);
    assert!(size_of::<InfoPage>() == 16);
    assert!(size_of::<ImageLoad>() == 16);
    assert!(size_of::<MemoryRegion>() == 24);
    assert!(size_of::<Start>() == 16);
};

pub(super) enum Command<'a> {
    AddAnyVcpu(&'a mut i32),
    AddVcpu(&'a mut u32),
    SetInfoPage(&'a mut InfoPage),
    GetImageLoad(&'a mut ImageLoad),
    SetMemory(&'a mut MemoryRegion),
    Start(&'a mut Start),
    AddDevice(&'a mut AddDevice),
    SetKick(&'a mut Notification),
    SetCall(&'a mut Notification),
    SetInfoEvent(&'a mut InfoEvent),
}

struct Request<'a> {
    code: u32,
    arg: *mut c_void,
    _borrow: PhantomData<&'a mut ()>,
}

fn request<T>(direction: u32, number: u32, arg: &mut T) -> Request<'_> {
    let code = direction << 30 | (size_of::<T>() as u32) << 16 | 0xae00 | number;
    Request {
        code,
        arg: ptr::from_mut(arg).cast(),
        _borrow: PhantomData,
    }
}

impl Command<'_> {
    fn request(&mut self) -> Request<'_> {
        match self {
            Self::AddAnyVcpu(node) => request(WRITE, 0x2d, *node),
            Self::AddVcpu(cpu) => request(RW, 0x21, *cpu),
            Self::SetInfoPage(page) => request(WRITE, 0x25, *page),
            Self::GetImageLoad(load) => request(RW, 0x22, *load),
            Self::SetMemory(region) => request(WRITE, 0x23, *region),
            Self::Start(start) => request(RW, 0x24, *start),
            Self::AddDevice(device) => request(RW, 0x26, *device),
            Self::SetKick(kick) => request(WRITE, 0x28, *kick),
            Self::SetCall(call) => request(WRITE, 0x27, *call),
            Self::SetInfoEvent(event) => request(WRITE, 0x2b, *event),
        }
    }
}

pub(super) struct Mapping {
    pub(super) addr: *mut u8,
    pub(super) len: usize,
}

impl Mapping {
    fn allocate(file: &File, len: usize, writable: bool) -> io::Result<Self> {
        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        // The driver chooses a CMA region on NUMA node zero at offset zero.
        let addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                file.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        let mapping = Self {
            addr: addr.cast(),
            len,
        };
        if addr.is_null() || !addr.addr().is_multiple_of(ALIGN) {
            return Err(invalid("unaligned Nitro mapping"));
        }
        Ok(mapping)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // This object owns exactly one successful mmap.
        unsafe {
            libc::munmap(self.addr.cast(), self.len);
        }
    }
}

pub(super) trait Driver {
    fn supported(&self) -> io::Result<u32>;
    fn create(&self, flags: u32) -> io::Result<OwnedFd>;
    fn allocate(&self, len: usize, writable: bool) -> io::Result<Mapping>;
    fn configure(&self, vm: &OwnedFd, command: Command<'_>) -> io::Result<()>;
}

pub(super) struct Linux(File);

impl Linux {
    pub(super) fn open(path: &str) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map(Self)
    }
}

fn ioctl_error(error: Error) -> Error {
    let Some(code) = error.raw_os_error() else {
        return error;
    };
    let name = match code {
        256 => "NE_ERR_VCPU_ALREADY_USED",
        257 => "NE_ERR_VCPU_NOT_IN_CPU_POOL",
        258 => "NE_ERR_VCPU_INVALID_CPU_CORE",
        259 => "NE_ERR_INVALID_MEM_REGION_SIZE",
        260 => "NE_ERR_INVALID_MEM_REGION_ADDR",
        261 => "NE_ERR_UNALIGNED_MEM_REGION_ADDR",
        262 => "NE_ERR_MEM_REGION_ALREADY_USED",
        263 => "NE_ERR_MEM_NOT_HUGE_PAGE",
        264 => "NE_ERR_MEM_DIFFERENT_NUMA_NODE",
        265 => "NE_ERR_MEM_MAX_REGIONS",
        266 => "NE_ERR_NO_MEM_REGIONS_ADDED",
        267 => "NE_ERR_NO_VCPUS_ADDED",
        268 => "NE_ERR_ENCLAVE_MEM_MIN_SIZE",
        269 => "NE_ERR_FULL_CORES_NOT_USED",
        270 => "NE_ERR_NOT_IN_INIT_STATE",
        271 => "NE_ERR_INVALID_VCPU",
        272 => "NE_ERR_NO_CPUS_AVAIL_IN_POOL",
        273 => "NE_ERR_INVALID_PAGE_SIZE",
        274 => "NE_ERR_INVALID_FLAG_VALUE",
        275 => "NE_ERR_INVALID_ENCLAVE_CID",
        276 => "NE_ERR_NOT_IN_RUNNING_STATE",
        532 => "NE_ERR_INVALID_FLAGS",
        533 => "NE_ERR_INVALID_ALIGNMENT",
        534 => "NE_ERR_INVALID_SIZE",
        535 => "NE_ERR_INVALID_SLOT",
        536 => "NE_ERR_INVALID_DEVICE",
        537 => "NE_ERR_TOO_MANY_DEVICES",
        538 => "NE_ERR_TOO_MANY_VQS",
        539 => "NE_ERR_NO_RESOURCES",
        540 => "NE_ERR_ALREADY_EXISTS",
        541 => "NE_ERR_MISSING_INFO_PAGE",
        542 => "NE_ERR_INVALID_FLAG",
        543 => "NE_ERR_RESERVED_FLAG",
        544 => "NE_ERR_MISSING_PCIE",
        545 => "NE_ERR_INCOMPATIBLE_FLAGS",
        546 => "NE_ERR_EIF_FLAG_MISMATCH",
        547 => "NE_ERR_DEVICE_DISALLOWED",
        548 => "NE_ERR_HOTPLUG_DISABLED",
        549 => "NE_ERR_BAD_EIF",
        550 => "NE_ERR_MISSING_PCIE_VIRTIO",
        551 => "NE_ERR_BAD_PAYLOAD_VERSION",
        552 => "NE_ERR_INFO_VECTORS_EXHAUSTED",
        553 => "NE_ERR_ENCLAVE_LIMIT",
        554 => "NE_ERR_NO_MEM_SLOTS_ON_NODE",
        _ => return error,
    };
    Error::other(format!("{name} (os error {code})"))
}

fn ioctl(fd: &impl AsRawFd, request: Request<'_>) -> io::Result<i32> {
    // The private request builders pair each operation with its integer-only ABI record.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), request.code as _, request.arg) };
    if ret < 0 {
        Err(ioctl_error(Error::last_os_error()))
    } else {
        Ok(ret)
    }
}

fn create_vm_with_retry(mut create: impl FnMut() -> io::Result<i32>) -> io::Result<i32> {
    // A pending signal can interrupt NE_CREATE_VM2 before a slot is allocated.
    for delay_us in [1, 2, 4, 8] {
        match create() {
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                sleep(Duration::from_micros(delay_us))
            }
            result => return result,
        }
    }
    create()
}

impl Driver for Linux {
    fn supported(&self) -> io::Result<u32> {
        let mut flags = 0u32;
        ioctl(&self.0, request(READ, 0x29, &mut flags))?;
        Ok(flags)
    }
    fn create(&self, flags: u32) -> io::Result<OwnedFd> {
        let mut args = CreateVm {
            flags,
            padding: 0,
            slot_uid: 0,
        };
        let fd = create_vm_with_retry(|| ioctl(&self.0, request(RW, 0x30, &mut args)))?;
        // Successful creation transfers a fresh descriptor to the caller.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
    fn allocate(&self, len: usize, writable: bool) -> io::Result<Mapping> {
        Mapping::allocate(&self.0, len, writable)
    }
    fn configure(&self, vm: &OwnedFd, mut command: Command<'_>) -> io::Result<()> {
        ioctl(vm, command.request()).map(|_| ())
    }
}

pub(super) enum Dma<'a> {
    Direct(&'a [Mapping]),
    Buffer(&'a Mapping),
}

impl<'a> Dma<'a> {
    pub(super) fn buffer(&self) -> Option<&'a Mapping> {
        match self {
            Self::Direct(_) => None,
            Self::Buffer(mapping) => Some(mapping),
        }
    }
}

fn with_accounting(
    count: u32,
    register: impl Fn(u32) -> io::Result<()> + Sync,
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    thread::scope(|scope| {
        let mut workers = Vec::new();
        let register = &register;
        for index in 0..count {
            let (ready, result) = mpsc::channel();
            let (stop, stopped) = mpsc::channel::<()>();
            thread::Builder::new()
                .name(format!("krun_vcpu {index}"))
                .spawn_scoped(scope, move || {
                    // The driver attributes guest time to the registering task while it lives.
                    if ready.send(register(index)).is_ok() {
                        let _ = stopped.recv();
                    }
                })?;
            result.recv().map_err(Error::other)??;
            // Dropping all senders releases the threads before the scope joins them.
            workers.push(stop);
        }
        run()
    })
}

fn account_vcpu(vm: &OwnedFd, index: u32) -> io::Result<()> {
    // NE_ACCOUNT_VCPU takes the guest index followed by a reserved zero word.
    ioctl(vm, request(WRITE, 0x2a, &mut [index, 0])).map(|_| ())
}

// Close the VM before releasing any memory registered with it, including
// when an intermediate ioctl fails.
pub(super) struct Machine {
    pub(super) vm: OwnedFd,
    pub(super) info: Mapping,
    pub(super) debug_console: Option<File>,
    accounting_vcpus: u32,
    ram: Vec<Mapping>,
    buffers: Option<Vec<Mapping>>,
}

impl Machine {
    pub(super) fn prepare(driver: &impl Driver, plan: &Plan, image: &[u8]) -> io::Result<Self> {
        let flags = u32::from(PCIE_VIRTIO | (image_flags(image) & CPU_FLAGS));
        if driver.supported()? & flags != flags {
            return Err(invalid("driver lacks required Nitro Sandbox capabilities"));
        }
        let vm = driver.create(match plan.mode {
            Mode::Direct => flags | DIRECT,
            Mode::Confidential => flags,
        })?;
        for mut id in plan.cpu_ids.iter().copied() {
            if id == 0 {
                driver.configure(&vm, Command::AddAnyVcpu(&mut 0))?;
            } else {
                driver.configure(&vm, Command::AddVcpu(&mut id))?;
            }
        }
        let info = driver.allocate(ALIGN, false)?;
        let mut machine = Self {
            vm,
            info,
            debug_console: None,
            accounting_vcpus: if flags & u32::from(CPU_ACCOUNTING) != 0 {
                plan.cpu_ids.len() as u32
            } else {
                0
            },
            ram: Vec::new(),
            buffers: (plan.mode == Mode::Confidential).then(Vec::new),
        };
        driver.configure(
            &machine.vm,
            Command::SetInfoPage(&mut InfoPage {
                addr: machine.info.addr as u64,
                size: ALIGN as u64,
            }),
        )?;
        let mut load = ImageLoad {
            flags: 1,
            offset: 0,
        };
        driver.configure(&machine.vm, Command::GetImageLoad(&mut load))?;
        let offset = load.offset as usize;
        if offset
            .checked_add(image.len())
            .is_none_or(|end| end > plan.regions[0].len)
        {
            return Err(invalid("EIF exceeds low RAM at driver load offset"));
        }
        for (index, region) in plan.regions.iter().enumerate() {
            let mapping = driver.allocate(region.len, true)?;
            if index == 0 {
                // The checked range lies in this writable mapping, before donation.
                unsafe {
                    ptr::copy_nonoverlapping(image.as_ptr(), mapping.addr.add(offset), image.len());
                }
            }
            let mut args = MemoryRegion {
                flags: 0,
                size: region.len as u64,
                addr: mapping.addr as u64,
            };
            machine.ram.push(mapping);
            driver.configure(&machine.vm, Command::SetMemory(&mut args))?;
        }
        if plan.mode == Mode::Confidential {
            for region in &machine.ram {
                // Donation revokes parent access. Mirror that restriction in the host mappings.
                if unsafe { libc::mprotect(region.addr.cast(), region.len, libc::PROT_NONE) } != 0 {
                    return Err(Error::last_os_error());
                }
            }
        }
        Ok(machine)
    }

    pub(super) fn allocate_buffers(
        &mut self,
        driver: &impl Driver,
        sizes_mib: impl IntoIterator<Item = Option<u32>>,
    ) -> io::Result<()> {
        if let Some(buffers) = &mut self.buffers {
            for size in sizes_mib {
                buffers.push(driver.allocate(size.unwrap_or(16) as usize * MIB, true)?);
            }
        }
        Ok(())
    }

    pub(super) fn dma(&self, index: usize) -> Dma<'_> {
        match &self.buffers {
            Some(buffers) => Dma::Buffer(&buffers[index]),
            None => Dma::Direct(&self.ram),
        }
    }

    pub(super) fn with_accounting(&self, run: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.accounting_vcpus == 0 {
            return run();
        }
        let vm = &self.vm;
        with_accounting(self.accounting_vcpus, |index| account_vcpu(vm, index), run)
    }

    pub(super) fn start(&self, driver: &impl Driver) -> io::Result<()> {
        driver.configure(
            &self.vm,
            Command::Start(&mut Start {
                flags: u64::from(self.debug_console.is_some()),
                cid: 0,
            }),
        )
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::fixture;
    use super::super::transport::{Events, register};
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::slice;

    const LOAD_OFFSET: usize = 1024;

    #[test]
    fn unsupported_driver_preserves_ioctl_error() {
        let driver = Linux::open("/dev/null").unwrap();
        let error = driver.supported().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTTY));
    }

    #[derive(Default)]
    pub(crate) struct Recorder {
        calls: RefCell<Vec<u32>>,
        vector: Cell<u16>,
        fail: Option<usize>,
        peer: RefCell<Option<UnixStream>>,
        pub(crate) device_kinds: RefCell<Vec<u32>>,
        mappings: RefCell<Vec<File>>,
        pub(crate) registered: RefCell<Vec<(u64, u64)>>,
        stop_at_start: bool,
        cpu_ids: RefCell<Vec<u32>>,
        offset: Option<u64>,
        confidential: bool,
        cpu_overcommit: bool,
        pub(crate) debug: bool,
        cpu_accounting: bool,
    }
    impl Recorder {
        pub(crate) fn new(mode: Mode) -> Self {
            Self {
                confidential: mode == Mode::Confidential,
                ..Self::default()
            }
        }

        #[cfg(feature = "aws-nitro-sandbox")]
        pub(crate) fn launch(&mut self, vmm: crate::api::Vmm<'_>) {
            self.stop_at_start = true;
            let error = vmm.into_sandbox().run_with_driver(self).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ECANCELED));
            self.assert_released();
        }

        #[cfg(feature = "aws-nitro-sandbox")]
        pub(crate) fn assert_vcpus(&self, expected: &[u32]) {
            assert_eq!(*self.cpu_ids.borrow(), expected);
            let request = if expected.is_empty() {
                0x4004ae2d
            } else {
                0xc004ae21
            };
            assert_eq!(self.calls.borrow()[2..4], [request; 2]);
        }

        fn assert_released(&self) {
            if let Some(mut peer) = self.peer.take() {
                // Parallel tests can briefly inherit the descriptor between fork and exec.
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            }
            // F_SEAL_WRITE fails while any writable shared mapping survives.
            for file in self.mappings.take() {
                assert_eq!(
                    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_WRITE) },
                    0
                );
            }
        }

        fn call(&self, code: u32) -> io::Result<()> {
            let mut calls = self.calls.borrow_mut();
            calls.push(code);
            if self.fail == Some(calls.len()) {
                Err(Error::other("injected failure"))
            } else {
                Ok(())
            }
        }
    }
    impl Driver for Recorder {
        fn supported(&self) -> io::Result<u32> {
            self.call(0x29)?;
            Ok(0x240
                | (u32::from(self.cpu_overcommit) << 11)
                | (u32::from(self.cpu_accounting) << 12))
        }
        fn create(&self, flags: u32) -> io::Result<OwnedFd> {
            let base = if self.confidential { 0x240 } else { 0x242 };
            let shared = if self.cpu_overcommit { 0x800 } else { 0 };
            assert_eq!(
                flags,
                base | shared | (u32::from(self.cpu_accounting) << 12)
            );
            self.call(0x30)?;
            let (vm, peer) = UnixStream::pair()?;
            self.peer.replace(Some(peer));
            Ok(vm.into())
        }
        fn allocate(&self, len: usize, writable: bool) -> io::Result<Mapping> {
            self.call(if writable { 2 } else { 1 })?;
            let fd = unsafe {
                libc::memfd_create(
                    c"nitro-test".as_ptr(),
                    libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
                )
            };
            assert!(fd >= 0);
            let file = unsafe { File::from_raw_fd(fd) };
            file.set_len(len as u64)?;
            let addr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            assert_ne!(addr, libc::MAP_FAILED);
            self.mappings.borrow_mut().push(file);
            Ok(Mapping {
                addr: addr.cast(),
                len,
            })
        }
        fn configure(&self, _: &OwnedFd, mut command: Command<'_>) -> io::Result<()> {
            self.call(command.request().code)?;
            match command {
                Command::AddAnyVcpu(node) => assert_eq!(*node, 0),
                Command::AddVcpu(id) => self.cpu_ids.borrow_mut().push(*id),
                Command::SetInfoPage(page) => assert_eq!(page.size, ALIGN as u64),
                Command::GetImageLoad(load) => {
                    assert_eq!(load.flags, 1);
                    load.offset = self.offset.unwrap_or(LOAD_OFFSET as u64);
                }
                Command::SetMemory(region) => {
                    assert_eq!(region.flags, 0);
                    assert_ne!(region.addr, 0);
                    assert!(region.size.is_multiple_of(ALIGN as u64));
                }
                Command::AddDevice(device) => {
                    self.device_kinds.borrow_mut().push(device.kind);
                    assert!(matches!(
                        (device.kind, device.queues),
                        (2, 1) | (1, 2) | (19, 3)
                    ));
                    assert_eq!(device.features[4] & 1, 1);
                    if let Some(buffer) = device.check_buffer(self.confidential) {
                        self.registered.borrow_mut().push(buffer);
                    }
                    device.uid = 42;
                    self.vector.set(0);
                    for i in 0..device.queues as usize {
                        device.vectors[i].msix_entry = 5 + i as u16;
                        device.vectors[i].doorbell = 9 + i as u16;
                    }
                    device.info_vector = 13;
                }
                Command::SetKick(kick) => {
                    assert_eq!((kick.uid, kick.vector), (42, 5 + self.vector.get()))
                }
                Command::SetCall(call) => {
                    assert_eq!((call.uid, call.vector), (42, 9 + self.vector.get()));
                    self.vector.set(self.vector.get() + 1);
                }
                Command::SetInfoEvent(event) => assert_eq!(event.vector, 13),
                Command::Start(start) => {
                    assert_eq!((start.flags, start.cid), (u64::from(self.debug), 0));
                    if self.stop_at_start {
                        return Err(Error::from_raw_os_error(libc::ECANCELED));
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn names_driver_and_device_errors_without_wrapping_linux_errors() {
        for (code, name) in [
            (272, "NE_ERR_NO_CPUS_AVAIL_IN_POOL"),
            (549, "NE_ERR_BAD_EIF"),
        ] {
            assert_eq!(
                ioctl_error(Error::from_raw_os_error(code)).to_string(),
                format!("{name} (os error {code})")
            );
        }
        for code in [libc::EINTR, libc::EACCES, 555] {
            assert_eq!(
                ioctl_error(Error::from_raw_os_error(code)).raw_os_error(),
                Some(code)
            );
        }
    }

    #[test]
    fn create_vm_retries_only_interruptions_and_stops_after_five_attempts() {
        for (interruptions, expected_calls) in [(0, 1), (1, 2), (4, 5), (5, 5)] {
            let mut calls = 0;
            let result = create_vm_with_retry(|| {
                calls += 1;
                if calls <= interruptions {
                    Err(Error::from_raw_os_error(libc::EINTR))
                } else {
                    Ok(42)
                }
            });
            assert_eq!(calls, expected_calls);
            if interruptions == 5 {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EINTR));
            } else {
                assert_eq!(result.unwrap(), 42);
            }
        }

        let mut calls = 0;
        let error = create_vm_with_retry(|| {
            calls += 1;
            Err(Error::from_raw_os_error(libc::EBUSY))
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
    }

    #[test]
    fn overcommit_requires_driver_support_before_vm_creation() {
        let mut image = fixture();
        image[6] |= 0x08;
        for mode in [Mode::Direct, Mode::Confidential] {
            let plan = Plan::for_ram(1, 2, image.len(), mode).unwrap();
            let mut driver = Recorder::new(mode);
            assert!(Machine::prepare(&driver, &plan, &image).is_err());
            assert_eq!(*driver.calls.borrow(), [0x29]);
            driver.cpu_overcommit = true;
            drop(Machine::prepare(&driver, &plan, &image).unwrap());
            driver.assert_released();
        }
    }

    #[test]
    fn accounting_requires_driver_support_and_registers_after_start() {
        let mut image = fixture();
        image[6] |= 0x10;
        for mode in [Mode::Direct, Mode::Confidential] {
            let plan = Plan::for_ram(2, 2, image.len(), mode).unwrap();
            let mut driver = Recorder::new(mode);
            assert!(Machine::prepare(&driver, &plan, &image).is_err());
            assert_eq!(*driver.calls.borrow(), [0x29]);
            driver.cpu_accounting = true;
            let machine = Machine::prepare(&driver, &plan, &image).unwrap();
            machine.start(&driver).unwrap();
            assert_eq!(
                machine
                    .with_accounting(|| unreachable!())
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::ENOTTY)
            );
            drop(machine);
            driver.assert_released();
        }
        assert_eq!(request(WRITE, 0x2a, &mut [0u32; 2]).code, 0x4008ae2a);
    }

    #[test]
    fn accounting_threads_live_until_teardown_even_on_partial_failure() {
        use std::cell::OnceCell;
        use std::sync::mpsc::RecvTimeoutError;

        thread_local! {
            static LIFETIME: OnceCell<mpsc::Sender<()>> = const { OnceCell::new() };
        }
        for fail in [false, true] {
            let (tx, rx) = mpsc::channel();
            let mut workers = Vec::new();
            let result = with_accounting(
                2,
                |index| {
                    let (alive, exited) = mpsc::channel();
                    LIFETIME.with(|slot| slot.set(alive).unwrap());
                    tx.send((index, thread::current(), exited)).unwrap();
                    if fail && index == 1 {
                        return Err(Error::from_raw_os_error(libc::EINVAL));
                    }
                    Ok(())
                },
                || {
                    assert!(!fail);
                    workers.extend(rx.try_iter());
                    assert_eq!(workers.len(), 2);
                    for (_, _, exited) in &workers {
                        assert_eq!(
                            exited.recv_timeout(Duration::from_millis(50)),
                            Err(RecvTimeoutError::Timeout)
                        );
                    }
                    Ok(())
                },
            );
            assert_eq!(
                result.err().and_then(|e| e.raw_os_error()),
                fail.then_some(libc::EINVAL)
            );
            workers.extend(rx.try_iter());
            assert_eq!(workers.len(), 2);
            for (n, (index, task, exited)) in (0..).zip(workers) {
                assert_eq!(
                    exited.recv_timeout(Duration::from_secs(2)),
                    Err(RecvTimeoutError::Disconnected)
                );
                assert_eq!(index, n);
                assert_eq!(task.name(), Some(format!("krun_vcpu {index}").as_str()));
            }
        }
    }

    #[test]
    fn rejects_out_of_range_load_offsets() {
        let image = fixture();
        let plan = Plan::new(2, 2, &image).unwrap();
        for offset in [ALIGN as u64, u64::MAX] {
            let driver = Recorder {
                offset: Some(offset),
                ..Default::default()
            };
            assert!(Machine::prepare(&driver, &plan, &image).is_err());
            driver.assert_released();
        }
    }

    #[test]
    fn launch_order_and_errors() {
        let image = fixture();
        let plan = Plan::new(2, 2, &image).unwrap();
        let launch = |driver: &Recorder| {
            let machine = Machine::prepare(driver, &plan, &image)?;
            let bytes =
                unsafe { slice::from_raw_parts(machine.ram[0].addr.add(LOAD_OFFSET), image.len()) };
            assert_eq!(bytes, image);
            machine.start(driver)
        };
        let driver = Recorder::default();
        launch(&driver).unwrap();
        driver.assert_released();
        let expected = [
            0x29, 0x30, 0x4004ae2d, 0x4004ae2d, 1, 0x4010ae25, 0xc010ae22, 2, 0x4018ae23,
            0xc010ae24,
        ];
        assert_eq!(*driver.calls.borrow(), expected);
        for i in 1..=expected.len() {
            let bad = Recorder {
                fail: Some(i),
                ..Default::default()
            };
            assert!(launch(&bad).is_err());
            bad.assert_released();
            assert_eq!(*bad.calls.borrow(), expected[..i]);
        }
    }

    #[test]
    fn confidential_devices_get_distinct_buffers_and_release_them_on_failure() {
        let image = fixture();
        let plan = Plan::for_ram(1, 2, image.len(), Mode::Confidential).unwrap();
        let driver = Recorder::new(plan.mode);
        let mut machine = Machine::prepare(&driver, &plan, &image).unwrap();
        machine.allocate_buffers(&driver, [None, Some(6)]).unwrap();
        let first = machine.dma(0).buffer().unwrap();
        let second = machine.dma(1).buffer().unwrap();
        assert_eq!(first.len, 16 * MIB);
        assert_eq!(second.len, 6 * MIB);
        assert_ne!(first.addr, second.addr);
        assert_ne!(first.addr, machine.ram[0].addr);
        assert_ne!(second.addr, machine.ram[0].addr);
        for buffer in [first, second] {
            register(
                &driver,
                &machine.vm,
                2,
                1 << 32,
                &[],
                Events {
                    queues: &[(10, 11)],
                    info: 12,
                },
                Some(buffer),
            )
            .unwrap();
        }
        assert_eq!(
            *driver.registered.borrow(),
            [
                (first.addr as u64, (16 * MIB) as u64),
                (second.addr as u64, (6 * MIB) as u64),
            ]
        );
        machine.start(&driver).unwrap();
        drop(machine);
        driver.assert_released();

        let bad = Recorder {
            fail: Some(10),
            ..Recorder::new(plan.mode)
        };
        let mut machine = Machine::prepare(&bad, &plan, &image).unwrap();
        assert!(machine.allocate_buffers(&bad, [None, Some(6)]).is_err());
        drop(machine);
        bad.assert_released();
    }

    #[test]
    fn register_before_boot() {
        let image = fixture();
        let plan = Plan::new(2, 2, &image).unwrap();
        let driver = Recorder::default();
        let machine = Machine::prepare(&driver, &plan, &image).unwrap();
        let events = || Events {
            queues: &[(10, 11)],
            info: 12,
        };
        assert!(register(&driver, &machine.vm, 2, 1 << 32, &[0; 257], events(), None).is_err());
        assert_eq!(
            register(&driver, &machine.vm, 2, 1 << 32, &[0; 57], events(), None).unwrap(),
            42
        );
        machine.start(&driver).unwrap();
        for step in 10..=13 {
            let bad = Recorder {
                fail: Some(step),
                ..Default::default()
            };
            let vm = Machine::prepare(&bad, &plan, &image).unwrap();
            assert!(register(&bad, &vm.vm, 2, 1 << 32, &[0; 57], events(), None).is_err());
            drop(vm);
            bad.assert_released();
        }
        assert_eq!(
            driver.calls.borrow()[9..],
            [0xc368ae26, 0x4010ae28, 0x4010ae27, 0x4008ae2b, 0xc010ae24]
        );
    }
    #[test]
    fn termination_before_activation_is_an_error() {
        use super::super::events::{Timeouts, Workspace, run};
        use super::super::transport::Ready;
        use std::os::fd::RawFd;
        use std::os::unix::net::UnixStream;
        struct Waiting;
        impl Workspace for Waiting {
            fn event(&self) -> RawFd {
                -1
            }
            fn negotiation(&self) -> (u64, u64, &[u16]) {
                unreachable!()
            }
            fn activate(&mut self, _: &Ready) -> io::Result<()> {
                unreachable!()
            }
            fn drain(&self) -> io::Result<()> {
                unreachable!()
            }
        }
        let image = fixture();
        let plan = Plan::new(2, 2, &image).unwrap();
        let mut machine = Machine::prepare(&Recorder::default(), &plan, &image).unwrap();
        let (read, write) = UnixStream::pair().unwrap();
        machine.vm = read.into();
        let timeouts = Timeouts {
            activation: Some(Duration::ZERO),
            ..Timeouts::default()
        };
        assert_eq!(
            run(&machine, &plan, vec![Waiting], timeouts)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(write);
        run(&machine, &plan, Vec::<Waiting>::new(), Timeouts::default()).unwrap();
        assert!(run(&machine, &plan, vec![Waiting, Waiting], Timeouts::default()).is_err());
    }
}
