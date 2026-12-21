# Nitro Sandbox backend

The Nitro Sandbox backend runs a prebuilt EIF on Linux x86_64 and aarch64
with dedicated or shared CPUs, static memory on node zero and optional virtio devices. It is
separate from the classic `aws-nitro` payload and its vsock application launcher.

## Choosing an isolation mode

Choose the mode when loading the image. Both loaders use the same EIF format.
The backend never retries a confidential launch in direct mode.

| Mode | Rust | C | Parent access |
| --- | --- | --- | --- |
| Direct | `Payload::load_eif` | `krun_payload_load_eif` | The parent can read and modify guest RAM. No attestation. |
| Confidential | `Payload::load_confidential_eif` | `krun_payload_load_confidential_eif` | Each device uses a separate shared device memory buffer (DMB). Guest RAM is private after donation. |

For confidential virtio devices use a guest kernel with the virtio DMB patches
(such as Amazon Linux 2023 kernel 6.18.65-135.196). The driver must report
both `VIRTIO_F_IOMMU_PLATFORM` and `VIRTIO_F_DMB` in the negotiated features.
The platform DMA bit alone does not establish that the guest uses DMB offsets.
By default reserve 16 MiB per attached virtio device from the parent's Nitro pool
in addition to guest RAM and the 2 MiB information page. A sandbox with no
attached devices allocates no DMBs.
The Rust example uses the default. The C example overrides one disk's
buffer size with 32 MiB. For the same override in Rust, replace
`devices.add(disk)` with `devices.add_block_with_dmb(disk, 32)`.
The builder accepts even sizes from 2 to 256 MiB and rejects explicit
sizes in direct mode. In C, check the error from `krun_vmm_builder_build`.

For guest attestation enable the NSM driver (`CONFIG_NSM`) and use
`/dev/nsm` inside the guest. See the [security model](security-model.md).

Use disposable test images on a sandbox-capable EC2 parent.
Snapshots, pause/resume, live reset and hotplug are unsupported.

## Parent driver

The backend uses the Nitro Sandbox ioctls shipped with Amazon Linux 2023
kernel 6.18.65-135.196. A classic Nitro Enclaves device alone is
insufficient. The driver must support the PCIe and virtio flags reported
by `NE_GET_SUPPORTED_FLAGS` and the `NE_CREATE_VM2` launch interface.
An unsupported capability query or missing flags stop the launch before
VM creation.

## Debug output

Debug mode exposes guest serial output to the parent and zeros the PCRs in
confidential attestation documents. Leave it disabled for measured workloads.
For debugging, build the EIF with a serial console (for example,
`console=ttyS0`) and call `builder.nitro_debug_console(Some(output))` or
`krun_vmm_builder_nitro_debug_console(builder, fd)`. The builder takes
ownership of a writable regular file or a nonblocking descriptor. Open
terminals and `/dev/null` with `O_NONBLOCK`. Pass `None` or
`-1` to disable debug mode. The console is output-only. The reader polls
every 100 ms and may lose output when the ring fills or the guest exits.

To verify output, have the guest print a unique marker on its serial
console and check the parent file after shutdown. Disable debug mode before
verifying attestation measurements.

## Choosing a feature

Use `AWS_NITRO_SANDBOX=1` (Cargo feature `aws-nitro-sandbox`) to boot your own
EIF with optional virtio devices. This enables `blk` automatically.
Use `AWS_NITRO=1` (Cargo features `aws-nitro,net`) for the classic
Nitro Enclaves application launcher. Each payload has its own launch path.
The sandbox backend needs no classic enclave launcher or guest agent.

## Rust usage

Enable the libkrun feature `aws-nitro-sandbox` or use `make debug AWS_NITRO_SANDBOX=1`
for the workspace build. Run each sandbox in a
dedicated worker process because `run_and_exit` exits the caller. The Rust
and C examples use confidential mode. For direct mode choose the direct
loader from the table above and use the ordinary device manager `add` method.

```rust
use std::path::Path;
use krun::{BlockDevice, DeviceManager, DiskFormat, NitroSandboxDeviceManager, Payload, SyncMode, VmmBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut disk = BlockDevice::new("data", Path::new("data.raw"), DiskFormat::Raw)?;
    disk.set_sync_mode(SyncMode::Full);
    let mut devices = NitroSandboxDeviceManager::new();
    devices.add(disk);
    let payload = Payload::load_confidential_eif(Path::new("guest.eif"))?;
    let mut builder = VmmBuilder::new();
    builder.payload(payload).devices(devices).vcpus(2)?.ram_mib(1024)?;
    builder.build()?.run_and_exit()?
}
```

Use a trusted v4 EIF for the parent architecture with PCIe and general
virtio capability bits, an EFI-bootable kernel, initramfs and its own command
line. The loader checks image framing and bounds. It does not authenticate
the image. Boot from the initramfs, which must have PCI and virtio-blk
support to use the disk.

| Parent | EFI kernel | EIF flags | Low RAM range | High RAM starts |
| --- | --- | --- | --- | --- |
| x86_64 | `bzImage` | `0x0240` | 0 to 2 GiB | 4 GiB |
| aarch64 (Graviton) | `Image` | `0x0241` | 1 to 2 GiB | 16 GiB |

Build the kernel with `CONFIG_EFI_STUB=y`. The firmware reserves the gap
between low and high RAM for devices. The driver reports the image load
offset relative to the first RAM region. On Graviton the image and its
offset must fit in the first 1 GiB even when the sandbox has more RAM.
With dedicated CPUs the VM creation flags are `0x0242` for direct mode
and `0x0240` for confidential mode. Debug mode is disabled by default.

The payload owns a copy of the EIF. The builder checks RAM fit, device types
and incompatible options. Omit `.devices(...)` to boot without devices.
Call `devices.add(...)` for each device in registration order.

## CPU accounting

Set `builder.nitro_cpu_accounting(true)` or
`krun_vmm_builder_nitro_cpu_accounting(builder, true)` and include bit 12
(`0x1000`) in the EIF flags. This works independently of CPU overcommit.
The builder requires matching flags. The driver must support
`NE_ACCOUNT_VCPU`. Each vCPU registers a host thread named `krun_vcpu N`
after launch. Read its `guest_time` in field 43 of
`/proc/<pid>/task/<tid>/stat`. Accounting does not impose a CPU quota.
To verify attribution, run a CPU-bound task on each guest vCPU and check
that each thread accumulates guest time with and without overcommit.

## Explicit CPU selection

Use `builder.nitro_cpu_ids(&[2, 18])` or
`krun_vmm_builder_nitro_cpu_ids(builder, ids, count)` to select one parent
CPU per vCPU in order. An empty list restores automatic selection on node
zero. CPU ID zero is reserved for automatic selection by the driver.
For dedicated CPUs, select complete cores from the pool, including all SMT
siblings. With overcommit the IDs select NUMA placement only. Memory stays
on node zero.

To check dedicated placement, keep one guest running and request the same
core for a second guest. Verify that the second launch fails and that
selecting a different free core succeeds.

## CPU overcommit

By default the sandbox takes dedicated cores from the parent CPU pool.
To share CPU time with the parent and other sandboxes, call
`builder.nitro_cpu_overcommit(true)` in Rust or
`krun_vmm_builder_nitro_cpu_overcommit(builder, true)` in C before building.
This works in both direct and confidential mode, including diskless guests.

Build the EIF with bit 11 (`0x0800`) added to the flags above, giving
`0x0a40` on x86_64 and `0x0a41` on aarch64. The builder rejects a mismatch
in either direction. The backend requests the same bit at VM creation
and requires driver support. CPU overcommit does not change the memory
reservation. Configure additional sandbox slots on the parent as needed.

## Networking

Build with `AWS_NITRO_SANDBOX=1 NET=1`. Add a standard `NetDevice` to the
sandbox manager with `devices.add(net)`. The guest needs virtio-net and
virtio PCI support. The parent can supply a TAP interface or a Unix
datagram or stream socket using the existing [network backends](networking.md).
The caller configures routing and filtering on the parent.

Confidential guests need a DMB-aware driver. Each interface uses its own
16 MiB buffer by default. Use `devices.add_net_with_dmb(net, size_mib)`
to override it with the same limits as a disk. Traffic is visible to the
parent in both modes.

## Host communication

Use the existing `VsockDevice` to map a guest vsock port to a parent Unix
socket. No network interface is required. For example, given a listening
Unix socket at `/run/service.sock` on the parent, configure the manager
before passing it to the builder.

```rust
let mut vsock = krun::VsockDevice::new(3, krun::TsiFlags::empty())?;
vsock.add_unix_port(8000, Path::new("/run/service.sock"), false);
devices.add(vsock);
```

The guest connects to host CID 2, port 8000 using virtio-vsock. The
configured guest CID (3 above) is independent of the Nitro launch CID.
The guest kernel must support virtio-vsock over PCI. As with networking,
the parent can see the data. In confidential mode the default buffer is
16 MiB. Use `devices.add_vsock_with_dmb(vsock, size_mib)` to override it.
The EIF command line is fixed at build time. If using libkrun's optional
TSI extensions, include the required guest support and command-line
options in the image.

## Storage and lifecycle

Boot from an EIF and select the format of each attached disk with
`BlockDevice::new`. The parent handles raw, QCOW2 and VMDK images through
libkrun's standard block backend. The guest sees virtio-blk devices.
For VMDK, use read-only flat extents. Sparse VMDK images are unsupported.
Use trusted images and coordinate access to all files in each backing chain.
For example, give each sandbox a separate writable QCOW2 overlay over an
immutable base. The sandbox backend does not lock disk images.

Standard block options apply, including direct I/O, parallel reads and sync
mode. Direct I/O depends on the backing filesystem. The default sync mode
honors flushes. `SyncMode::None` disables flush support and can lose data.
Have guests sync and unmount disks before shutdown.

The activation deadline covers all attached devices and defaults to 60 seconds
after VM start. `set_activation_timeout_ms(0)` disables that deadline.
Termination before all devices have negotiated is an error. Linux resets
devices individually at poweroff. The backend stops each reset worker and
allows the remaining disks to flush. `set_poweroff_timeout_ms` sets the grace
period from the first reset, defaulting to five seconds. Zero rejects a reset
immediately. Neither setting limits overall execution time.

Startup failures return `StartError`. After launch, event loop failure exits
the worker with status 1. Normal VM termination exits with status 0. The
driver cannot report guest application success. Verify results through an
application-specific receipt. See [host isolation](security-model.md).

## C bindings

Build with `make AWS_NITRO_SANDBOX=1` and define
`KRUN_CFG_FEATURE_AWS_NITRO_SANDBOX` before including `libkrun.h`.
The manager consumes the block device. The builder consumes the manager
and the payload. Set CPU count and RAM on the builder before building.

```c
#define KRUN_CFG_FEATURE_AWS_NITRO_SANDBOX
#include <libkrun.h>

bool configure_sandbox(KrunVmmBuilder builder, KrunError *error)
{
    KrunPayload payload = krun_payload_load_confidential_eif(KRUN_PATH("guest.eif"), error);
    if (!payload)
        return false;
    KrunBlockDevice disk = krun_block_device_new(
        KRUN_STR("data"), KRUN_PATH("data.raw"), KRUN_DISK_FORMAT_RAW, error);
    if (!disk) {
        krun_payload_destroy(payload);
        return false;
    }
    KrunNitroSandboxDeviceManager devices = krun_nitro_sandbox_device_manager_new();
    krun_nitro_sandbox_device_manager_add_block_with_dmb(devices, disk, 32);
    krun_vmm_builder_devices(builder, devices);
    krun_vmm_builder_payload(builder, payload);
    return true;
}
```

On failure, inspect the error and release it with `krun_error_destroy`.

## Verification

1. Run `tests/nitro-sandbox-offline.sh` with Rust and cached dependencies
   for `libc` and `vm-memory`.
   It compiles the source modules directly in a temporary package and runs
   Clippy when installed. The recorder uses memory-backed files to check
   mapping cleanup on failure. It also checks request order, image placement
   at a nonzero offset and routing of driver-assigned interrupt vectors.
   Other tests cover EIF bounds, the PCI hole, device records,
   duplicate signals, reset and early termination. This excludes the builder
   and actual libkrun device worker.
2. With the full workspace dependencies available, run
   `cargo test --offline -p libkrun --features aws-nitro-sandbox,net,ffi --lib api::sandbox`
   and `cargo test --offline -p krun-devices --features blk queue_events`.
   The API tests cover payload validation, manager selection and disk formats.
   The runtime test submits a write and flush to the same block worker,
   then reattaches the disk read-only, checks write rejection and reads back
   the original bytes. A simulated info page tests two devices by UID.
3. On a supported parent, record the driver version, free slots, CPU pool
   and reserved contiguous memory. Use Firecracker as a control with the
   same EIF and hardware settings in each mode. Test diskless boot and shutdown first.
   On Graviton test both 1024 and 1026 MiB to exercise the first split
   above the low RAM limit. On x86_64 use 2048 and 2050 MiB.
   Next, have guest A write a fresh marker, fsync, unmount and power off.
   Have guest B verify it after reattaching the disk. Check a fresh disk as
   a negative control. Compare resource counters after repeated launches,
   startup failures and forced stops. In confidential mode check that the
   guest binds a DMB per device and can request an NSM attestation document.
   Verify the document and expected EIF measurements outside the parent.
   In both modes exchange frames in both directions over a TAP interface or
   a Unix socket. Check that the guest reports the expected DMB size for
   each confidential interface and that the parent recovers the memory.
   For vsock, send a fresh challenge from the guest to a mapped Unix
   socket and verify the reply inside the guest without a network interface.
   In direct mode check that the guest has no NSM. Treat an exit code alone as inconclusive.

## Firecracker reference

The reference checkout is Firecracker at
`102366d22f68a2005a5b48159d8199935070743f` (Apache-2.0). The source paths
below are relative to its `src/vmm/src` directory. Firecracker is a design
and ABI reference. The backend runs inside libkrun and has no Firecracker
runtime dependency.

| Firecracker source | libkrun implementation under `src/libkrun/src/api/sandbox` |
| --- | --- |
| `nitro_enclave/ne_ioctl.rs`, `enclave_builder.rs` in the same directory | `driver.rs` uses the same driver requests, mode flags and launch sequence. |
| `nitro_enclave/eif.rs`, `nitro_enclave/enclave_vm.rs` | `mod.rs` checks prebuilt section boundaries and splits low and high RAM at the PCI hole. |
| `nitro_enclave/info_page.rs` | `transport.rs` uses volatile reads for the header, directory entries and matching device record. |
| `devices/virtio/transport/nitro_enclave.rs` | `transport.rs` registers kick, call and info events. `events.rs` waits for DRIVER_OK and handles shutdown resets. |
| `device_manager/nitro_enclave.rs` | `runtime.rs` registers separate kick and completion events for each queue and stops device workers before releasing RAM. |
