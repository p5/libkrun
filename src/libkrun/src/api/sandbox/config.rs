// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

pub(crate) use super::events::Timeouts;
use super::{LOW_RAM_MAX_SIZE, Mode, Plan, validate_image};
use crate::api::{BlockDevice, error::PayloadError};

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

    pub(crate) fn build(self, cpus: u8, ram: u32, devices: SandboxDevices) -> io::Result<Sandbox> {
        Ok(Sandbox {
            plan: Plan::for_ram(cpus, ram, self.bytes.len(), self.mode)?,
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

#[derive(Default)]
pub struct SandboxDevices {
    pub(crate) blocks: Vec<BlockDevice>,
    pub(crate) timeouts: Timeouts,
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::path::PathBuf;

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
            let sandbox = image.build(1, 2, SandboxDevices::default()).unwrap();
            assert_eq!(sandbox.plan.mode, expected);
        }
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
