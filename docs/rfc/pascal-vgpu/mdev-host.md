# nvidia_rs host VFIO mdev parent for GPU slices (specification)

Status: RFC. Reviewed by a third-party clean-room reviewer (2026-12-06): approve with changes. The "Review edits" sections at the end are normative and override any earlier text they name. A second review against the guest frontend (2026-12-07) added edits H-R15..H-R18, also normative. H-R19 came from implementation feedback and was adopted with the host RM API ([`host-rm-api.md`](host-rm-api.md), H7-R6).
Protocol spec (normative for everything the guest sees): [`nvpv-protocol.md`](nvpv-protocol.md) (cited below as **[nvpv §n]**). Overview and provenance: [`README.md`](README.md).

Clean-room statement: written only from the public sources in §14 and our own design. Nothing here is derived from NVIDIA binaries, disassembly, decompiler output, stock-driver traces, or NVIDIA's vGPU software. GPU-internal behaviour that public sources do not settle is marked **OPEN** (§13). Implementers must not resolve an OPEN item from sources outside the clean-room rules (see the README).

Keywords MUST, MUST NOT, SHOULD, MAY as in RFC 2119.

---

## 1. Scope

`nvidia_rs` on the hypervisor owns the physical GPU and, in host mode, registers itself as a VFIO mdev parent. Each mdev is one **slice**: a virtio-pci "nvpv" device for one VM [nvpv §2-§7], backed by an RM client namespace on the host RM, a VRAM partition, a BAR1 window range, a range of channel slots and a pinned-memory budget.

This spec covers: module parameters, parent lifecycle and readiness, mdev types and sysfs, slice creation and teardown, the VFIO device implementation, the per-slice namespace and dispatch, the scheduler, interrupt and event routing, reset and fault recovery, the slice-cycle contract (§9), provisioning, observability, and acceptance tests.

Out of scope: the guest frontend; GPU bring-up itself (including cold POST after SBR, M3/#488, see [`gp102-cold-post.md`](gp102-cold-post.md)); Pascal NVENC/NVDEC enablement on bare metal (M2). Milestones M1-M10 are listed in the README. This spec depends on them: readiness (§3) requires that bring-up completed.

### 1.1 Code layout (per nvdriver CONTRIBUTING: thin C shim, logic in `#![no_std]` Rust)

| Piece | Language | Responsibility |
|---|---|---|
| `kernel-open/nvidia/vgpu_mdev.c` | C | `mdev_register_parent`/`mdev_unregister_parent`, `struct mdev_driver`, `vfio_alloc_device`, `vfio_register_emulated_iommu_dev`, `vfio_device_ops`, `vm_operations_struct` fault handlers, eventfd plumbing, the readiness class device, uevents, sysfs attribute glue |
| `src/nvidia/src/vgpu_host/profile.rs` | Rust | profile table (data) and parameter parsing |
| `.../vgpu_host/parent.rs` | Rust | parent state machine (§3) and arenas |
| `.../vgpu_host/alloc.rs` | Rust | granule allocators for VRAM partitions, BAR1 windows, slot ranges (§5) |
| `.../vgpu_host/slice.rs` | Rust | slice state machine (§6.6) |
| `.../vgpu_host/virtio.rs` | Rust | virtio-pci register model, split-ring reader/writer over a `GuestMem` trait (§6) |
| `.../vgpu_host/codec.rs` | Rust | nvpv message encode/decode [nvpv §8-§11] |
| `.../vgpu_host/dispatch.rs`, `allow.rs` | Rust | validation and execution [nvpv §10-§12, §16.3] |
| `.../vgpu_host/quota.rs` | Rust | per-slice counters and limits |
| `.../vgpu_host/sched.rs` | Rust | timeslice policy, a pure function plus a rebuild driver (§7.4) |
| `.../vgpu_host/events.rs` | Rust | per-slice event FIFO, overflow accounting (§8) |
| `.../vgpu_host/rc.rs` | Rust | fault attribution, channel recovery, escalation (§8.3) |
| `.../vgpu_host/backend.rs` | Rust | the `Backend` trait: the only interface to the host RM. Two implementations: `RmBackend` (real) and `FakeBackend` (tests, §12.3) |

The C shim never interprets nvpv messages; the Rust side never calls kernel APIs directly except through the existing nvdriver adapter pattern.

## 2. Module parameters

| Parameter | Type, default | Meaning |
|---|---|---|
| `pci_target` | existing | Which GPU(s) `nvidia_rs` may own. Host mode applies to targeted GPUs only |
| `vgpu_host` | string, `""` | `""` = off (bare-metal behaviour unchanged). `"1"` = host mode on targeted NVIDIA GPUs. `"fake"` = host mode with `FakeBackend` on a targeted non-NVIDIA PCI device (test harness only, §12.3) |
| `vgpu_profiles` | string, `"3g"` | Comma-separated profile names from the table in §4.1 to register as mdev types |
| `vgpu_host_reserve_mb` | uint, `1024` | VRAM kept outside every slice arena for host objects (§5.1) |
| `vgpu_sched_base_us` | uint, `1000` | Scheduler base timeslice (§7.4). Probe refuses host mode if `vgpu_sched_base_us × 8 > 8000` (Review edit H-R4) |
| `vgpu_preempt_timeout_ms` | uint, `100` | Preemption timeout before a TSG is recovered (§7.4) |
| `unpriv_profiling` | existing | MUST be 0 when `vgpu_host` is set; otherwise probe refuses host mode and logs why |

Host mode MUST also refuse to start (parent stays DOWN, reason in sysfs `vgpu_reason`, §4.3) when `PAGE_SIZE != 4096`, when the kernel lacks `CONFIG_VFIO_MDEV`, or when any opt-in feature listed as hypervisor-unsafe by nvdriver (for example the GP102 boost/PMU work) is enabled.

## 3. Parent lifecycle and readiness

### 3.1 Parent states

```
UNBOUND ─probe─▶ BRINGUP ─ok─▶ ARMING ─ok─▶ READY ─unbind/AER/fatal─▶ DRAINING ─▶ DOWN (driver unbound) or FAILED
                    │             │
                    └──fail──▶ FAILED ◀──fail──┘
```

| State | Meaning | Visible as |
|---|---|---|
| BRINGUP | Normal nvdriver bring-up of the GPU, including cold POST if needed, firmware, runtime engines | PCI uevent `NV_RS_VGPU=starting` |
| ARMING | Host-mode setup: reserve VRAM arena and BAR1 arena (§5.1); run the scrub self-test (§5.4); build the host class list and engine list; register the mdev parent | |
| READY | mdev types exist; slices can be created | readiness device present (§3.2); PCI uevent `NV_RS_VGPU=ready` |
| DRAINING | Readiness device removed, parent being unregistered, slices torn down | PCI uevent `NV_RS_VGPU=down` (planned) or `NV_RS_VGPU=failed` (fatal) |
| FAILED | Bring-up or arming failed, or a GPU-wide fatal error happened; no mdev parent registered | sysfs `vgpu_state = failed`, `vgpu_reason` |
| DOWN | Driver unbound | no `nvidia_rs` attributes |

Order rules:
- `mdev_register_parent()` is called **only** in ARMING, after bring-up has completed and the arenas are reserved. It is never called from a path that can race with bring-up.
- The readiness device (§3.2) is registered **after** `mdev_register_parent()` returned 0, and unregistered **before** `mdev_unregister_parent()` is called.
- On unbind (`nv_rs_remove`): DRAINING → remove readiness device → emit `NV_RS_VGPU=down` → `mdev_unregister_parent()` (the mdev core removes every remaining mdev; for each open slice, the VFIO core calls our `request` op, §6.5, and waits for QEMU to close it) → normal nvdriver teardown.
- On a GPU-wide fatal error (§8.3) or AER `error_detected`: every slice → FAILED [nvpv §13.4], parent → DRAINING with `NV_RS_VGPU=failed`, readiness device removed. The parent stays registered (so open VFIO devices stay valid and can be closed normally) but `get_available` returns 0 and `create` fails with `-ENODEV`. The state becomes FAILED. Recovery is the full SBR cycle (§9), not an in-place restart.

### 3.2 Readiness device (event-driven wait, no polling)

`udevadm wait` waits for a device to exist and be initialised, or to be removed; it cannot wait for a property value (`udevadm(8)`, "udevadm wait", systemd ≥ 251). Readiness is therefore expressed as the **existence of a device**:

- Class `nvidia_rs_vgpu` (registered at module init when `vgpu_host` is set).
- One device per READY GPU, parent = the GPU's `struct pci_dev`, name = the GPU's PCI address, e.g. `/sys/class/nvidia_rs_vgpu/0000:01:00.0`.
- Read-only attributes: `state` (always `ready` while it exists), `profiles` (registered type names, space-separated), `vram_arena_bytes`, `bar1_arena_bytes`.
- It exists exactly while the parent is READY.

The slice-cycle tool (§9) waits with `udevadm wait --timeout=<s> /sys/class/nvidia_rs_vgpu/<bdf>` and, after unbind, `udevadm wait --removed --timeout=<s> /sys/class/nvidia_rs_vgpu/<bdf>`. A udev rule (§10.3) tags the device so it counts as initialised and becomes a systemd device unit.

A device is used rather than an attribute value because `udevadm wait` has no attribute mode. The contract stays event-driven: no journal grep, no polling.

### 3.3 PCI uevents

On every parent state change, `kobject_uevent_env(&pdev->dev.kobj, KOBJ_CHANGE, ...)` with `NV_RS_VGPU=<starting|ready|down|failed>` and `NV_RS_VGPU_REASON=<short token>` for `failed`. These are for monitors and for the recovery rule (§10.3); waiting uses the readiness device.

## 4. mdev types and sysfs

### 4.1 Profiles (data, `profile.rs`)

| Profile | VRAM quota | Slots (= max channels) | Max TSGs | BAR1 window | Max pinned guest RAM | Video | Default weight |
|---|---|---|---|---|---|---|---|
| `3g` | 3 GiB | 128 | 128 | 64 MiB | 4 GiB | yes | 1 |
| `5g` | 5 GiB | 256 | 256 | 96 MiB | 6 GiB | yes | 1 |
| `10g` | 10 GiB | 512 | 512 | 192 MiB | 8 GiB | yes | 1 |

Common limits for all v1 profiles: clients 64, objects 65,536, VA spaces 64, events 4,096, `max_sg_entries` 1,024, `max_params_size` 4,096, `max_req_bytes`/`max_resp_bytes` 65,536, eventq/controlq size 256. Classes exposed: [nvpv §12.1] with `NVPV_F_COMPUTE` and (if "Video" = yes and the host class list has video classes) `NVPV_F_VIDEO`. `NVPV_F_GRAPHICS` never in v1.

The max-pinned numbers are starting values (**OPEN-H1**: measure what CUDA/NVENC workloads pin; pinned pages also count against QEMU's `RLIMIT_MEMLOCK` through VFIO's locked-memory accounting).

Channel counts are further capped by the hardware channel budget the host RM reports; the type's `available_instances` accounts for it (§5.2).

### 4.2 Type sysfs (`/sys/bus/pci/devices/<bdf>/mdev_supported_types/<type>/`)

The mdev core builds the directory name as `"%s-%s", dev_driver_string(parent->dev), sysfs_name` (`drivers/vfio/mdev/mdev_sysfs.c`). The PCI driver's name is `nvidia_rs` (`kernel-open/nvidia/pci_driver.c`), so `sysfs_name = "3g"` gives **`nvidia_rs-3g`**.

| Attribute | Content |
|---|---|
| `create` | (core) write a UUID to create |
| `device_api` | (core, from `mdev_driver.device_api`) `vfio-pci` |
| `available_instances` | `get_available()`, computed from free arenas (§5.2), never a fixed count |
| `name` | `pretty_name`: `nvidia_rs 3g` |
| `description` | `show_description()`: one line, `vram=3072MiB channels=128 window=64MiB pinned=4096MiB video=yes` |
| `devices/` | (core) links to created mdevs |

### 4.3 Parent PCI device attributes (`/sys/bus/pci/devices/<bdf>/`)

| Attribute | Mode | Content |
|---|---|---|
| `vgpu_state` | r | `starting`, `arming`, `ready`, `draining`, `failed`, `off` |
| `vgpu_reason` | r | last failure token, empty if none |
| `vgpu_arena` | r | VRAM and BAR1 arena layout: one line per partition, `<offset> <size> free|<mdev uuid>` |

### 4.4 Slice attributes (`/sys/bus/mdev/devices/<uuid>/nvidia_rs/`, via `mdev_driver.driver.dev_groups`)

| Attribute | Mode | Content |
|---|---|---|
| `state` | r | `created`, `opened`, `live`, `active`, `failed`, `resetting` (§6.6; `active` = nvpv NEGOTIATED) |
| `profile` | r | `3g` |
| `weight` | rw (root) | 1-8, scheduler weight (§7.4), takes effect at the next runlist rebuild (Review edit H-R4) |
| `watchdog_compute_ms`, `watchdog_video_ms` | rw (root) | progress-watchdog budgets (§7.4); 0 = off |
| `vram_quota`, `vram_used` | r | bytes |
| `window_used` | r | BAR1 window bytes mapped |
| `pinned_bytes` | r | guest pages pinned |
| `channels`, `tsgs`, `objects` | r | current counts |
| `resets` | r | slice resets since creation |
| `rc_events` | r | channel recoveries since creation |
| `denials`, `proto_errors`, `bad_bar_access` | r | counters [nvpv §16.4] |
| `last_error` | r | last `nvpv_err` + `nv_status` + message type, as text |

Every `state` change also emits `KOBJ_CHANGE` on the mdev device with `NV_RS_SLICE_STATE=<state>`.

## 5. Arenas, creation and teardown

### 5.1 Arenas (reserved once, in ARMING)

- **VRAM arena:** one contiguous range taken from the host RM's VRAM heap: all free VRAM at ARMING minus `vgpu_host_reserve_mb`. The host RM never allocates its own objects inside it afterwards. Partition granule: 64 MiB.
- **BAR1 arena:** one contiguous range of the host's BAR1 virtual space, minus the host's own needs. Window granule: 64 KiB.
- **Slot arena:** ranges of USERD slot pages. Placement of USERD (VRAM or system memory) is the host RM's choice; what matters is the invariant: **one 4 KiB page per channel, never shared with another slice or the host** [nvpv §10.6].
- **Channel-ID budget:** the hardware channel IDs the host RM can hand out, minus those the host keeps.

If any arena cannot be reserved with room for at least one instance of the smallest registered profile, ARMING fails (`vgpu_reason = arena`).

Whether the 1080 Ti's BAR1 aperture on our lab host is large enough for 3 × 64 MiB windows plus the host's needs is **OPEN-H2** (read the BAR sizes from `lspci -vv` on the lab host; if too small, reduce the profile windows or rely on resizable BAR if the platform offers it).

### 5.2 `available_instances`

For type *t*: the number of additional instances of *t* that could be created right now = min over resources (VRAM partitions of size `quota(t)` fitting first-fit in the free VRAM arena, BAR1 windows, slot ranges, channel IDs). Computed under the parent lock. With only `3g` registered on an 11 GiB card and a 1 GiB host reserve, expected 3 (verified, not assumed: test H-TYPE-2).

### 5.3 Create (`mdev_driver.probe`)

Called by the mdev core after a UUID is written to `create` (VM managers do this at VM start).

1. Parent MUST be READY, else `-ENODEV`.
2. Under the parent lock: reserve a VRAM partition (first fit, lowest address), a BAR1 window, a slot range and a channel-ID budget. If any fails, release the others and return `-ENOSPC`. (The mdev core passes the probe error back to the `create` writer.)
3. Scrub the partition (§5.4). Failure → release, `-EIO`.
4. `vfio_alloc_device()`, initialise slice state CREATED, `vfio_register_emulated_iommu_dev()`.
5. Emit `NV_RS_SLICE_STATE=created`.

Reservation happens at create, never at open, so a slice that exists always starts.

### 5.4 Scrub

The host zero-fills a whole partition with a host-owned copy-engine channel (memset-style transfer) and waits for completion. Scrub happens at create, at every slice reset [nvpv §14.1], and at remove before the partition returns to the free arena. In ARMING, a self-test scrubs one granule after writing a pattern and verifies through a BAR1 read of sampled pages; failure → parent FAILED (`vgpu_reason = scrub`). Scrub time is logged; expected well under a second for 3 GiB (measured in H-HW-3).

### 5.5 Remove (`mdev_driver.remove`)

Called when `1` is written to the mdev's `remove` (the VM manager does this at VM stop) or by parent unregistration.

1. `vfio_unregister_group_dev()` — the VFIO core waits until QEMU has closed the device; close performs the full slice teardown (§6.4).
2. Scrub the partition.
3. Return partition, window, slots and channel budget to the arenas. `vfio_put_device()`.

`remove` never fails for an existing, closed slice.

### 5.6 Concurrency

- One parent mutex protects the arenas. It is never held across RM calls that can wait for the GPU, except the scrub, which runs with the partition already marked "scrubbing" and the mutex dropped.
- Each slice has its own mutex for its object table and quota; the request worker (§6.3) holds it per message.
- Lock order: parent → slice → backend. The interrupt path takes no mutex: it uses an RCU-protected channel→slice table and a per-slice spinlock-protected event FIFO.

## 6. The VFIO device

### 6.1 `VFIO_DEVICE_GET_INFO`

`flags = VFIO_DEVICE_FLAGS_PCI | VFIO_DEVICE_FLAGS_RESET`, `num_regions = VFIO_PCI_NUM_REGIONS` (9), `num_irqs = VFIO_PCI_NUM_IRQS`.

### 6.2 Regions

File offsets: region index `<< 40` (the same convention as `samples/vfio-mdev/mtty.c` and vfio-pci).

| Index | Size | Flags | Backing |
|---|---|---|---|
| `BAR0` | 64 KiB | READ, WRITE | trapped: `read`/`write` ops run the virtio register model [nvpv §3.2] |
| `BAR1`, `BAR3`, `BAR5`, `ROM`, `VGA` | 0 | none | |
| `BAR2` | [nvpv §3.1] | READ, WRITE, MMAP | `mmap` with a fault handler; `read`/`write` also supported (slow path, same page lookup) |
| `BAR4` | [nvpv §3.1] | READ, WRITE, MMAP | as BAR2 |
| `CONFIG` | 4 KiB | READ, WRITE | emulated config space [nvpv §2.2, §3.3] |

Config-space emulation: BAR registers implement size probing (all-ones write returns the size mask) and keep the written address; Command (memory, bus master, INTx disable) and Status (capabilities list, interrupt status) behave per PCI; MSI-X Message Control (enable, function mask) is writable; virtio capability bodies are read-only except the `VIRTIO_PCI_CAP_PCI_CFG` window fields. QEMU emulates the MSI-X table itself (`hw/vfio/pci.c`), so BAR0's table and PBA ranges read 0 and ignore writes on the host side.

### 6.3 Request processing

- A trapped write to the notify address queues the slice's work item; nothing else happens in the trap.
- The work item drains the controlq: reads ring indices and descriptors with `vfio_dma_rw()`, copies the request once [nvpv §16.3], dispatches, writes the response with `vfio_dma_rw()`, updates the used ring, and signals the queue's interrupt. It handles at most 64 requests per pass, then requeues itself.
- The same work item drains the per-slice event FIFO into the eventq.
- Ring memory is not kept pinned in v1 (simplest correct). Pinning ring pages is an allowed optimisation if it respects `dma_unmap` (§6.4).

### 6.4 Device ops

| Op | Behaviour |
|---|---|
| `open_device` | Slice CREATED → OPENED. Allocate the per-slice request/response buffers. Emit state uevent |
| `close_device` | Full teardown [nvpv §14.1 steps 1-8], release eventfds, → CREATED. Never fails |
| `read`/`write` | Dispatch by region index; bounds-check `offset + count` against the region size (overflow-checked); config and BAR0 per §6.2 |
| `mmap` | Only BAR2 and BAR4; requires `VM_SHARED`; checks `vm_pgoff`/length within the region; sets `VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP`; installs the fault handler; BAR2 uncached, BAR4 write-combined page protection |
| fault handler | Looks up the current backing of the faulting page: slot page → its USERD page frame; window page → the BAR1 page frame the window maps to; unmapped → the slice scratch page. Inserts it with `vmf_insert_pfn()` (pattern of `samples/vfio-mdev/mbochs.c`). Never returns SIGBUS for an in-range page |
| revocation | Before any backing change (unmap, free, reset, remove), `unmap_mapping_range()` over the affected range of the device's address space, then change the backing. KVM's mappings follow through its MMU notifier |
| `ioctl` | `GET_INFO`, `GET_REGION_INFO` (or the kernel's `get_region_info_caps` hook on kernels that route it through the core), `GET_IRQ_INFO`, `SET_IRQS`, `RESET`; everything else `-ENOTTY` |
| `dma_unmap(iova, len)` | Find every `MEM_DESCRIBE` object with a page in `[iova, iova+len)`. For each: remove GPU mappings, invalidate TLBs, preempt the affected slice TSGs and wait, unpin all its pages, mark revoked, queue `EV_MEM_REVOKED` [nvpv §10.3, R-10]. MUST complete before returning: VFIO requires the driver to unpin in this callback, and type1 `BUG_ON`s after 10 retries. The callback cannot fail (Review edit H-R2) |
| `request(count)` | Signal the REQ eventfd if set (QEMU then asks the guest to release the device); log with `count` |
| `RESET` ioctl | [nvpv §14.2] |

Guest pages are pinned with `vfio_pin_pages()` in batches of at most `VFIO_PIN_PAGES_MAX_ENTRIES`, and DMA-mapped for the physical GPU with the GPU's DMA API (the GPU is a normal host DMA master). They are counted against the slice's pinned budget.

### 6.5 Interrupts (`GET_IRQ_INFO` / `SET_IRQS`)

| Index | Count | Flags |
|---|---|---|
| `INTX` | 1 | `EVENTFD | MASKABLE | AUTOMASKED` |
| `MSI` | 0 | |
| `MSIX` | 3 | `EVENTFD | NORESIZE` |
| `ERR` | 0 | |
| `REQ` | 1 | `EVENTFD` |

`SET_IRQS`: `ACTION_TRIGGER` with `DATA_EVENTFD` installs/removes eventfds (fd -1 removes); `DATA_NONE`/`DATA_BOOL` triggers fire the interrupt for testing; INTx `MASK`/`UNMASK` per VFIO semantics (auto-masked on assertion, unmasked by the user after the guest's ISR read). Signalling uses `eventfd_signal()`, safe from the work item.

### 6.6 Slice state machine (host view)

```
CREATED ─open─▶ OPENED ─DRIVER_OK─▶ LIVE ─HELLO ok─▶ ACTIVE
   ▲              │ ▲                 │                │
   └──close───────┘ └──── reset done ◀┴── RESETTING ◀──┤ (reset from any of OPENED/LIVE/ACTIVE/FAILED)
                                          FAILED ◀─────┘ (transport violation, host-side failure, GPU fatal)
```

`OPENED`, `LIVE`, `ACTIVE`, `FAILED`, `RESETTING` correspond to nvpv RESET/CONFIGURING, LIVE, NEGOTIATED, FAILED, RESETTING [nvpv §7.2]. Every transition is a unit-tested pure function in `slice.rs`; the test enumerates all (state, event) pairs including illegal ones (which must leave state unchanged and log).

## 7. Namespace, dispatch and scheduling

### 7.1 Per-slice RM client namespace

- Every guest client [nvpv §10.8] becomes one host RM client created through nvdriver's in-kernel RM API (not through a file descriptor). It is an **unprivileged user client**: the host RM's own privilege checks apply on top of the allowlist (defence in depth).
- Each host client carries an owner tag = slice id. Every channel, TSG and memory object created under it inherits the tag. The tag is what interrupt routing, fault attribution, the scheduler and teardown use.
- The slice object table maps `(guest client, guest handle)` to `(host client, host handle, class, parent, charged bytes, flags)`. It is the only lookup path for guest handles.

### 7.2 Dispatch

`dispatch.rs` implements [nvpv §10-§12] and the checklist [nvpv §16.3] on top of the `Backend` trait. The trait exposes only what the protocol needs: create/free client, alloc/free object with params, control with params, describe system memory from pinned page frames, map/unmap GPU VA, map/unmap BAR1 window ranges, query class list and engines, set TSG timeslice/interleave, preempt TSG with timeout, read channel progress (`GPGet`/`GPPut` from USERD), scrub range, register event callbacks, and register a fault/notification sink. `RmBackend` implements it with nvdriver's existing RM entry points (used by public signature only); `FakeBackend` implements it in memory (§12.3).

VRAM charging [nvpv §10.4]: every backend allocation made for a slice, explicit or implicit, comes from the slice's partition allocator. The backend MUST report the bytes actually consumed so that `vram_used` is exact. An implicit allocation that does not go through the partition is a bug caught by test H-MEM-2.

### 7.3 Interaction with `gpu_nice`

`gpu_nice.rs` maps host process `nice` onto TSG timeslice and interleave (`docs/GPU_NICE.md`). Slice-owned TSGs MUST be excluded from it (otherwise the QEMU process's `nice` would override the slice scheduler). The slice scheduler is the only writer of timeslice and interleave for tagged TSGs.

### 7.4 Weighted work-conserving timeslice scheduler

Levers (all exist in the public RM API and in `gpu_nice.rs`): per-TSG timeslice (`NVA06C_CTRL_CMD_SET_TIMESLICE`), per-TSG interleave level (`NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL`), TSG preempt (`NVA06C_CTRL_CMD_PREEMPT`), and preemption mode (`NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE`). The host applies them on its own handles for slice TSGs.

Policy, evaluated per engine runlist *r* at every rebuild:
- `w(s)` = slice weight (sysfs, default from profile).
- `n(s,r)` = number of slice *s* TSGs currently bound to runlist *r* (v1 counts bound TSGs; see the limitation below).
- `k(s,r) = min(n(s,r), floor(base × w(s) / 256 µs))` TSGs of slice *s* are placed on runlist *r* in this rotation period; if `n > k`, the set rotates every 100 ms (round-robin over the slice's TSGs).
- Each placed TSG gets `timeslice = clamp(base × w(s) / k(s,r), 256 µs, 8 ms)`, `base = vgpu_sched_base_us`.
- Interleave level MEDIUM for every slice TSG.
- When a rebuild lowers a running TSG's timeslice, the host preempts it (non-blocking).
- Preemption mode: compute TSGs CILP where the host supports it, else WFI; the host never sets a mode that disables preemption. Guests cannot change it except within that set [nvpv §12.2].

Properties:
- **Proportional share among busy slices:** per round, slice *s* gets about `base × w(s)` µs on each runlist, independent of how many TSGs it creates (the cap `k` stops a slice from buying share with TSG count).
- **Work-conserving:** an idle TSG (no pending work) does not hold the engine, so a busy slice uses the whole GPU when others are idle. That the GPU's runlist arbitration skips TSGs with no pending work is the expected hardware behaviour but is **not stated in a public source we have**; it is **OPEN-H3** and is measured by test H-SCHED-2.
- **Known v1 limitation:** a slice with many *idle* bound TSGs gets a smaller timeslice per busy TSG, because `n` counts bound TSGs. Refining `n` to "TSGs with pending work" (e.g. from `GPGet != GPPut` sampled at rotation time) is **OPEN-H4**; it must be justified by measurement.

Triggers for a rebuild: TSG bind/unbind of any slice, weight change, rotation tick (only while some slice has `n > k`), slice reset.

Watchdog and preemption timeout:
- **Preemption timeout (mandatory, protects other slices):** a host-initiated preempt that does not complete within `vgpu_preempt_timeout_ms` → recover that TSG with `NVPV_RC_PREEMPT_TIMEOUT` [nvpv §13.2]. If recovery itself fails → GPU-wide escalation (§8.3).
- **Progress watchdog (per slice, sysfs `watchdog_compute_ms` default 10000, `watchdog_video_ms` default 2000, 0 = off):** sampled every 1 s; a channel with `GPPut != GPGet` whose `GPGet` has not moved for longer than the budget → `NVPV_RC_WATCHDOG`. Note that a long single kernel shows no `GPGet` movement; the compute default is therefore generous and the watchdog can be disabled per slice.

`sched.rs` is a pure function `(slices, weights, bound TSGs, rotation index, params) → per-TSG (timeslice, interleave, placed)`, unit-tested with the cases in §12.1.

## 8. Interrupts, events and recovery

### 8.1 Routing

The physical GPU interrupt stays with the host and with nvdriver's existing interrupt handling. Host mode adds a routing step after decoding:
- notification for a channel or engine → owner tag of the channel → that slice's event objects bound to it → `EV_NOTIFY` into the slice's event FIFO;
- RM event callbacks registered for `EVENT_ALLOC` objects → `EV_NOTIFY` with the cookie;
- channel error or MMU fault attributed to a tagged channel/TSG → §8.2;
- anything without a slice owner → host handling as on bare metal.

The routing table (channel → slice) is RCU-protected and updated on channel alloc/free. No guest action can mask, acknowledge or delay the physical interrupt: guests only see their eventfds.

### 8.2 Per-slice fault recovery

For a fault attributed to slice *s*: stop and remove the TSG from its runlist, mark its channels errored, write the error notifier if bound, post `EV_CHANNEL_ERROR`, bump `rc_events`. Other TSGs of *s* and all other slices keep running; no runlist except the affected one is touched, and that one only to remove the TSG.

Slice-level failure (*s* only → FAILED) [nvpv §13.4]: undo failure, an attributed fault inside slice-owned state that channel recovery cannot clear, partition scrub failure. The slice's TSGs are removed; other slices continue. Recovery: the guest resets the device, or the VM restarts (close → reopen).

### 8.3 GPU-wide escalation

Triggers: an unattributable fault, a fault in host-owned engine state, a failed recovery after a preemption timeout, AER `error_detected`, the GPU falling off the bus, or a host RM fatal status. Actions: every slice → FAILED; parent → DRAINING → FAILED with `NV_RS_VGPU=failed`; readiness device removed. The host does not try an in-place GPU reset; recovery is the SBR cycle (§9), started by the recovery rule (§10.3) or by the periodic check (§9.3).

### 8.4 Per-slice reset leaves other slices running

[nvpv §14] steps run only on slice *s*'s objects, mappings, pins and partition. Required evidence: test H-RST-3 (reset A under load in B and C, B and C within 10% throughput, zero errors).

## 9. The slice cycle contract

A host deployment needs one operation that takes every slice of a GPU down, resets the GPU and brings the slices back. It is used after a GPU-wide failure (§8.3), at boot, and whenever a wanted slice VM has stopped. We call it the **slice cycle**. It is host tooling outside nvdriver (a script or service driven by the VM manager). This section specifies what the kernel side offers it and what one cycle must do, so that any VM manager can implement it.

### 9.1 Contract

- The deployment keeps a list of **wanted** slice VMs (VMs configured with an mdev of this GPU and marked to run).
- A cycle stops those VMs, removes leftover mdevs, unbinds the GPU from `nvidia_rs`, performs a Secondary Bus Reset of the GPU's upstream bridge, rebinds, waits for readiness and starts the wanted VMs again.
- Cycles are serialised per GPU with a lock, bounded in time, and retried at most once.
- VM configurations name the mdev type `nvidia_rs-<profile>` (e.g. `nvidia_rs-3g`). Tooling that validates mdev type names must accept `_`.

### 9.2 Steps of one cycle (`cycle_once`)

| Step | Action | Wait / check |
|---|---|---|
| Down | Stop every wanted slice VM; VM managers usually remove their mdevs at stop. Also stop any other running VM that holds an mdev of this GPU (Review edit H-R6) | VM manager reports the VMs stopped |
| Leftovers | For each mdev under the GPU: `echo 1 > /sys/bus/mdev/devices/<uuid>/remove` | each write returns 0 |
| Unbind | `echo <bdf> > /sys/bus/pci/drivers/nvidia_rs/unbind` | `udevadm wait --removed --timeout=$READY_TIMEOUT /sys/class/nvidia_rs_vgpu/<bdf>` (returns at once if already gone); then the GPU has no driver |
| Reset | `echo 1 > /sys/bus/pci/devices/<bridge>/reset_subordinate` | write returns 0 |
| Up | `echo <bdf> > /sys/bus/pci/drivers/nvidia_rs/bind` | `udevadm wait --timeout=$READY_TIMEOUT /sys/class/nvidia_rs_vgpu/<bdf>`; on timeout read `vgpu_state`/`vgpu_reason` into the log and fail the attempt |
| Start | Start every wanted slice VM (the lock file descriptor is not inherited by the VMs) | the VM manager returns after QEMU opened the device |
| Success | For each started VM's mdev: `nvidia_rs/state` ∈ {`opened`, `live`, `active`} immediately after the start returned | report "n of N slices started" |

`opened` means the host side is ready and QEMU holds the device. Whether the guest driver reaches `active` is the guest's business and is logged, not gated: a guest without the frontend installed must not make the host cycle fail. (Gating on `active` is a later option for a deployment; it would change the meaning of "success".)

`nvidia_rs` stays loaded across cycles; only the GPU's binding changes, so other GPUs are unaffected. The readiness timeout defaults to 180 s (bring-up including cold POST; to be tightened from M3 measurements).

### 9.3 Periodic check

Besides "a wanted slice VM stopped for longer than a grace period", the deployment's periodic check also cycles when `vgpu_state` reads `failed` and at least one wanted slice exists. This is the backstop if the recovery rule (§10.3) did not fire. It reads one sysfs file per timer tick; it adds no polling loop in the kernel.

### 9.4 Boot

At host boot the module loads (autoload only after the lab soak), probes the targeted GPU and arms. A boot-time cycle that runs before VMs autostart finds wanted VMs not running, which is always the case at boot, so the boot path is a full cycle including the readiness wait.

## 10. Provisioning (host; declarative and idempotent, no hand edits)

### 10.1 Files

| Path | Content |
|---|---|
| `/etc/modprobe.d/nvidia-rs.conf` | `blacklist nvidia`, `blacklist nouveau`, `options nvidia_rs pci_target=0000:01:00.0 vgpu_host=1 vgpu_profiles=3g unpriv_profiling=0` |
| `/etc/modules-load.d/nvidia-rs.conf` | `nvidia_rs`, installed only after the lab soak passes |
| `/lib/firmware/nvidia-rs/<release>/gp10x.fw` | nvdriver's existing firmware pack, unchanged |
| `/etc/udev/rules.d/70-nvidia-rs-vgpu.rules` | §10.3 |
| `/etc/systemd/system/nvidia-rs-slice-recover.service` | §10.4 |
| the slice-cycle tool and its configuration | §9 (GPU address, readiness timeout, wanted VMs) |

### 10.2 No hacks

No LD_PRELOAD, no kprobes/ftrace hooks, no `insmod` of side modules, no polling of the journal, no daemons, no usermode helpers from the kernel. The kernel signals state through sysfs, a class device and uevents; udev and systemd react.

### 10.3 udev rules

```
# 70-nvidia-rs-vgpu.rules
# Readiness device: tag so udev marks it initialised and systemd creates a device unit.
SUBSYSTEM=="nvidia_rs_vgpu", ACTION=="add", TAG+="systemd"
# GPU-wide failure: start the recovery cycle (short, non-blocking hand-off to systemd).
SUBSYSTEM=="pci", ACTION=="change", DRIVER=="nvidia_rs", ENV{NV_RS_VGPU}=="failed", RUN+="/usr/bin/systemctl --no-block start nvidia-rs-slice-recover.service"
```

`RUN+=` with `systemctl --no-block` returns immediately and leaves the work to systemd, which is the supported way to start long work from a rule. If a deployment prefers not to use `RUN+=`, §9.3 alone recovers within one timer period plus a cycle.

### 10.4 Recovery unit

```
[Unit]
Description=Recover nvidia_rs GPU slices after a GPU-wide failure (slice cycle)

StartLimitIntervalSec=1h
StartLimitBurst=3

[Service]
Type=oneshot
TimeoutStartSec=30min
ExecStart=/usr/local/sbin/slice-cycle cycle
```

(`slice-cycle` stands for the deployment's cycle tool. `StartLimit*`/`TimeoutStartSec` added by Review edit H-R7.)

The tool's lock makes concurrent periodic, boot and recovery runs safe (the loser logs "another cycle is running" and exits 0).

### 10.5 VM managers

VM managers that support mediated devices create and remove mdev instances themselves at VM start and stop, through `mdev_supported_types/<type>/create` and the mdev's `remove`. No mdevctl and no extra unit are needed. The VM configuration names the parent GPU's PCI address and the type `nvidia_rs-3g`.

## 11. Observability

- sysfs as in §4.3-§4.4; counters never reset except by mdev removal.
- Kernel log: one line per parent state change, per slice state change, per RC event (slice uuid, rc_type, engine, fault VA), per escalation; denials and protocol errors rate-limited to one line per slice per second.
- Uevents: §3.3, §4.4.
- No new procfs files; `gpu_nice`'s `/proc/driver/nvidia/gpu-prio` lists slice TSGs as "slice <uuid>" (read-only) so operators can see them.

## 12. Acceptance tests

### 12.1 Unit and property tests (`cargo test`, host-side Rust, in the repo's style including seeded fuzz scaled by `NV_RS_FUZZ_ITERS`)

- U-PROF-1: profile table parses; unknown profile in `vgpu_profiles` → module refuses host mode with a clear reason.
- U-ALLOC-1: partition/window/slot allocators: exhaustion, release, first-fit order, fragmentation after random create/remove sequences (property: no overlap, free+used = arena).
- U-AVAIL-1: `available_instances` equals the number of successful creates that follow, for random arena states.
- U-SLICE-1: every (state, event) pair of §6.6.
- U-SCHED-1: `sched.rs`: equal weights → equal per-slice share per round; weights 2:1 → 2:1; a slice with 100 TSGs gets no more than its share (cap `k`); clamps; rotation covers every TSG within `ceil(n/k)` periods.
- U-RING-1: split-ring reader against malformed rings (all §13.3 cases of [nvpv]) → transport violation, never a panic.
- U-CODEC-1: all nvpv message codecs round-trip; every truncation/extension by one byte rejected; [nvpv §9.1] vector decodes.
- U-ALLOW-1: every allowlist record: fields cover the struct exactly once; output treatments present for all OUT fields.
- U-QUOTA-1: counters return to zero after random alloc/free/reset sequences.

### 12.2 Kernel gate

nvdriver's `check_kernel_module.py` (GOT, no SIMD, ≤ 1 KiB stack, IBT) on every PR; `make modules` against the supported host kernels and the guest kernels.

### 12.3 QEMU harness with a fake GPU backend (x86_64 CI runners; no GPU)

Layout:
- **L1 (host under test):** QEMU/KVM x86_64, q35, a `pcie-root-port` with QEMU's `edu` device behind it (the "fake GPU"; a real PCI function with a bridge that supports `reset_subordinate`). Kernel: the CI kernel with `CONFIG_VFIO`, `CONFIG_VFIO_MDEV`, plus variant builds with KASAN, kmemleak, lockdep, UBSAN. `nvidia_rs` loaded with `vgpu_host=fake pci_target=<edu bdf>`; the EDU device is bound through `driver_override`. In fake mode, probe never touches GPU bring-up; `FakeBackend` provides VRAM (kernel memory exposed through BAR4 faults), a slot page per channel, a channel executor thread, events and fault injection. Because the parent is a PCI device bound to the driver named `nvidia_rs`, type names are the real ones (`nvidia_rs-3g`).
- **L2 (guest):** QEMU inside L1 (KVM if the runner allows nested virtualisation, otherwise TCG) with `-device vfio-pci,sysfsdev=/sys/bus/mdev/devices/<uuid>`. Guest kernel with a test virtio driver `nvpv-test` (in `tests/`, drives conformance traffic including malformed rings) and, from M7 on, the frontend ([`guest-frontend.md`](guest-frontend.md)).
- **FakeBackend channel executor:** executes GPFIFO entries pointing at pushbuffers in slice memory. It understands a minimal method subset defined from public class headers: semaphore release on the channel class (`clc06f.h`) and a linear copy on the copy class (`clc0b5.h`). Anything else → `NVPV_RC_GPFIFO_ERROR`. Fault injection hooks: MMU fault at a VA, engine exception, hang (never completes, ignores preempt), slow preempt.

Suites:
- H-TYPE-1: types listed with exact names and attributes; `device_api` = `vfio-pci`; description format.
- H-TYPE-2: `available_instances` = 3 for `3g` on a fake 11 GiB arena with 1 GiB reserve; after 1 create = 2; after remove = 3.
- H-LIFE-1: VM-manager-style create (UUID → `create`), QEMU start, QEMU stop, `remove`: 1,000 cycles, no leak (kmemleak clean, arenas back to initial layout, pinned pages 0).
- H-LIFE-2: create beyond capacity → `-ENOSPC` from the `create` write; parent not READY → `-ENODEV`.
- H-VFIO-1: `GET_INFO`, every `GET_REGION_INFO`, `GET_IRQ_INFO` values per §6.
- H-VFIO-2: L2 sees the PCI identity, BARs and caps of [nvpv §2-§3]; Linux virtio core binds `nvpv-test`.
- H-VFIO-3: MSI-X: each vector fires the right eventfd; INTx path with MSI-X disabled; REQ eventfd fires on parent unregistration with an open device.
- H-MMAP-1: mmap rejects private mappings, out-of-range offsets, oversize lengths.
- H-MMAP-2: revocation: map window page, unmap via protocol → L2 reads scratch; reset/close → all BAR2/BAR4 pages scratch; `mmap` after reset works.
- H-DMA-1: guest memory unplug (QEMU `object_del` of a memory backend or balloon in L2) on a described range → `dma_unmap` → `EV_MEM_REVOKED`, pins released, no KASAN report.
- H-CONF: the full [nvpv §17] conformance list against the fake backend.
- H-FUZZ-1: [nvpv C-SEC-1/2] for 24 h per KASAN build; no panic, no splat, no leak.
- H-MULTI-1: 3 slices, each running a copy + semaphore workload concurrently; each sees only its own memory; teardown of one does not disturb the others.
- H-RST-1..3: reset in every slice state; reset under load in a neighbour (fake timing).
- H-SCHED-1: with the fake backend's simulated runlist (timeslice-honouring round robin), measured shares match weights within 5%.
- H-PARENT-1: parent state machine: unbind with no slices; unbind with open slices (REQ path, unbind completes after L2 QEMU exits); AER injection (`aer_inject` or the fake backend's fatal hook) → all slices FAILED, `NV_RS_VGPU=failed`, readiness device removed.
- H-READY-1: readiness device appears only after the types exist and disappears before they go; `udevadm wait` and `udevadm wait --removed` return promptly in both directions.
- H-CYCLE-1 (contract): run a reference slice-cycle script (§9) in L1 against a stub VM manager and a VM-config fixture (wanted and not-wanted VMs, `nvidia_rs-3g` mdevs, locks): boot-time cycle, `cycle`, periodic check (grace), lock contention, the retry path, `failed` state → recovery unit runs. The SBR is real (on the EDU device's root port).
- H-IDEMP-1: apply the provisioning (§10) twice to an L1 image: the second run reports no changes.

### 12.4 Hardware lab (our GP102 lab host; bounded commands, kernel log streamed to disk, no autoload until the soak passes)

- H-HW-1: bring-up → READY → 3 × `3g` created; `available_instances` 3/2/1/0.
- H-HW-2: three L2 slice VMs: test client in each allocates, maps, runs a copy-engine job and a compute job concurrently (M6).
- H-HW-3: scrub timing per 3 GiB partition; scrub verification by reading the partition through BAR4 in a fresh slice.
- H-HW-4: isolation negatives: window read outside range, foreign GPA map, over-quota allocation, hung channel, MMU fault — each contained and attributed, others unaffected.
- H-HW-5: preemption: a non-terminating kernel in A; B's encode fps within 10% of solo; A's channel recovered within the preemption timeout or watchdog budget.
- H-SCHED-2 (OPEN-H3): one busy slice alone gets ≥ 95% of its solo throughput while two others are allocated but idle.
- H-HW-6: 100 slice cycles (§9), 100% success; per-cycle time ≤ 2 min.
- H-HW-7: 50 × single-VM reboot (VFIO reset path) without a cycle, neighbours unaffected.
- H-HW-8: 72 h soak, mixed encode + CUDA in 3 slices: 0 host hang, 0 unattributed fault, counters consistent.

## 13. OPEN items

| ID | Item | Resolution path |
|---|---|---|
| OPEN-H1 | Pinned-memory budgets per profile | Measure CUDA/NVENC pinning in M7/M8 on our own frontend |
| OPEN-H2 | Is the GPU's BAR1 aperture on the lab host large enough for 3 × 64 MiB windows plus host needs? | `lspci -vv` on the lab host; adjust profiles |
| OPEN-H3 | Does runlist arbitration skip TSGs with no pending work (work-conserving without host action)? | Measure (H-SCHED-2); look for a public statement in open-gpu-doc/envytools/nouveau. Never from the stock driver |
| OPEN-H4 | Better `n(s,r)` (count only TSGs with pending work) | After H-SCHED-2 data |
| OPEN-H5 | Preemption timeout default (100 ms) and whether CILP is available for all compute TSGs on GP102 in nvdriver (#545 adds the save buffer) | M1/M8 measurements on nvdriver |
| OPEN-H6 | Slice-filtered utilisation for NVML [nvpv OPEN-10] | Follow-up spec |
| OPEN-H7 | Whether nvdriver's in-kernel RM API can create unprivileged clients with an owner tag without going through a file descriptor | Upstream question; answered by the host RM API RFC ([`host-rm-api.md`](host-rm-api.md)) |
| OPEN-H8 | Cold POST after SBR (#488) is a hard dependency of §9.2 Up | M3 ([`gp102-cold-post.md`](gp102-cold-post.md)) |
| OPEN-H9 | Readiness timeout value | From M3 bring-up timings |
| nvpv OPEN-1..10 | see the protocol spec §19 | |

## 14. Sources (all public)

- Linux (torvalds/linux master): `Documentation/driver-api/vfio-mediated-device.rst`, `Documentation/driver-api/vfio.rst`, `include/linux/mdev.h`, `include/linux/vfio.h`, `include/uapi/linux/vfio.h`, `drivers/vfio/mdev/mdev_core.c` (create/remove, `available_instances`, unregistration locking), `drivers/vfio/mdev/mdev_sysfs.c` (type naming), `drivers/vfio/vfio_main.c` (`vfio_unregister_group_dev` wait and `request` calls), `samples/vfio-mdev/mtty.c` (config emulation, IRQs, vendor attribute groups, `get_available`), `samples/vfio-mdev/mbochs.c` (mmap with fault handler, `show_description`).
- systemd: `udevadm(8)` "udevadm wait" (v251+), `systemd.device(5)` (`TAG+="systemd"`, `SYSTEMD_WANTS`, `SYSTEMD_READY` semantics).
- QEMU master: `hw/vfio/pci.c` (vendor capability handling, MSI-X emulation); QEMU `edu` device (docs/specs/edu.rst).
- NVIDIA `open-gpu-kernel-modules` (MIT): control names `NVA06C_CTRL_CMD_SET_TIMESLICE`, `_SET_INTERLEAVE_LEVEL`, `_PREEMPT` (`ctrl/ctrla06c.h`), `NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE`, `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`, `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2`; `clc06f.h` (USERD control layout), `clc0b5.h` (copy class, for the fake executor).
- nvdriver (public interfaces only, see README): `kernel-open/nvidia/pci_driver.c` (driver name `nvidia_rs`, `pci_target`, remove/shutdown/AER handlers, no `MODULE_DEVICE_TABLE`), `kernel-open/nvidia/gpu_owner.c` module-parameter list (names only, incl. `unpriv_profiling`), `docs/GPU_NICE.md`, `src/nvidia/src/gpu_nice.rs` public constants.
- Our design overview: [`README.md`](README.md).

---

## Review edits (third-party clean-room review, 2026-12-06)

Every edit below is **normative**. Where it conflicts with earlier text, the edit wins. The nvpv spec's "Review edits" R-1..R-19 also bind this host. Linux paths are from torvalds/linux master and QEMU paths from QEMU master, as of 2026-12-06; line numbers refer to those revisions.

### H-R1 (§1.1, §6.4) iommufd ops are mandatory
`vfio_device_ops` MUST set `bind_iommufd`, `unbind_iommufd`, `attach_ioas` and `detach_ioas` to the `vfio_iommufd_emulated_*` helpers. Without them, `vfio_register_emulated_iommu_dev()` fails with `-EINVAL` on any kernel built with `CONFIG_IOMMUFD` (`drivers/vfio/vfio_main.c:347-352`; pattern in `samples/vfio-mdev/mtty.c:1928-1931`, `mbochs.c:1357-1360`). The ops table also needs `get_region_info_caps`, because the core rejects `GET_REGION_INFO` without it (`vfio_main.c:1296`). New test **H-VFIO-4**: the whole H-CONF suite passes with QEMU on the legacy type1 container **and** on the iommufd/cdev path.

### H-R2 (§6.4, §5.6) The `dma_unmap` contract and lock order
- Type1 calls `dma_unmap` for the **whole** `vfio_dma` mapping. It holds `device_list_lock` and has dropped `iommu->lock` (`drivers/vfio/vfio_iommu_type1.c:1371-1391`). It then retries the unmap, and `BUG_ON`s if pinned pages remain after 10 retries (`:1524-1533`). A leftover pin is therefore a **host panic**, not an error.
- Lock rule:
  - `dma_unmap` takes the slice mutex.
  - The request worker MAY hold the slice mutex while it calls `vfio_pin_pages`/`vfio_dma_rw`. These take `iommu->lock`, which type1 releases before notifying, so the order cannot deadlock.
  - The worker MUST NOT wait on anything that `dma_unmap` holds.
- Revocation order is nvpv R-10:
  1. unmap GPU VA;
  2. invalidate TLBs;
  3. preempt the affected slice TSGs and wait;
  4. unpin.
- On preempt timeout: clear Bus Master on the physical GPU (all slices → FAILED), then unpin, then escalate (§8.3).
- New test **H-DMA-2**: 10⁵ unmap/describe/submit races under KASAN, plus a forced preempt timeout. Pass means no `BUG`, no splat, and pins back to 0.

### H-R3 (§2, §12.3) Fake backend must never reach production
`FakeBackend` exposes host kernel memory as "VRAM". Three rules:
- `vgpu_host=fake` exists only in builds with a test-only feature (cargo feature plus a Kconfig-style build flag). Production builds never enable it.
- Even in a test build, fake mode refuses any device with PCI vendor `0x10DE`.
- The parameter is rejected with a logged reason when the feature is absent.

New test **H-SEC-1**: a production build rejects `vgpu_host=fake`, and a test build refuses fake mode on a `10de:` device.

### H-R4 (§7.4) Weighted shares: fix the proportionality claim
The old text said "per round, slice *s* gets about `base × w(s)`". That held only while `base × w(s) / k ≤ 8 ms`. With `base = 4096 µs`, a single-TSG slice (one ffmpeg process) was capped at about 1.95× regardless of weight. Corrected rules:
- `weight` ∈ [1, 8].
- `vgpu_sched_base_us` defaults to `1000`.
- Probe refuses host mode if `base × 8 > 8000 µs`, so `base × w(s)` never exceeds the 8 ms clamp for any `k ≥ 1`.
- The 256 µs lower clamp can still bend shares when `k` is at its cap. U-SCHED-1 bounds that error.

U-SCHED-1 adds these cases:
- `n = 1` with weights 1:2:8 → shares 1:2:8 within 5%;
- `n = 1` vs `n = 100` at equal weight → equal share within 5%.

M8 measures context-switch overhead at 1 ms slices. Changing the defaults is a measurement-driven follow-up, not an implementer choice.

### H-R5 (§7.4) Scheduler abuse
- **Coalesced rebuilds.** At most one rebuild per runlist per 1 ms. Triggers that arrive in that window merge into the next rebuild. Per-slice TSG alloc/free rate is counted in a new sysfs counter `tsg_churn`.
- **New test U-SCHED-2:** a guest that allocates and frees TSGs in a tight loop causes at most 1,000 runlist submissions per second per runlist, and the other slices' shares stay within 5%.
- **The watchdog is not a security control.** `GPGet` sits in the guest-writable USERD page (`Nvc06fControl`, open-gpu-kernel-modules `src/common/sdk/nvidia/inc/class/clc06f.h:48-64`; the whole 512-byte structure is in the slice's slot page), so a guest can forge progress. Isolation (G8) rests on the host-initiated preemption timeout only. OPEN-H4 MUST NOT let a guest-written value increase its share beyond the cap `k`.

### H-R6 (§9.2) Unbind cannot complete while any mdev of the GPU is open
`vfio_unregister_group_dev()` waits for every open device to close, re-issuing `request` in a loop (`drivers/vfio/vfio_main.c:421-450`). The Down step MUST therefore stop **every** running VM that holds an mdev of this GPU, whether or not it is marked wanted. A VM that is not wanted but was started by hand would otherwise block the cycle forever. Every sysfs write in the cycle (`remove`, `unbind`, `bind`, `reset_subordinate`) runs under `timeout`. A timeout fails the attempt with a logged reason, and the single retry applies.

### H-R7 (§10.4, §9.3) No recovery loops
- The recovery unit gets `StartLimitIntervalSec=1h`, `StartLimitBurst=3` and an explicit `TimeoutStartSec=30min`. For `Type=oneshot`, systemd's start timeout is otherwise disabled, so a hung cycle would never end.
- The periodic check applies the same budget: at most 3 `failed`-state cycles per hour. After that it logs once and leaves the slices down for the operator.
- New test **H-CYCLE-2:** the fake backend's fatal hook fires repeatedly; exactly 3 cycles run in the hour, then none.

Edited in place in §10.4.

### H-R8 (§9.2 Success) Success criterion is a deployment choice
An alternative criterion is success = mdev `state` reads `active` (frontend finished `HELLO`) within a timeout. This spec gates on `opened` and only logs `active`. The rationale is sound: a guest without the frontend must not fail the host cycle. Still, it changes what "success" means to operators, so a deployment picks one of the two before M9. Implementers build the `opened` gate plus an `active` log line. Either choice keeps the "n of N" output format.

### H-R9 (§5.4) Scratch pages
Each slice has a dedicated scratch page, zeroed at create and at every slice reset (nvpv R-11). The H-MMAP-2 and H-HW-3 checks also read the scratch page after reset and expect zeroes.

### H-R10 (§6.4, new OPEN-H10) Host IOMMU mode
All slices share the physical GPU's single IOMMU domain. Pascal has no SR-IOV, so the IOMMU gives **no** isolation between slices. That isolation rests on the GPU MMU and on hardware user/kernel separation (nvpv R-16). The host IOMMU mode only bounds the blast radius if that separation fails:
- in translated DMA mode, the GPU reaches only pinned and host-mapped pages;
- with an identity mapping (`iommu=pt`), it reaches all host RAM.

**OPEN-H10** is a deployment decision, taken with a measurement on the lab host: translated DMA mode for the GPU's group (recommended for defence in depth) vs identity mapping. Implementers MUST NOT assume either. The spec itself works under both.

### H-R11 (§5.1, new OPEN-H11) Per-channel USERD placement
The slot invariant needs each channel's USERD control structure at offset 0 of its own 4 KiB page. That structure is 512 bytes (`clc06f.h:48-64`), so the default dense packing is not enough. Whether nvdriver's channel setup accepts a host-chosen USERD location per channel is **OPEN-H11**. It is part of the upstream request in [`host-rm-api.md`](host-rm-api.md) (H11). Silicon test C-SUB-1 confirms it.

### H-R12 (§12.4) Hardware gate before any guest
- Before H-HW-2 and every later hardware test that runs a guest workload, nvpv **C-SEC-8..11** (R-16) MUST pass on the lab GPU. They run with the nvpv test driver from a test VM.
- A failure is a security finding, and it stops the hardware track until a spec change.

### H-R13 (§13) OPEN items: classification
| ID | Class | Note |
|---|---|---|
| OPEN-H1 | Silicon (lab GPU), M7/M8 | Also check QEMU's `RLIMIT_MEMLOCK` under the VM manager, because type1 charges `vfio_pin_pages` to the user's locked memory |
| OPEN-H2 | Silicon (lab host), read-only `lspci -vv` | Run it during the first hardware session |
| OPEN-H3 | Silicon (H-SCHED-2) | No public statement found in open-gpu-doc |
| OPEN-H4 | Silicon data after H-SCHED-2 | Bounded by H-R5 |
| OPEN-H5 | Silicon + upstream (#545 CILP save buffer must merge) | |
| OPEN-H6 | Follow-up spec + silicon | Same item as nvpv OPEN-10 |
| OPEN-H7 | Upstream (host RM API) | Not a hardware item; see [`host-rm-api.md`](host-rm-api.md) |
| OPEN-H8 | M3 cold POST ([`gp102-cold-post.md`](gp102-cold-post.md)) + silicon | Hard dependency of §9.2 Up |
| OPEN-H9 | Silicon (M3 timings) | 180 s until then |
| OPEN-H10 | Deployment decision + silicon measurement | H-R10 |
| OPEN-H11 | Upstream (host RM API, H11) + silicon (C-SUB-1) | H-R11 |

### H-R14 (§14) Sources added by review
- Linux master (2026-12-06): `drivers/vfio/vfio_iommu_type1.c`, `drivers/virtio/virtio.c`.
- `drivers/vfio/vfio_main.c:347-352, 421-450, 1296`.
- `samples/vfio-mdev/mtty.c:1928-1931`.
- QEMU `hw/vfio/pci.c:2217-2290, 2380-2398`.
- `class/clc06f.h:48-64`.
- `systemd.service(5)`: `TimeoutStartSec=` for `Type=oneshot`, and `StartLimitIntervalSec=`/`StartLimitBurst=` from `systemd.unit(5)`.

The reviewer checked that the cited nvdriver files (`kernel-open/nvidia/pci_driver.c`, `gpu_owner.c`, `src/nvidia/src/gpu_nice.rs`, `docs/GPU_NICE.md`) contain no references to closed-binary symbols or decompiler labels.

### Reviewer's verification of existing content (no change needed)
- The mdev type name format is in `mdev_sysfs.c:179`.
- `get_available` overrides `max_instances` (`mdev_sysfs.c:111-114`, `mdev_core.c:117,145`).
- The `mdev_driver`/`mdev_type` fields and the `mdev_register_parent` signature match `include/linux/mdev.h:26-78`.
- `request` op and the unregister wait are in `vfio_main.c:421-450`.
- `VFIO_PIN_PAGES_MAX_ENTRIES` is in `include/linux/vfio.h:382`.
- The `dev_groups` vendor directory pattern is in `mtty.c:1893-1941`.
- The QEMU vendor-capability pass-through and the PCIe-capability handling support the nvpv §3.3 layout.

## Review edits (third-party clean-room review of the guest frontend, 2026-12-07)

These edits apply nvpv R-20..R-24 (protocol spec, end) to the host. They are **normative** and deliberately small. No wire layout changes.

### H-R15 (§8.1, §8.2) RC_ERROR never reaches a slice through the host RM's notifier path (nvpv R-22)
- `dispatch.rs` denies `EVENT_ALLOC` and `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for `NV2080_NOTIFIERS_RC_ERROR` (37) with `NVPV_E_DENIED`.
- §8.1 routing: a device- or subdevice-level notifier reaches slice *s* only when the host can attribute its cause to *s*'s own channels by owner tag. Indices it cannot attribute are not on the allowlist (nvpv R-22).
- §8.2 is unchanged: per-slice faults reach the guest as `EV_CHANNEL_ERROR` only.
- New test **H-EV-1** (fake backend): a fault in slice A's channel gives `EV_CHANNEL_ERROR` in A only. B and C see no event. Denied index 37 bumps `denials`.

### H-R16 (§6.4 `dma_unmap`, §8.2, H-R2) Error-notifier writes stay inside the pin (nvpv R-23)
- The H-R2 revocation order becomes:
  1. unmap GPU VA;
  2. invalidate TLBs;
  3. preempt the affected slice TSGs and wait;
  4. **destroy every host kernel mapping and host RM memory descriptor of the object**;
  5. unpin.
- §8.2 "write the error notifier if bound": only while the object is pinned and not revoked, under the slice mutex, bounds-checked. Otherwise skip the write and still post the event.
- H-DMA-2 gains nvpv C-MEM-13.

### H-R17 (§4.1, §6) No `SUBMIT_KICK` in v1 (nvpv R-20)
The device never offers `NVPV_F_SUBMIT_KICK` (and still not `NVPV_F_TELEMETRY`, R-5). No `CHANNEL_KICK` handler exists in v1. If C-SUB-1 on silicon fails, stop and escalate: it is a design blocker, not a host option.

### H-R18 (§7.2) `UNMAP_GPU_VA` and VA-space params in `allow.rs` / `dispatch.rs` (nvpv R-21, R-24)
- `UNMAP_GPU_VA` removes the whole mapping at `(h_client, h_dma, dma_offset)`. `h_memory` must match (`NVPV_E_HANDLE`). `flags ≠ 0` → `NVPV_E_INVAL`. No mapping → `NVPV_E_RANGE`.
- The `FERMI_VASPACE_A` allowlist record gains the `vaBase` / `vaSize` / internal-range treatments of nvpv R-24. U-ALLOW-1 already checks that every field is covered.

### H-R19 (§6.4 `dma_unmap`, §5 locking) Slice-lock vs type1 `dma_unmap` cycle — implementation feedback (2026-12-07), adopted via host RM API H7-R6

L1 debug run (lockdep, arm64, legacy VFIO container) reports a three-lock cycle:
the request worker holds the slice mutex across `vfio_dma_rw()`/`vfio_pin_pages()`
(type1 `iommu->lock`); type1 `vfio_iommu_type1_register_device()` takes `iommu->lock`
then `device_list_lock`; `vfio_notify_dma_unmap()` holds `device_list_lock` while it
calls our `dma_unmap`, which takes the slice mutex. It deadlocks only when another
device registers in the same container while an unmap and a guest request are in
flight (e.g. hot-plug). The iommufd backend calls `dma_unmap` with no locks held,
so it is not affected. A trylock-and-return in `dma_unmap` is not allowed: type1
re-notifies while pins remain and `BUG_ON`s after 10 retries.
Fix (adopted; see [`host-rm-api.md`](host-rm-api.md) H7-R6): split pin bookkeeping from the
slice mutex. A short `pin_lock` (never held across vfio calls) guards the pin table
and a revocation generation. The worker pins without the lock, then records the pin
under `pin_lock` only if the generation is unchanged. Notifier and descriptor writes
to pinned pages run under `pin_lock`. `dma_unmap` takes only `pin_lock`: it marks the
range revoked, removes its pins, drops the lock and unpins. The worker reconciles
the Rust state for revoked ranges on its next run (R-23 order kept: no host write
after revocation, unpin after drop). Alternative: require the iommufd backend for
slices and refuse type1 containers.
