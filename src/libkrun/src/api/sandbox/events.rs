// SPDX-License-Identifier: Apache-2.0

use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsRawFd, RawFd};
use std::time::{Duration, Instant};

use vm_memory::VolatileSlice;

use super::driver::Machine;
use super::{
    Plan, invalid,
    transport::{Ready, ready},
};

pub(super) trait Workspace {
    fn event(&self) -> RawFd;
    fn backend_event(&self) -> RawFd {
        -1
    }
    fn process_backend(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn buffer_len(&self) -> Option<usize> {
        None
    }
    fn negotiation(&self) -> (u64, u64, &[u16]);
    fn activate(&mut self, queue: &Ready) -> io::Result<()>;
    fn drain(&self) -> io::Result<()>;
}

#[derive(Debug, PartialEq)]
enum Transition {
    Continue,
    Reset,
}

fn update(
    device: &mut impl Workspace,
    active: &mut Option<Ready>,
    plan: &Plan,
    page: VolatileSlice<'_>,
) -> io::Result<Transition> {
    let (uid, offered, max) = device.negotiation();
    let next = ready(page, uid, offered, max, plan, device.buffer_len())?;
    if active.is_some() {
        if next.is_none() {
            return Ok(Transition::Reset);
        }
        if *active != next {
            return Err(invalid("Nitro device reset is unsupported"));
        }
    } else if let Some(queue) = next {
        device.activate(&queue)?;
        *active = Some(queue);
    }
    Ok(Transition::Continue)
}

pub(super) fn run(
    machine: &Machine,
    plan: &Plan,
    devices: Vec<impl Workspace>,
    timeouts: Timeouts,
) -> io::Result<()> {
    machine.with_accounting(|| poll(machine, plan, devices, timeouts))
}

pub(crate) struct Timeouts {
    pub(crate) activation: Option<Duration>,
    pub(crate) poweroff: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            activation: Some(Duration::from_secs(60)),
            poweroff: Duration::from_secs(5),
        }
    }
}

fn poll(
    machine: &Machine,
    plan: &Plan,
    devices: Vec<impl Workspace>,
    timeouts: Timeouts,
) -> io::Result<()> {
    let mut devices: Vec<_> = devices.into_iter().map(|device| (device, None)).collect();
    let mut fds: Vec<_> = std::iter::once(machine.vm.as_raw_fd())
        .chain(
            devices
                .iter()
                .flat_map(|(device, _)| [device.event(), device.backend_event()]),
        )
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let activation = timeouts.activation.map(|limit| Instant::now() + limit);
    let mut poweroff: Option<Instant> = None;
    let mut cursor = 0;
    let mut console = machine.debug_console.as_ref();
    // Machine owns the read-only mapping for the loop. The hypervisor can update it independently.
    let page = unsafe { VolatileSlice::new(machine.info.addr, machine.info.len) };
    loop {
        let waiting = devices.iter().any(|(_, active)| active.is_none());
        let now = Instant::now();
        let activation_deadline = activation.filter(|_| waiting);
        if poweroff.is_some_and(|deadline| now >= deadline) {
            return Err(invalid("Nitro device reset is unsupported"));
        }
        // Retry unpublished records even if the notification preceded the mirror update.
        let retry = (waiting || console.is_some()).then(|| now + Duration::from_millis(100));
        let timeout = [retry, activation_deadline, poweroff]
            .into_iter()
            .flatten()
            .min()
            .map_or(-1, |deadline| {
                let remaining = deadline.saturating_duration_since(now);
                i32::try_from(remaining.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
            });
        let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if count < 0 {
            let error = Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if let Some(output) = &mut console
            && let Err(error) = super::transport::write_console(page, &mut cursor, output)
        {
            log::warn!("Nitro debug output disabled: {error}");
            console = None;
        }
        if activation_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Error::new(
                ErrorKind::TimedOut,
                "waiting for virtio DRIVER_OK",
            ));
        }
        if fds
            .iter()
            .any(|fd| fd.revents & (libc::POLLERR | libc::POLLNVAL) != 0)
            || fds[1..].iter().any(|fd| fd.revents & libc::POLLHUP != 0)
        {
            return Err(Error::other("Nitro descriptor failure"));
        }
        if fds[0].revents != 0 {
            return if waiting {
                Err(Error::other("sandbox stopped before device activation"))
            } else {
                Ok(())
            };
        }
        for i in (0..devices.len()).rev() {
            let (device, active) = &mut devices[i];
            let info = 1 + 2 * i;
            let backend = info + 1;
            if fds[backend].revents != 0 {
                device.process_backend()?;
            }
            if fds[info].revents != 0 {
                device.drain()?;
            } else if active.is_some() {
                continue;
            }
            if update(device, active, plan, page)? == Transition::Reset {
                // Linux resets devices individually at poweroff. Other devices may still need to flush.
                devices.swap_remove(i);
                // Remove the pair in reverse order to match the device swap.
                fds.swap_remove(backend);
                fds.swap_remove(info);
                poweroff.get_or_insert_with(|| Instant::now() + timeouts.poweroff);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;
    #[derive(Default)]
    struct Disk(usize);
    impl Workspace for Disk {
        fn event(&self) -> RawFd {
            -1
        }
        fn negotiation(&self) -> (u64, u64, &[u16]) {
            (0, 1 << 32, &[256])
        }
        fn activate(&mut self, _: &Ready) -> io::Result<()> {
            self.0 += 1;
            Ok(())
        }
        fn drain(&self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn delayed_duplicate_and_reset() {
        let plan = Plan::new(2, 2, &fixture()).unwrap();
        let mut device = Disk::default();
        let mut active = None;
        let mut page = vec![0; 4096];
        update(&mut device, &mut active, &plan, page.as_mut_slice().into()).unwrap();
        assert_eq!(device.0, 0);
        page[..4].copy_from_slice(b"NICS");
        page[8] = 1;
        page[16] = 2;
        page[21] = 1;
        page[24..32].copy_from_slice(&2344u64.to_le_bytes());
        for (i, value) in [(18, 1), (20, 15), (24, 8), (28, 1), (2084, 1)] {
            page[384 + i] = value;
        }
        let base = plan.regions[0].base as u64;
        for (field, offset) in [(32, 0), (40, 256), (48, 512)] {
            let pos = 384 + field;
            page[pos..pos + 8].copy_from_slice(&(base + offset).to_le_bytes());
        }
        for _ in 0..2 {
            update(&mut device, &mut active, &plan, page.as_mut_slice().into()).unwrap();
        }
        assert_eq!(device.0, 1);
        page[384 + 20] = 0;
        assert_eq!(
            update(&mut device, &mut active, &plan, page.as_mut_slice().into()).unwrap(),
            Transition::Reset
        );
        page[384 + 20] = 15;
        page[256] = 1;
        assert!(update(&mut device, &mut active, &plan, page.as_mut_slice().into()).is_err());
    }
}
