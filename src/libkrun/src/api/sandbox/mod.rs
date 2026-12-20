// SPDX-License-Identifier: Apache-2.0
//! Nitro Sandboxes on Linux x86_64 and aarch64.

#[cfg(feature = "aws-nitro-sandbox")]
pub(crate) mod config;
mod driver;
mod events;
#[cfg(feature = "aws-nitro-sandbox")]
pub(crate) mod runtime;
mod transport;
use std::io::{self, Error, ErrorKind};

const MIB: usize = 1 << 20;

#[cfg(target_arch = "x86_64")]
const ENCLAVE_RAM_BASE: usize = 0;
#[cfg(target_arch = "aarch64")]
const ENCLAVE_RAM_BASE: usize = 0x4000_0000;
const PCIE_MMIO_BASE: usize = 0x8000_0000;
const LOW_RAM_MAX_SIZE: usize = PCIE_MMIO_BASE - ENCLAVE_RAM_BASE;
#[cfg(target_arch = "x86_64")]
const HIGH_RAM_BASE: usize = 0x1_0000_0000;
#[cfg(target_arch = "aarch64")]
const HIGH_RAM_BASE: usize = 0x4_0000_0000;

// Bit zero selects aarch64 in the EIF, but means debug mode in the driver.
const EIF_ARCH_FLAG: u16 = cfg!(target_arch = "aarch64") as u16;
const PCIE_VIRTIO: u16 = (1 << 6) | (1 << 9);
const CPU_OVERCOMMIT: u16 = 1 << 11;
const CPU_ACCOUNTING: u16 = 1 << 12;
const CPU_FLAGS: u16 = CPU_OVERCOMMIT | CPU_ACCOUNTING;
const HEADER: usize = 548;

fn invalid(reason: &'static str) -> Error {
    Error::new(ErrorKind::InvalidInput, reason)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    base: usize,
    len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Direct,
    Confidential,
}

struct Plan {
    mode: Mode,
    cpu_ids: Vec<u32>,
    regions: Vec<Region>,
}

fn image_flags(image: &[u8]) -> u16 {
    u16::from_be_bytes([image[6], image[7]])
}

fn validate_image(image: &[u8]) -> io::Result<()> {
    if image.len() < HEADER
        || &image[..6] != b".eif\0\x04"
        || image_flags(image) & !CPU_FLAGS != EIF_ARCH_FLAG | PCIE_VIRTIO
    {
        return Err(invalid(
            "expected a v4 PCIe virtio EIF for the host architecture",
        ));
    }
    let count = u16::from_be_bytes([image[26], image[27]]) as usize;
    if !(1..=32).contains(&count) {
        return Err(invalid("invalid EIF section count"));
    }
    let field = |pos| u64::from_be_bytes(image[pos..pos + 8].try_into().unwrap()) as usize;
    let mut end = HEADER;
    for i in 0..count {
        let offset = field(28 + 8 * i);
        let size = field(284 + 8 * i);
        if offset != end
            || image.len() - end < 12
            || field(offset + 4) != size
            || size > image.len() - end - 12
        {
            return Err(invalid("invalid EIF section bounds"));
        }
        end += 12 + size;
    }
    if end != image.len() {
        return Err(invalid("unaccounted bytes after EIF sections"));
    }
    Ok(())
}

impl Plan {
    #[cfg(test)]
    fn new(cpus: u8, ram_mib: u32, image: &[u8]) -> io::Result<Self> {
        validate_image(image)?;
        Self::for_ram(cpus, ram_mib, image.len(), Mode::Direct)
    }

    fn for_ram(cpus: u8, ram_mib: u32, image_len: usize, mode: Mode) -> io::Result<Self> {
        if cpus == 0 || ram_mib == 0 || !ram_mib.is_multiple_of(2) {
            return Err(invalid("expected vCPUs and a positive multiple of 2 MiB"));
        }
        let bytes = ram_mib as usize * MIB;
        let low = bytes.min(LOW_RAM_MAX_SIZE);
        if image_len > low {
            return Err(invalid("EIF exceeds low RAM"));
        }
        let mut regions = vec![Region {
            base: ENCLAVE_RAM_BASE,
            len: low,
        }];
        if bytes > low {
            regions.push(Region {
                base: HIGH_RAM_BASE,
                len: bytes - low,
            });
        }
        Ok(Self {
            mode,
            cpu_ids: vec![0; usize::from(cpus)],
            regions,
        })
    }
}

#[cfg(test)]
fn fixture() -> Vec<u8> {
    let mut image = vec![0; HEADER + 13];
    image[..6].copy_from_slice(b".eif\0\x04");
    #[cfg(target_arch = "x86_64")]
    image[6..8].copy_from_slice(&0x0240u16.to_be_bytes());
    #[cfg(target_arch = "aarch64")]
    image[6..8].copy_from_slice(&0x0241u16.to_be_bytes());
    image[27] = 1;
    image[28..36].copy_from_slice(&HEADER.to_be_bytes());
    image[291] = 1;
    image[HEADER + 11] = 1;
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_above_pci_gap() {
        #[cfg(target_arch = "x86_64")]
        let (base, low_mib, high) = (0, 2048, 0x1_0000_0000);
        #[cfg(target_arch = "aarch64")]
        let (base, low_mib, high) = (0x4000_0000, 1024, 0x4_0000_0000);
        for size in [2, low_mib - 2, low_mib, low_mib + 2, 4096] {
            let plan = Plan::new(1, size, &fixture()).unwrap();
            assert_eq!(plan.cpu_ids, [0]);
            let mut expected = vec![Region {
                base,
                len: size.min(low_mib) as usize * MIB,
            }];
            if size > low_mib {
                expected.push(Region {
                    base: high,
                    len: (size - low_mib) as usize * MIB,
                });
            }
            assert_eq!(plan.regions, expected);
        }
    }

    #[test]
    fn rejects_eif_for_other_architecture() {
        let mut image = fixture();
        image[7] ^= 1;
        assert!(Plan::new(2, 2, &image).is_err());
    }

    #[test]
    fn rejects_unsupported_inputs_before_allocation() {
        let image = fixture();
        for (cpus, ram) in [(0, 2), (1, 0), (1, 3)] {
            assert!(Plan::new(cpus, ram, &image).is_err());
        }
        for len in 0..image.len() {
            assert!(Plan::new(1, 2, &image[..len]).is_err());
        }
        for index in [0, 5, 6, 7, 27, 28, 284, HEADER + 11] {
            let mut bad = image.clone();
            bad[index] = 255;
            assert!(Plan::new(1, 2, &bad).is_err());
        }
    }
}
