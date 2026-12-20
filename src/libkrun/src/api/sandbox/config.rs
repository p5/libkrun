// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::Read;
use std::path::Path;

pub(crate) use super::events::Timeouts;
use super::{CPU_OVERCOMMIT, LOW_RAM_MAX_SIZE, Mode, Plan, image_flags, validate_image};
#[cfg(feature = "net")]
use crate::api::NetDevice;
use crate::api::{BlockDevice, ConfigurationError, VsockDevice, error::PayloadError};

pub(crate) struct SandboxImage {
    bytes: Vec<u8>,
    mode: Mode,
}

impl SandboxImage {
    pub(crate) fn load(path: &Path, mode: Mode) -> Result<Self, PayloadError> {
        let file_error = |error| PayloadError::file_io(path, error);
        let file = File::open(path).map_err(file_error)?;
        let metadata = file.metadata().map_err(file_error)?;
        if !metadata.is_file() || metadata.len() > LOW_RAM_MAX_SIZE as u64 {
            return Err(PayloadError::unsupported(
                "Nitro Sandbox",
                "expected a regular EIF fitting in low memory",
            ));
        }
        let mut bytes = Vec::new();
        file.take(LOW_RAM_MAX_SIZE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(file_error)?;
        if bytes.len() > LOW_RAM_MAX_SIZE {
            return Err(PayloadError::unsupported(
                "Nitro Sandbox",
                "EIF exceeds low memory",
            ));
        }
        validate_image(&bytes)
            .map_err(|e| PayloadError::unsupported("Nitro Sandbox", e.to_string()))?;
        Ok(Self { bytes, mode })
    }

    pub(crate) fn build(
        self,
        cpus: u8,
        ram: u32,
        devices: SandboxDevices,
        cpu_overcommit: bool,
    ) -> Result<Sandbox, ConfigurationError> {
        let image_overcommit = image_flags(&self.bytes) & CPU_OVERCOMMIT != 0;
        if image_overcommit != cpu_overcommit {
            return Err(ConfigurationError::conflicting(
                "nitro_cpu_overcommit",
                "payload",
                "CPU overcommit must match the EIF flags",
            ));
        }
        for entry in &devices.entries {
            if let Some(size) = entry.dmb_size_mib {
                if self.mode == Mode::Direct {
                    return Err(ConfigurationError::conflicting(
                        "dmb_size_mib",
                        "payload",
                        "device memory buffers require a confidential sandbox",
                    ));
                }
                if !(2..=256).contains(&size) || !size.is_multiple_of(2) {
                    return Err(ConfigurationError::invalid_arg(
                        "dmb_size_mib",
                        "expected an even size from 2 to 256 MiB",
                    ));
                }
            }
        }
        Ok(Sandbox {
            plan: Plan::for_ram(cpus, ram, self.bytes.len(), self.mode)
                .map_err(|e| ConfigurationError::invalid_arg("ram_mib", e.to_string()))?,
            image: self.bytes,
            devices,
        })
    }
}

pub(crate) struct Sandbox {
    pub(super) plan: Plan,
    pub(super) image: Vec<u8>,
    pub(super) devices: SandboxDevices,
}

pub(crate) struct SandboxDevice<T> {
    pub(crate) device: T,
    pub(crate) dmb_size_mib: Option<u32>,
}

pub enum Backend {
    Block(BlockDevice),
    Vsock(VsockDevice),
    #[cfg(feature = "net")]
    Net(NetDevice),
}

#[derive(Default)]
pub struct SandboxDevices {
    pub(crate) entries: Vec<SandboxDevice<Backend>>,
    pub(crate) timeouts: Timeouts,
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::path::PathBuf;

    use super::super::MIB;
    use super::super::driver::tests::Recorder;
    use super::super::fixture;
    use super::*;
    use crate::api::{
        ConfigurationError, DeviceManager, DiskFormat, MmioDeviceManager,
        NitroSandboxDeviceManager, Payload, RtcDevice, SyncMode, VmmBuilder,
    };

    fn file() -> (File, PathBuf) {
        let fd = unsafe { libc::memfd_create(c"nitro-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        (file, path)
    }

    #[test]
    fn payload_validates_and_owns_the_image() {
        let (mut image, path) = file();
        assert!(matches!(
            Payload::load_eif(&path),
            Err(PayloadError::Unsupported(_))
        ));
        image.write_all(&fixture()).unwrap();
        let payload = Payload::load_eif(&path).unwrap();
        drop(image);
        let mut builder = VmmBuilder::new();
        builder
            .payload(payload)
            .vcpus(2)
            .unwrap()
            .ram_mib(2)
            .unwrap();
        assert!(builder.build().is_ok());
    }

    #[test]
    fn eif_loader_selects_mode_even_without_devices() {
        use crate::api::payload::PayloadKind;

        let (mut image, path) = file();
        image.write_all(&fixture()).unwrap();
        for (payload, expected) in [
            (Payload::load_eif(&path).unwrap(), Mode::Direct),
            (
                Payload::load_confidential_eif(&path).unwrap(),
                Mode::Confidential,
            ),
        ] {
            let PayloadKind::NitroSandbox(image) = payload.kind else {
                unreachable!()
            };
            let sandbox = image.build(1, 2, SandboxDevices::default(), false).unwrap();
            assert_eq!(sandbox.plan.mode, expected);
        }
    }

    #[test]
    fn cpu_overcommit_requires_matching_payload_and_opt_in() {
        let build = |payload, enabled| {
            let mut builder = VmmBuilder::new();
            builder
                .payload(payload)
                .vcpus(1)
                .unwrap()
                .ram_mib(256)
                .unwrap();
            if enabled {
                builder.nitro_cpu_overcommit(true);
            }
            builder.build()
        };
        let (_file, firmware) = file();
        assert!(matches!(
            build(Payload::load_firmware(&firmware, "").unwrap(), true),
            Err(ConfigurationError::Conflicting(_))
        ));

        for shared in [false, true] {
            let (mut file, path) = file();
            let mut bytes = fixture();
            if shared {
                bytes[6] |= 0x08;
            }
            file.write_all(&bytes).unwrap();
            for load in [Payload::load_eif, Payload::load_confidential_eif] {
                assert!(build(load(&path).unwrap(), shared).is_ok());
                assert!(matches!(
                    build(load(&path).unwrap(), !shared),
                    Err(ConfigurationError::Conflicting(_))
                ));
            }
        }
    }

    #[test]
    fn buffer_sizes_require_confidential_mode_and_match_driver_limits() {
        let (mut image, path) = file();
        image.write_all(&fixture()).unwrap();
        let build = |payload, size| {
            let mut devices = NitroSandboxDeviceManager::new();
            devices.add_block_with_dmb(
                BlockDevice::new("data", &path, DiskFormat::Raw).unwrap(),
                size,
            );
            let mut builder = VmmBuilder::new();
            builder
                .payload(payload)
                .devices(devices)
                .vcpus(1)
                .unwrap()
                .ram_mib(64)
                .unwrap();
            builder.build()
        };
        assert!(matches!(
            build(Payload::load_eif(&path).unwrap(), 16),
            Err(ConfigurationError::Conflicting(_))
        ));
        for size in [0, 1, 3, 255, 258, u32::MAX] {
            assert!(matches!(
                build(Payload::load_confidential_eif(&path).unwrap(), size),
                Err(ConfigurationError::InvalidArg(_))
            ));
        }
        for size in [2, 6, 256] {
            let mut driver = Recorder::new(Mode::Confidential);
            driver.launch(build(Payload::load_confidential_eif(&path).unwrap(), size).unwrap());
            let buffers = driver.registered.take();
            assert_eq!(buffers.len(), 1);
            assert_eq!(buffers[0].1, u64::from(size) * MIB as u64);
        }
    }

    #[cfg(feature = "net")]
    #[test]
    fn network_buffers_follow_the_same_rules_as_disks() {
        use crate::api::NetDevice;
        let (mut image, path) = file();
        image.write_all(&fixture()).unwrap();
        let build = |payload, size| {
            let mut devices = NitroSandboxDeviceManager::new();
            let net = NetDevice::new_tap("net", "tap0", [2, 0, 0, 0, 0, 1], 0).unwrap();
            if let Some(size) = size {
                devices.add_net_with_dmb(net, size);
            } else {
                devices.add(net);
            }
            let mut builder = VmmBuilder::new();
            builder
                .payload(payload)
                .devices(devices)
                .vcpus(1)
                .unwrap()
                .ram_mib(256)
                .unwrap();
            builder.build()
        };
        assert!(build(Payload::load_eif(&path).unwrap(), None).is_ok());
        assert!(build(Payload::load_eif(&path).unwrap(), Some(6)).is_err());
        assert!(build(Payload::load_confidential_eif(&path).unwrap(), Some(6)).is_ok());
        assert!(build(Payload::load_confidential_eif(&path).unwrap(), Some(3)).is_err());
    }

    #[test]
    fn vsock_can_share_a_manager_with_a_disk() {
        use crate::api::TsiFlags;
        let (mut image, path) = file();
        image.write_all(&fixture()).unwrap();
        let mut devices = NitroSandboxDeviceManager::new();
        devices.add_vsock_with_dmb(VsockDevice::new(3, TsiFlags::empty()).unwrap(), 6);
        devices.add(BlockDevice::new("disk", &path, DiskFormat::Raw).unwrap());
        let mut builder = VmmBuilder::new();
        builder
            .devices(devices)
            .payload(Payload::load_confidential_eif(&path).unwrap())
            .vcpus(1)
            .unwrap()
            .ram_mib(256)
            .unwrap();
        let mut driver = Recorder::new(Mode::Confidential);
        driver.launch(builder.build().unwrap());
        assert_eq!(driver.device_kinds.take(), [19, 2]);
        let sizes: Vec<_> = driver
            .registered
            .take()
            .into_iter()
            .map(|(_, size)| size)
            .collect();
        assert_eq!(sizes, [6 * MIB as u64, 16 * MIB as u64]);
    }

    #[test]
    fn sandbox_devices_are_checked_at_build_time() {
        let (mut image, eif) = file();
        image.write_all(&fixture()).unwrap();
        let build = |devices| {
            let mut builder = VmmBuilder::new();
            builder
                .payload(Payload::load_eif(&eif).unwrap())
                .devices(devices)
                .vcpus(1)
                .unwrap()
                .ram_mib(64)
                .unwrap();
            builder.build()
        };
        let mut devices = NitroSandboxDeviceManager::new();
        let mut root = BlockDevice::new("root", &eif, DiskFormat::Raw).unwrap();
        root.set_read_only(true);
        devices.add(root);
        let mut data = BlockDevice::new("data", &eif, DiskFormat::Raw).unwrap();
        data.set_sync_mode(SyncMode::None);
        data.set_direct_io(true);
        data.set_parallel_reads(true);
        data.set_read_pool_size(2);
        devices.add(data);
        assert!(build(devices).is_ok());
        for format in [DiskFormat::Qcow2, DiskFormat::Vmdk] {
            let mut devices = NitroSandboxDeviceManager::new();
            devices.add(BlockDevice::new("data", &eif, format).unwrap());
            assert!(build(devices).is_ok());
        }
        let mut devices = NitroSandboxDeviceManager::new();
        devices.add(RtcDevice::new().unwrap());
        assert!(matches!(
            build(devices),
            Err(ConfigurationError::InvalidArg(_))
        ));

        let mut builder = VmmBuilder::new();
        builder
            .payload(Payload::load_eif(&eif).unwrap())
            .devices(MmioDeviceManager::new())
            .vcpus(1)
            .unwrap()
            .ram_mib(64)
            .unwrap();
        assert!(matches!(
            builder.build(),
            Err(ConfigurationError::Conflicting(_))
        ));
        let mut builder = VmmBuilder::new();
        builder
            .payload(Payload::load_firmware(&eif, "").unwrap())
            .devices(NitroSandboxDeviceManager::new())
            .vcpus(1)
            .unwrap()
            .ram_mib(64)
            .unwrap();
        assert!(matches!(
            builder.build(),
            Err(ConfigurationError::Conflicting(_))
        ));
    }
}
