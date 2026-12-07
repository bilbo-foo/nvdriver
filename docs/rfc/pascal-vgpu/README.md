# RFC: Pascal (GP102) mediated vGPU via a published paravirt protocol (nvpv)

Submitted on behalf of Entropy Softworks, Inc. Contact: opensource@entropysoftworks.com.
Discussion: see the RFC issue in nvdriver/nvdriver that links to this directory.

## Summary

Pascal GPUs have no SR-IOV, so they cannot be split between VMs with nvdriver's SR-IOV/vGPU path. This RFC proposes a different model for GP102 (and later the GP10x family):

- **Host:** `nvidia_rs` in host mode registers itself as a VFIO mdev parent. Each mdev is one **slice** of the GPU: its own RM client namespace, VRAM partition, BAR1 window, USERD pages and channel IDs. A weighted, work-conserving timeslice scheduler shares the engines between slices. The host owns all page tables. Guests never touch GPU registers.
- **Protocol:** a published, versioned virtio device type, **nvpv**. It carries RM object operations (allocate, free, control, map) under a strict per-field allowlist. Work submission bypasses the host: the guest writes `GPPut` into a per-channel USERD page mapped into the VM.
- **Guest:** a frontend personality of `nvidia_rs` that binds the nvpv device and serves unmodified NVIDIA 580 userspace (CUDA, NVENC/NVDEC, NVML, nvidia-container-toolkit, the Kubernetes device plugin), with its own UVM node.

The design uses no NVIDIA vGPU (GRID) host or guest software and does not reverse-engineer it. The protocol is fully specified here, so either side can be implemented independently.

```
 guest VM                                     host
 +--------------------------------+           +--------------------------------------------+
 | NVIDIA 580 userspace           |           | nvidia_rs (host mode)                      |
 |   (libcuda, NVML, NVENC, ...)  |           |   VFIO mdev parent, one mdev per slice     |
 |            | ioctls            |           |   nvpv device model + allowlist            |
 | nvidia_rs (guest frontend) ----+-- nvpv -->|   slice namespaces, scheduler, recovery    |
 |   virtio driver, own UVM node  | virtqueues|            | HostRm (H7, asked of upstream) |
 |            | GPPut writes      |           |   nvdriver RM  ---------------->  GP102    |
 +------------+-------------------+           +--------------------------------------------+
              +--- BAR2 slot page (USERD) and BAR4 VRAM window, mapped directly ---+
```

## Documents

| Document | Content |
|---|---|
| [`nvpv-protocol.md`](nvpv-protocol.md) | nvpv v1: PCI identity, virtio layout, messages, allowlist, errors, reset, threat model, conformance tests |
| [`mdev-host.md`](mdev-host.md) | Host VFIO mdev parent: lifecycle, sysfs, VFIO device, scheduler, recovery, slice-cycle contract, tests |
| [`guest-frontend.md`](guest-frontend.md) | Guest frontend: escapes, object tree, controls, memory, events, own UVM node, NVML and Kubernetes surface, tests |
| [`host-rm-api.md`](host-rm-api.md) | The in-kernel host RM API ("H7") we ask maintainers to implement, with a conformance suite |
| [`gp102-cold-post.md`](gp102-cold-post.md) | GP102 cold POST after Secondary Bus Reset (#488) |

Each spec ends with "Review edits" sections from a third-party review. They are normative and override earlier text they name.

## What we ask of maintainers

1. **The host RM API (H7, with H11).** The mdev host must drive RM on behalf of a slice: owner-tagged domains with user privilege, arena and USERD-page placement, BAR1 windows, scrub, fault and notification delivery by owner tag, TSG scheduling outside `gpu_nice`, and a DMA kill switch. That is RM-internal work, so [`host-rm-api.md`](host-rm-api.md) specifies the interface and its tests, and asks maintainers to implement it. We supply the in-memory fake and the conformance suite.
2. **Answers to the upstream-only OPEN items** in `host-rm-api.md` §13.
3. **The cold-POST call site.** [`gp102-cold-post.md`](gp102-cold-post.md) RE-24 adds one call line in `kernel/adapter_start.rs`. If maintainers prefer, they add that line themselves.

## Milestones

Specs refer to these milestone numbers.

| ID | Milestone |
|---|---|
| M1 | GP102 bare-metal baseline (upstream work in #332, #358, #545, #433, #524; we test and report) |
| M2 | Pascal NVENC/NVDEC on bare metal |
| M3 | GP102 cold POST after SBR (#488) |
| M4 | nvpv protocol spec v1, allowlist v1, third-party review (done) |
| M5 | Host mdev parent on a fake GPU backend, QEMU harness |
| M6 | Host backend on real RM (needs H7) |
| M7 | Guest frontend with stock 580 userspace |
| M8 | Scheduler, recovery and watchdog, NVENC/NVDEC per slice |
| M9 | Provisioning: modprobe, udev and uevent readiness, slice cycle |
| M10 | Parity campaign and 72 h soak |

## Clean-room provenance

Our contributions follow a clean-room process:

- Specs are written only from public sources, and every spec cites them: NVIDIA's MIT `open-gpu-kernel-modules` headers, NVIDIA `open-gpu-doc`, nouveau, nova-core documentation, envytools, Linux, QEMU, systemd, the OASIS virtio specification and the Kubernetes device plugin.
- Spec authors are separate from implementers. Implementers work from the reviewed specs.
- Nobody on our side decompiles, disassembles or traces NVIDIA's drivers or firmware. NVIDIA ucode in the VBIOS is copied verbatim and never inspected. Only the VBIOS table structures are parsed, as nouveau and envytools do.
- The only observation of NVIDIA software we allow is logging which requests unmodified NVIDIA userspace sends to our own frontend. We never vary our answers to probe its behaviour.
- From nvdriver we use public interfaces only (names, signatures, documentation). We do not read files that contain notes from static analysis of NVIDIA's binaries.
- Each spec was reviewed by a third party before implementation. The reviewers checked the citations against the public sources.

This is stricter than nvdriver's CONTRIBUTING, which allows static analysis of the stock driver. We are not asking the project to change its process. Our policy explains why RM-side work appears here as a request to maintainers rather than as a patch from us.

## Planned PRs

1. GP102 cold POST after SBR (#488). Implementation in hardware testing.
2. Host mdev parent, with the fake backend and the QEMU harness.
3. `FakeHostRm` and the `HostRm` conformance suite.
4. Guest frontend.
5. Provisioning examples (modprobe, udev, systemd units, a reference slice-cycle script).
6. Test harnesses: nvpv conformance driver, fuzzers, hardware acceptance scripts.

Each PR will follow CONTRIBUTING (offline gate, kernel-module hygiene, separate evidence categories) and add a provenance section.

## virtio device ID

nvpv uses provisional virtio device ID 63 (PCI device `1AF4:107F`) with a 32-bit `NVPV` magic in device configuration, so that a future device with that ID cannot bind the wrong driver. We are requesting a permanent ID from the OASIS virtio TC. Switching IDs is a one-constant change on both sides.

## License

These documents are contributed under the MIT License, the same license as nvdriver.
