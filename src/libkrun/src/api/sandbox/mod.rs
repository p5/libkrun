// SPDX-License-Identifier: Apache-2.0
//! Direct-mode Nitro Sandboxes on Linux x86_64.

#[cfg(feature = "aws-nitro-sandbox")]
pub(crate) mod config;
mod driver;
mod events;
#[cfg(all(
    feature = "aws-nitro-sandbox",
    target_os = "linux",
    target_arch = "x86_64"
))]
pub(crate) mod runtime;
mod transport;
use std::io::{self, Error, ErrorKind};

const MIB: usize = 1 << 20;
const LOW_LIMIT: usize = 2048 * MIB;
const HIGH_BASE: usize = 4096 * MIB;
const PCIE_VIRTIO: u16 = (1 << 6) | (1 << 9);
const HEADER: usize = 548;

fn invalid(reason: &'static str) -> Error {
    Error::new(ErrorKind::InvalidInput, reason)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    base: usize,
    len: usize,
}

struct Plan {
    cpus: u8,
    regions: Vec<Region>,
}

fn validate_image(image: &[u8]) -> io::Result<()> {
    if image.len() < HEADER
        || &image[..6] != b".eif\0\x04"
        || image[6..8] != PCIE_VIRTIO.to_be_bytes()
    {
        return Err(invalid("expected a x86_64 v4 PCIe virtio EIF"));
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
        Self::for_ram(cpus, ram_mib, image.len())
    }

    fn for_ram(cpus: u8, ram_mib: u32, image_len: usize) -> io::Result<Self> {
        if cpus == 0 || ram_mib == 0 || !ram_mib.is_multiple_of(2) {
            return Err(invalid("expected vCPUs and a positive multiple of 2 MiB"));
        }
        let bytes = ram_mib as usize * MIB;
        let low = bytes.min(LOW_LIMIT);
        if image_len > low {
            return Err(invalid("EIF exceeds low RAM"));
        }
        let mut regions = vec![Region { base: 0, len: low }];
        if bytes > low {
            regions.push(Region {
                base: HIGH_BASE,
                len: bytes - low,
            });
        }
        Ok(Self { cpus, regions })
    }
}

#[cfg(test)]
fn fixture() -> Vec<u8> {
    let mut image = vec![0; HEADER + 13];
    image[..8].copy_from_slice(b".eif\0\x04\x02\x40");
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
        for size in [2, 1024, 2048, 2050, 4096] {
            let plan = Plan::new(2, size, &fixture()).unwrap();
            assert_eq!(plan.cpus, 2);
            assert_eq!(plan.regions[0].len, (size as usize * MIB).min(LOW_LIMIT));
            assert_eq!(plan.regions.len(), if size > 2048 { 2 } else { 1 });
            if size > 2048 {
                assert_eq!(
                    plan.regions[1],
                    Region {
                        base: HIGH_BASE,
                        len: (size as usize - 2048) * MIB
                    }
                );
            }
        }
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
