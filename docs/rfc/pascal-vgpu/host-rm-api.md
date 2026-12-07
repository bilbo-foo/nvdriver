# RFC: in-kernel host RM API for mediated GPU slices ("H7")

Status: RFC. Date: 2026-12-07. Reviewed by a third-party clean-room reviewer (2026-12-07): approved with the edits at the end, which are normative. The decisions that followed the review are recorded in the last section.
Upstream ask: H7 (host spec OPEN-H7) and H11 (host spec H-R11, USERD placement).
Related specs (normative for the caller side):
- host mdev spec [`mdev-host.md`](mdev-host.md), cited as **[host §n]** and **[H-Rn]**;
- nvpv protocol spec [`nvpv-protocol.md`](nvpv-protocol.md), cited as **[nvpv §n]** and **[R-n]**;
- overview and provenance: [`README.md`](README.md).

Clean-room statement. This RFC is written only from:
- the caller's needs, as fixed by the two reviewed specs above and by our own host code (not yet submitted: `src/nvidia/src/vgpu_host/*.rs`, `src/nvidia/kernel/vgpu_host.rs`, `kernel-open/nvidia/vgpu_mdev.c`);
- public RM object semantics in NVIDIA's MIT open-gpu-kernel-modules **580.178.04** SDK headers (§12);
- Linux kernel interfaces (PCI, DMA API, VFIO);
- the public signature of nvdriver's existing `transport::RmBackend` trait and `docs/GPU_NICE.md` / `gpu_nice.rs` public constants.

It says nothing about how nvdriver's RM implements anything. Its author did not read the bodies of nvdriver's RM implementation files, any NVIDIA binary, disassembly or trace, or any NVIDIA vGPU software. Where the caller cannot know whether RM already has a mechanism, the item is marked **OPEN** (§13) for upstream to answer from their side.

Keywords MUST, MUST NOT, SHOULD, MAY as in RFC 2119.

---

## 0. Summary for upstream maintainers

We are building GPU slicing for Pascal (GP102) on top of nvdriver: one physical GPU, several VMs, each VM gets a VFIO mdev ("slice"). The VFIO side, the guest protocol, the allowlist, the scheduler policy and the recovery policy are done and tested against an in-memory fake (our host branch, to be submitted as the mdev host PR). What is missing is a supported way for that kernel code to drive nvdriver's RM on behalf of a slice. Today the real backend is a stub and arming fails with `vgpu_reason = rm-backend`.

We ask upstream to add one in-kernel interface, the **host RM API** (`HostRm`), with these properties:

1. **Owner-tagged domains.** A *domain* is a set of RM clients that belong to one slice. It has a non-zero owner tag, a VRAM range, a BAR1 range, a USERD page range and a channel-ID range. Every object a domain's client creates, explicit or implicit, inherits the tag and draws its resources only from the domain's ranges.
2. **Unprivileged by construction.** Domain clients are created from kernel code, but they get user privilege. Params buffers are kernel memory, yet the kernel origin grants no extra rights. Privileged flags, kernel-callback classes and embedded pointers are refused.
3. **The slice-specific primitives** that ordinary RM clients do not have: arena reservation, BAR1 window mapping, host-chosen USERD pages, copy-engine scrub, fault and notification delivery by owner tag, a scheduler entry point that excludes slice TSGs from `gpu_nice`, and a "stop all DMA" switch.

The interface is small (about 25 functions), and every function has a fake implementation in this RFC's test suite (§10). Upstream implements `HostRm` on their side, inside code they own. We write the thin clean adapter that maps our `Backend` trait onto it (§9). The same conformance suite runs against our fake in CI and against the real implementation on silicon.

## 1. Scope

In scope:
- the Rust interface `HostRm` plus a small C ABI mirror (§4, §5);
- ownership, lifetime, locking and execution-context rules (§6);
- error mapping (§7);
- security invariants (§8);
- how each method of our `Backend` trait maps onto it (§9);
- the conformance tests (§10) and the public RM concepts it depends on (§12).

Out of scope:
- guest-visible behaviour (nvpv);
- the VFIO/mdev shim;
- GPU bring-up and cold POST;
- scheduler *policy*. `HostRm` carries the decisions; `sched.rs` makes them.

Non-goals:
- no new userspace ABI: nothing here is reachable through `/dev/nvidia*`;
- no change to how RM serves ordinary processes;
- no SR-IOV (Pascal has none).

## 2. Terms

| Term | Meaning |
|---|---|
| GPU | One physical GPU bound to `nvidia_rs` that has completed bring-up |
| Host mode | `vgpu_host=1` on that GPU [host §2] |
| Attachment | The single host-mode user of a GPU, from `attach` to `detach` (§5.1) |
| Arena | A range set aside once, at arming, for all slices: VRAM, BAR1, USERD pages, channel IDs [host §5.1]. RM never uses arena ranges for its own objects afterwards |
| Domain | The RM side of one slice. Identified by its **owner tag** (`OwnerTag`, a non-zero `u32`; 0 means "host") |
| Domain ranges | The sub-ranges of each arena that one domain owns (= the slice's `Partition` in our code) |
| Tagged object | Any RM object (client, device, subdevice, memory, VA space, channel, TSG, event, context buffer, page table, instance block, notifier) whose owner tag is non-zero |
| Implicit allocation | VRAM or other memory that RM allocates for a tagged object without an explicit memory-allocation call: page tables, instance memory, USERD, engine context buffers, notifier and event memory [nvpv §10.4] |
| USERD page | One 4 KiB page that holds exactly one channel's USERD control structure (`Nvc06fControl`, `class/clc06f.h`) at offset 0 [nvpv §10.6, H-R11] |
| Sink | A set of callbacks a domain registers so RM can deliver notifications, channel faults and GPU-wide failure (§5.9) |
| FB offset | A byte offset into the GPU's VRAM, as RM uses it in `NV_MEMORY_ALLOCATION_PARAMS.offset` and `rangeLo`/`rangeHi` (`nvos.h`) |
| BAR1 offset | A byte offset from the start of the GPU's PCI BAR1 resource (`pci_resource_start(pdev, 1)`) |

## 3. Design principles

- **P1. Caller-defined.** Each function exists because a named caller step needs it (§9). Nothing is speculative.
- **P2. The owner tag is enforced, not advisory.** RM checks the tag on every call and on every object it touches. A mismatch fails as if the object did not exist.
- **P3. Privilege by construction.** No argument of any `HostRm` function can create a privileged tagged object. The kernel origin of the call never elevates a domain client.
- **P4. Kernel buffers, user rights.** Params are kernel buffers (no `copy_from_user`), yet they get the validation a user process's params get, plus the extra refusals in §8.3.
- **P5. Addresses stay in the kernel.** Physical frame numbers, FB offsets and BAR1 offsets leave RM only through return values the adapter consumes. RM never writes them into a tagged client's params on its own initiative (§8.5).
- **P6. Bounded time.** Every function that can wait for the GPU takes a timeout or has a documented bound, and returns `NV_ERR_TIMEOUT` rather than blocking forever.
- **P7. Atomic failure.** A function that returns an error has no effect: no object, no charge, no mapping. Infallible functions are named as such and always complete.

## 4. Types (Rust, normative)

The interface lives in nvdriver's `#![no_std]` core crate, e.g. as module `nv_rs_core::host_rm`. Upstream picks the path. Everything below is `core`-only Rust.

```rust
/// RM status code (`nvstatuscodes.h`). Ok(()) == NV_OK.
pub type NvStatus = u32;
/// RM object handle (`NvHandle`, `nvtypes.h`). 0 is never a valid handle.
pub type Handle = u32;

/// Slice owner tag. 0 (host) is unrepresentable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct OwnerTag(pub core::num::NonZeroU32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbRange { pub base: u64, pub len: u64 }     // FB offsets, 64 KiB aligned
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar1Range { pub base: u64, pub len: u64 }   // BAR1 offsets, 64 KiB aligned
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdRange { pub first: u32, pub count: u32 }  // USERD page indices or channel IDs

/// Identity reported to guests [nvpv §9.1]. Same shape as our `backend::GpuIdentity`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuIdentity {
    pub pci_vendor: u16, pub pci_device: u16,
    pub pci_subsys_vendor: u16, pub pci_subsys_device: u16,
    pub arch: u32, pub impl_: u32, pub revision: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aperture { Vidmem, Sysmem }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuCache { Uncached, WriteCombined, Cached }

/// What the GPU can give to host mode right now (read before reserving).
#[derive(Clone, Copy, Debug)]
pub struct HostCaps {
    pub identity: GpuIdentity,
    pub vram_free: u64,          // largest contiguous free FB range
    pub bar1_size: u64,          // BAR1 aperture bytes
    pub bar1_free: u64,          // largest contiguous free BAR1 range
    pub chids_free: u32,         // largest contiguous free channel-ID range
    pub userd_pages_max: u32,    // USERD pages RM can set aside
    pub userd_aperture: Aperture,
    pub compute_cilp: bool,      // CILP available for compute TSGs (OPEN-H5)
}

#[derive(Clone, Copy, Debug)]
pub struct ArenaRequest {
    pub vram_bytes: u64,         // 0 = all of `vram_free` minus `vram_keep`
    pub vram_keep: u64,          // host reserve [host §2 vgpu_host_reserve_mb]
    pub bar1_bytes: u64,
    pub userd_pages: u32,
    pub chids: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Arenas {
    pub vram: FbRange,
    pub bar1: Bar1Range,
    pub userd: IdRange,          // page indices, usable with `userd_page`
    pub chids: IdRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputePreempt { Cilp, Wfi }   // never "disabled" [host §7.4, G8]

pub struct DomainDesc {
    pub owner: OwnerTag,
    pub uuid: [u8; 16],          // mdev UUID; shown by gpu_nice's procfs, logs
    pub vram: FbRange,           // inside Arenas::vram
    pub bar1: Bar1Range,         // inside Arenas::bar1
    pub userd: IdRange,          // inside Arenas::userd
    pub chids: IdRange,          // inside Arenas::chids
    pub max_clients: u32,        // profile limits [host §4.1]
    pub max_objects: u32,
    pub compute_preempt: ComputePreempt,
}

/// Per-allocation extras that only `HostRm` callers can pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllocExt {
    /// Upper bound on VRAM this allocation may consume, explicit + implicit.
    pub vram_budget: u64,
    /// USERD page index for channel (GPFIFO) classes; required for them, MUST be None otherwise.
    pub userd_page: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocResult {
    pub handle: Handle,          // RM-generated
    pub vram_consumed: u64,      // exact bytes of the domain's VRAM range consumed
    pub fb_offset: u64,          // absolute FB offset of an explicit VRAM allocation, else 0
    pub size: u64,               // object size for memory objects, else 0
}

/// A run of host-physical frames of pinned guest pages (from vfio_pin_pages).
#[derive(Clone, Copy, Debug)]
pub struct PinnedRun { pub first_pfn: u64, pub pages: u32 }

/// `attr` of MEM_DESCRIBE [nvpv §10.3].
#[derive(Clone, Copy, Debug)]
pub struct MemAttr { pub cpu_cache: CpuCache, pub gpu_read_only: bool }

pub struct MapVa {
    pub h_client: Handle, pub h_dma: Handle, pub h_memory: Handle,
    pub offset: u64, pub length: u64,
    pub flags: u32, pub flags2: u32,      // NVOS46_FLAGS_*, NVOS46_FLAGS2_* (nvos.h)
    pub fixed_va: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct TsgSched {
    pub enabled: bool,           // on the runlist (NVA06C_CTRL_CMD_GPFIFO_SCHEDULE semantics)
    pub timeslice_us: u32,       // NVA06C_CTRL_CMD_SET_TIMESLICE semantics
    pub interleave: u32,         // NVA06C_CTRL_INTERLEAVE_LEVEL_* (ctrla06c.h)
    pub preempt: bool,           // non-blocking preempt after applying (NVA06C_CTRL_CMD_PREEMPT)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserdPage { pub pfn: u64, pub cache: CpuCache }

#[derive(Clone, Copy, Debug, Default)]
pub struct DomainUsage {
    pub vram_consumed: u64, pub bar1_mapped: u64,
    pub clients: u32, pub objects: u32, pub channels: u32, pub tsgs: u32,
    pub described_pages: u64,    // pages under live mem_describe objects
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestroyOutcome { Clean, RecoveredHung, GpuFatal }

#[derive(Clone, Copy, Debug)]
pub struct ChannelFault {
    pub h_client: Handle, pub h_channel: Handle, pub h_tsg: Handle, // h_tsg 0 if none
    pub userd_page: u32,
    pub rc_type: u32,            // nvpv §13.2 values (our rc::rc_type)
    pub engine_type: u32,        // NV2080_ENGINE_TYPE_* (cl2080_notification.h)
    pub status: NvStatus,
    pub fault_va: u64,           // 0 unless MMU fault
    pub access: u32,             // 0 read, 1 write, 2 atomic, 3 prefetch, u32::MAX n/a
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatalReason { Unattributed, HostEngineState, RecoveryFailed, GpuLost, RmFatal }
```

## 5. Functions

### 5.1 Attachment

```rust
/// Become the host-mode user of a GPU after bring-up. One attachment per GPU.
pub fn host_rm_attach(gpu: GpuId) -> Result<&'static dyn HostRm, NvStatus>;
/// End host mode. Requires every domain destroyed; releases the arenas.
pub fn host_rm_detach(rm: &'static dyn HostRm) -> Result<(), NvStatus>;
```

- `GpuId` is whatever nvdriver uses to name a bound GPU (e.g. the `pci_dev` its adapter holds). Upstream picks it.
- `attach` fails with `NV_ERR_INVALID_STATE` before bring-up has completed, and with `NV_ERR_IN_USE` if the GPU is already attached.
- The returned reference stays valid until `detach` returns `Ok`.
- `detach` returns `NV_ERR_STATE_IN_USE` while any domain exists. This is a caller bug: the adapter always destroys domains first [host §3.1 unbind order].
- While attached, RM MUST keep the GPU's bring-up state; runtime power management MUST NOT power the GPU down.

### 5.2 Discovery

```rust
fn caps(&self) -> HostCaps;
fn class_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;   // NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 semantics
fn engine_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;  // NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 semantics
```

- The two lists report what the host RM would report to a bare-metal client of this GPU.
- `out` too small: `NV_ERR_BUFFER_TOO_SMALL` with nothing written, so the caller retries with a larger buffer. The adapter uses 512 and 64 entries.

### 5.3 Arenas (ARMING, once)

```rust
fn reserve_arenas(&self, req: &ArenaRequest) -> Result<Arenas, NvStatus>;
```

- Called once per attachment. A second call returns `NV_ERR_INVALID_STATE`.
- Each returned range is contiguous and aligned to 64 MiB (VRAM) or 64 KiB (BAR1).
- After success, RM MUST NOT place any host or bare-metal object in the VRAM, BAR1, USERD or channel-ID arena, and MUST NOT hand those resources to a non-tagged client. That covers implicit allocations too.
- If any request cannot be met in full, the call fails with `NV_ERR_NO_MEMORY` (VRAM) or `NV_ERR_INSUFFICIENT_RESOURCES` (others) and reserves nothing. The adapter then sets `vgpu_reason = arena` [host §5.1].
- Arenas are released only by `detach`.

### 5.4 Domains

```rust
fn domain_create(&self, d: &DomainDesc, sink: Sink) -> Result<(), NvStatus>;
fn domain_destroy(&self, owner: OwnerTag, preempt_timeout_ms: u32) -> DestroyOutcome;  // infallible
fn domain_usage(&self, owner: OwnerTag) -> Result<DomainUsage, NvStatus>;
```

`domain_create` rules:
- Every range is inside the matching arena and disjoint from every live domain's range. Otherwise it fails with `NV_ERR_INVALID_LIMIT`.
- An owner tag that is already live fails with `NV_ERR_INSERT_DUPLICATE_NAME`.
- The sink is registered before the call returns (§5.9).

`domain_destroy` rules:
- It performs nvpv §14.1 steps 3-5 for every object of the domain, in this order:
  1. preempt every TSG and remove it from its runlist (bounded by `preempt_timeout_ms`);
  2. TSGs that do not yield get per-TSG recovery; if recovery fails, the outcome is `GpuFatal`;
  3. free every client with all its descendants, children first;
  4. remove every GPU VA mapping and BAR1 mapping and complete the TLB invalidates;
  5. release every DMA mapping and memory descriptor of `mem_describe` objects.
- When it returns:
  - no object, mapping or charge of the domain remains;
  - **no sink callback for this owner is running, and none will start** (§6.3);
  - every page of `mem_describe` objects is free of RM references, so the caller may unpin it.
- On `GpuFatal`, the call has already done the equivalent of `dma_kill` (§5.8) before it released any DMA mapping (R-10).
- The adapter calls it at slice close and reset ([host §6.4], [nvpv §14]) and at mdev remove. After a reset, the adapter re-creates the domain with the same ranges.
- An unknown owner is a no-op returning `Clean`.

`domain_usage` reports exact counters. The adapter checks them against its own quota in tests (H7-PLACE-3).

### 5.5 Clients and objects

```rust
fn client_alloc(&self, owner: OwnerTag) -> Result<Handle, NvStatus>;
fn client_free(&self, owner: OwnerTag, h_client: Handle);           // infallible
fn alloc(&self, owner: OwnerTag, h_client: Handle, h_parent: Handle, class: u32,
         params: &mut [u8], ext: &AllocExt) -> Result<AllocResult, NvStatus>;
fn free(&self, owner: OwnerTag, h_client: Handle, h_object: Handle) -> Result<(), NvStatus>;
fn control(&self, owner: OwnerTag, h_client: Handle, h_object: Handle, cmd: u32,
           params: &mut [u8]) -> Result<(), NvStatus>;
```

Semantics are those of `NV01_ROOT` allocation, `NV04_ALLOC` (`NVOS64_PARAMETERS` with `hObjectNew = 0`, so RM generates the handle), `NV01_FREE` (`NVOS00_PARAMETERS`) and `NV04_CONTROL` (`NVOS54_PARAMETERS`) in `nvos.h`. These differences apply:

1. **Client creation.** `client_alloc` creates an `NV01_ROOT` client with:
   - owner tag `owner`;
   - user privilege (§8.3);
   - no `processID`/`pOsPidInfo` association with any host process. `NV0000_ALLOC_PARAMETERS` is filled by RM with neutral values;
   - an empty access-rights mask except `RS_ACCESS_DUP_OBJECT` limited to its own domain (`rs_access.h`).
   Exceeding `max_clients` fails with `NV_ERR_INSUFFICIENT_RESOURCES`.
2. **Params.**
   - `params` is a kernel buffer, of exactly the size the class or control defines.
   - RM MUST NOT dereference any `NvP64` field in it. A non-zero `NvP64` field fails with `NV_ERR_INVALID_ARGUMENT` (§8.3).
   - The `NVOS54_FLAGS_*` flags `IRQL_RAISED` and `LOCK_BYPASS` are never applied, because the call carries no flags. `FINN_SERIALIZED` does not apply: params are flat.
3. **Charging.**
   - Every VRAM byte the allocation consumes, explicit or implicit, comes from the domain's VRAM range and counts against `ext.vram_budget`.
   - If the budget or the range is exhausted, the call fails with `NV_ERR_NO_MEMORY` and leaves nothing behind. It MUST NOT fall back to the host heap or to system memory.
   - `vram_consumed` is exact (H7-PLACE-3).
4. **Channels.**
   - For GPFIFO channel classes (`PASCAL_CHANNEL_GPFIFO_A` `0xC06F` and the other channel classes RM lists), `ext.userd_page` is required. Without it the call fails with `NV_ERR_INVALID_ARGUMENT`.
   - The page MUST be inside the domain's USERD range (otherwise `NV_ERR_INVALID_OWNER`) and not used by a live channel (otherwise `NV_ERR_STATE_IN_USE`).
   - RM places the channel's USERD control structure at offset 0 of that page.
   - Nothing else of any channel, of this or any other domain or the host, shares that 4 KiB page. This is H11.
   - The channel's hardware channel ID comes from the domain's channel-ID range.
   - `ext.userd_page` on a non-channel class fails with `NV_ERR_INVALID_ARGUMENT`.
5. **Explicit VRAM** (`NV01_MEMORY_LOCAL_USER` `0x40`):
   - `fb_offset` returns the absolute FB offset. The adapter converts it to a partition-relative offset [R-6].
   - RM MAY still write the FB offset into the `offset` field of `NV_MEMORY_ALLOCATION_PARAMS`, because that is the class's documented output. The adapter translates the field (§8.5).
6. **Controls.**
   - RM applies to a domain client exactly the permission checks a user-mode client without extra rights would get.
   - Controls that are refused to such a client are refused here as well. The kernel origin of the call does not change the outcome.
   - Controls listed in §8.6 are always refused on tagged objects, whatever the class.
7. **Free.**
   - `free` of a `mem_describe` object returns only after every GPU mapping of the object has been removed, the TLB invalidate has completed, and every DMA mapping and memory descriptor of its pages has been released (R-23, H-R16).
   - This holds even when `free` returns an error, and even after `dma_kill`. The release of DMA mappings is infallible.
   - Freeing a channel or TSG removes it from its runlist before its memory is released [nvpv §10.2].
8. **Dup.** `NV04_DUP_OBJECT`-style duplication is not part of this interface (nvpv `RM_DUP_OBJECT` is handled by the adapter within the slice namespace). RM MUST refuse any duplication into or out of a tagged client that would cross owners, from any entry point (§8.1).

`client_free` frees the client and all its descendants with the item 7 guarantees. An unknown client is a no-op.

### 5.6 Guest memory and events

```rust
fn mem_describe(&self, owner: OwnerTag, h_client: Handle, h_device: Handle,
                runs: &[PinnedRun], attr: MemAttr) -> Result<Handle, NvStatus>;
fn event_alloc(&self, owner: OwnerTag, h_client: Handle, h_parent: Handle,
               notify_index: u32, cookie: u64) -> Result<Handle, NvStatus>;
```

`mem_describe` creates a system-memory object, with the semantics of an `NV01_MEMORY_SYSTEM` object (`cl003e.h`), from frames the caller has already pinned:
- RM creates the GPU DMA mappings for those frames itself, with the GPU's own DMA device. DMA addresses never leave RM.
- The caller guarantees that the frames stay pinned until `free` or `domain_destroy` of the object has returned.
- RM MUST NOT pin, unpin, or call into VFIO or the mm for these frames.
- `h_device` MUST be an `NV01_DEVICE_0` of the same client.
- The object counts against `max_objects`, not against VRAM.
- A run with `pages == 0`, or runs whose total is over 2^20 pages, fails with `NV_ERR_INVALID_ARGUMENT`.

`event_alloc` creates the equivalent of an `NV01_EVENT_KERNEL_CALLBACK_EX` event (`nvos.h`, `NV0005_ALLOC_PARAMETERS` in `cl0005.h`) on `h_parent`. Its callback is the domain sink's `notify` with `cookie`.
- `notify_index` follows `NV0005_NOTIFY_INDEX_*`: index in bits 15:0; subdevice bits 23:16 MUST be 0.
- `NV2080_NOTIFIERS_RC_ERROR` (37) is refused on tagged parents with `NV_ERR_INSUFFICIENT_PERMISSIONS` [H-R15].
- Arming uses ordinary controls through `control` (e.g. `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION`).

### 5.7 BAR1 window and USERD pages

```rust
fn bar1_map(&self, owner: OwnerTag, bar1: Bar1Range, fb_offset: u64, cache: CpuCache)
    -> Result<(), NvStatus>;
fn bar1_unmap(&self, owner: OwnerTag, bar1: Bar1Range);                      // infallible
fn userd_page(&self, page: u32) -> Result<UserdPage, NvStatus>;             // kernel-only
fn channel_progress(&self, owner: OwnerTag, page: u32) -> Result<(u32, u32), NvStatus>;
```

`bar1_map`:
- Points `[bar1.base, +len)` of the GPU's BAR1 aperture at `[fb_offset, +len)` of VRAM.
- Both ranges MUST lie inside the domain's ranges (otherwise `NV_ERR_INVALID_OWNER`) and be 4 KiB aligned (otherwise `NV_ERR_INVALID_OFFSET`).
- Mapping over an already-mapped BAR1 page fails with `NV_ERR_STATE_IN_USE`.
- On return, a CPU access to `pci_resource_start(pdev, 1) + bar1.base + x` reaches FB offset `fb_offset + x`. The adapter's fault handler relies on this offset identity [host §6.4]. If RM cannot give the identity on some GPU, it says so in `caps` (OPEN-H7-3).

`bar1_unmap`:
- Removes the mapping and completes the BAR1 TLB invalidate before it returns. Afterwards, CPU accesses no longer reach the old VRAM.
- The adapter has already zapped the user mappings [host §6.4 revocation].
- Unmapped BAR1 pages of a domain MUST NOT map any VRAM.

`userd_page`:
- Returns the CPU page frame and caching attribute through which the CPU reaches USERD page `page`. The adapter inserts that frame into the guest's BAR2 with `vmf_insert_pfn` [host §6.4].
- It is valid for the whole attachment and does not depend on whether a channel currently uses the page.
- If the USERD arena is in VRAM, the frame lies in BAR1. RM then keeps that BAR1 range outside `Arenas::bar1` and maps it for the attachment's lifetime.
- **The frame never leaves the kernel.** The adapter uses it only for `vmf_insert_pfn` and the slow read/write path.
- It is callable from the mmap fault handler: sleepable, no GPU access, O(1).

`channel_progress`:
- Returns `(GPGet, GPPut)` from the USERD control structure of a page in the domain's range (offsets `0x88`/`0x8C`, `clc06f.h` `Nvc06fControl`).
- Both values are guest-writable and MUST NOT be used for any security decision [H-R5].

### 5.8 Scheduling, preemption, recovery, scrub, DMA kill

```rust
fn tsg_schedule(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, s: &TsgSched)
    -> Result<(), NvStatus>;
fn tsg_preempt(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, timeout_ms: u32)
    -> Result<(), NvStatus>;                 // Err(NV_ERR_TIMEOUT) if not preempted in time
fn tsg_recover(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, write_notifier: bool)
    -> Result<(), NvStatus>;
fn tsg_owner(&self, h_client: Handle, h_tsg: Handle) -> Option<OwnerTag>;
fn scrub(&self, fb: FbRange, timeout_ms: u32) -> Result<u64 /* ns */, NvStatus>;
fn dma_kill(&self);                          // infallible, idempotent, any context
```

`tsg_schedule` applies one decision of `sched.rs` [host §7.4] on a tagged `KEPLER_CHANNEL_GROUP_A` (`0xA06C`) TSG:
- runlist membership, timeslice, interleave level, and an optional non-blocking preempt.
- `timeslice_us` outside [256, 8000] fails with `NV_ERR_INVALID_ARGUMENT`.
- It is the **only** writer of these settings for tagged TSGs (§8.7).
- The same settings sent through `control` on a tagged TSG are refused (§8.6).

`tsg_preempt` preempts the TSG and waits:
- `Ok` once the TSG is off the engine;
- `Err(NV_ERR_TIMEOUT)` after `timeout_ms`. The TSG is then left disabled, so it does not run again until `tsg_recover` or `free`.
- `timeout_ms` above `NVA06C_CTRL_CMD_PREEMPT_MAX_MANUAL_TIMEOUT_US / 1000` (1000 ms, `ctrla06c.h`) fails with `NV_ERR_INVALID_ARGUMENT`.

`tsg_recover` performs per-TSG robust-channel recovery for a tagged TSG [nvpv §13.2]:
- It stops the TSG, removes it from its runlist and marks its channels errored. Later work on them fails as in bare-metal RC.
- It writes the bound error notifier (`hObjectError` of the channel) **only if** `write_notifier` is true [R-23].
- It does not free anything.
- `Err` means recovery failed, and the adapter escalates [R-15].
- RM MUST NOT run its own bare-metal RC for a tagged channel (process-kill semantics, error-notifier write, RC-error event to other listeners). The adapter decides through `tsg_recover`.

`tsg_owner` serves `gpu_nice` and any other RM-internal policy that wants to know whether a TSG belongs to a slice (§8.7). It is cheap and sleep-free.

`scrub` zero-fills `fb` and waits for completion or `timeout_ms`:
- It uses a host-owned copy-engine channel, with a memset-style transfer of the public copy class (`clc0b5.h`/`clc1b5.h` `SET_REMAP_CONST_A`, `SET_REMAP_COMPONENTS`, `LAUNCH_DMA_REMAP_ENABLE`, semaphore release).
- `fb` MUST be inside `Arenas::vram`. Otherwise it fails with `NV_ERR_INVALID_LIMIT`.
- `fb` MUST NOT overlap a live domain that has clients. Otherwise it fails with `NV_ERR_STATE_IN_USE`.
- Returns the elapsed time in ns for logging [host §5.4].
- Timeout or copy-engine error: `NV_ERR_TIMEOUT` or the RM status. The adapter then fails the slice or the parent [host §5.4].

`dma_kill` stops the GPU from mastering the bus:
- It clears the Bus Master bit in the GPU's PCI Command register.
- From then until `detach`, RM MUST NOT set Bus Master again, through any path, resume and recovery included.
- Every later `HostRm` call that needs the GPU returns `NV_ERR_GPU_IS_LOST` within a bounded time. Infallible calls still complete their host-side bookkeeping.
- RM delivers `gpu_fatal(GpuLost)` to every sink once, asynchronously, never from inside `dma_kill`.
- Callable from any context, atomic included [R-10, H-R2].

### 5.9 Sinks (RM → adapter)

```rust
#[repr(C)]
pub struct SinkOps {
    /// Event callback (EV_NOTIFY). ATOMIC context.
    pub notify: unsafe extern "C" fn(ctx: *mut core::ffi::c_void, cookie: u64,
                                     notify_index: u32, info32: u32, info16: u16, status: u32),
    /// Channel fault attributed to this owner. Sleepable context, no RM locks held.
    pub channel_fault: unsafe extern "C" fn(ctx: *mut core::ffi::c_void, f: *const ChannelFault),
    /// GPU-wide failure. Sleepable context, no RM locks held. At most once per attachment per sink.
    pub gpu_fatal: unsafe extern "C" fn(ctx: *mut core::ffi::c_void, reason: u32 /* FatalReason */),
}
#[derive(Clone, Copy)]
pub struct Sink { pub ops: &'static SinkOps, pub ctx: core::ptr::NonNull<core::ffi::c_void> }
```

(`ChannelFault` and `FatalReason` are `#[repr(C)]` in the C mirror.)

Delivery rules:
- **Attribution by hardware identity.** RM attributes a notification or fault to an owner from the hardware channel/TSG identity of the source, never from memory a guest can write (USERD, pushbuffers, notifier memory).
- **Tagged channel fault:** RM finishes the hardware-level handling the fault mechanism needs (e.g. draining fault buffers), leaves the TSG disabled, and calls `channel_fault` exactly once per fault episode per TSG. Further faults of the same TSG before `tsg_recover`/`free` are coalesced.
- **Untagged channel fault:** bare-metal handling. No sink is called.
- **Unattributable fault, or a fault in host-owned engine state, while any domain exists:** `gpu_fatal(Unattributed | HostEngineState)` to every sink [host §8.3].
- **GPU off the bus or an RM-fatal status:** `gpu_fatal(GpuLost | RmFatal)`.
- **Notifications** whose source is a tagged object go only to events of the same owner. Notifier indices RM cannot attribute to the owner's own channels are never delivered to a tagged event [H-R15].
- RM never calls a sink from inside the call stack of a `HostRm` function (§6.3).

## 6. Context, locking and lifetime

### 6.1 Execution context per function

| Function | Context | May wait for GPU | Bound |
|---|---|---|---|
| `host_rm_attach`, `host_rm_detach` | process, sleepable | yes | detach: `domain_destroy` already done; device idle |
| `caps`, `class_list`, `engine_list`, `domain_usage`, `tsg_owner` | any sleepable; `tsg_owner` also atomic | no | O(1) or O(list) |
| `reserve_arenas` | sleepable | no | |
| `domain_create` | sleepable | no | |
| `domain_destroy` | sleepable | yes | `preempt_timeout_ms` × TSGs + invalidates; plus one recovery each |
| `client_alloc`, `alloc`, `free`, `client_free`, `control` | sleepable | yes | RM's own control timeouts; MUST return `NV_ERR_TIMEOUT`, never hang |
| `mem_describe`, `event_alloc` | sleepable | no / short | |
| `map_va`, `unmap_va` | sleepable | yes (TLB invalidate) | invalidate timeout → `NV_ERR_TIMEOUT` |
| `bar1_map`, `bar1_unmap` | sleepable | yes (BAR1 invalidate) | |
| `userd_page` | sleepable (mmap fault path) | no | O(1) |
| `channel_progress` | sleepable | no (CPU read of USERD) | O(1) |
| `tsg_schedule` | sleepable | no (non-blocking preempt) | |
| `tsg_preempt` | sleepable | yes | `timeout_ms` |
| `tsg_recover` | sleepable | yes | RM recovery bound |
| `scrub` | sleepable | yes | `timeout_ms` |
| `dma_kill` | any (atomic included) | no | one config write |

Rules for all functions:
- They are `&self` and thread-safe. The adapter calls them concurrently for different domains, from per-slice ordered workqueues [R-13], and for the same domain under the slice mutex.
- Kernel stack use per call ≤ 1 KiB in Rust frames on the caller side of the boundary (nvdriver kernel gate).
- `params` ≤ 4096 bytes [host §4.1 `max_params_size`].

### 6.2 Locks the caller may hold

The adapter calls `HostRm` with these held [host §5.6, H-R2]:
- the parent mutex: `reserve_arenas`, `domain_create`, `domain_destroy`, `scrub` are **not** called with it held; the scrub runs with the partition marked "scrubbing";
- a slice mutex: every per-domain call;
- inside VFIO type1's `dma_unmap` callback: `unmap_va`, `tsg_preempt`, `free` (of `mem_describe` objects), `dma_kill`. Type1 holds `device_list_lock` there and not `iommu->lock`.

Requirements on RM:
- R-LOCK-1: RM MUST NOT call into VFIO, the mm (`get_user_pages`, `mmap_lock`), or any adapter function from a `HostRm` call.
- R-LOCK-2: RM MUST NOT block a `HostRm` call on progress of a sink callback. A sink may be waiting for the slice mutex that the caller holds.
- R-LOCK-3: RM's internal locks taken by `HostRm` calls rank below every adapter lock. The adapter never holds an RM lock, so the order parent → slice → RM is total.

### 6.3 Sink lifetime and re-entrancy

- A sink is live from `domain_create` until `domain_destroy` returns.
- `domain_destroy` MUST wait until in-flight callbacks for that owner have returned, e.g. with an RCU grace period plus a flush of RM's deferred work, and no callback may start after it returns.
- `notify` runs in atomic context. It MUST NOT sleep or call `HostRm`. The adapter only pushes into the slice's spinlock-protected event FIFO and queues the work item [host §5.6, R-13].
- `channel_fault` and `gpu_fatal` run in sleepable context with **no RM lock held**. They MAY call `HostRm`, in particular `tsg_recover`, `tsg_preempt`, `dma_kill`. Typically they take the slice mutex.
- RM MUST NOT call any sink from inside the call stack of a `HostRm` function. Example: a fault detected during `unmap_va` is delivered afterwards, from RM's deferred context.
- Notification and fault ordering is per source only. The guest protocol tolerates reordering [nvpv §11.3].

### 6.4 Ownership of objects and memory

| Thing | Owner | Created by | Destroyed by | Notes |
|---|---|---|---|---|
| Attachment | adapter (parent) | `host_rm_attach` | `host_rm_detach` | one per GPU |
| Arenas | attachment | `reserve_arenas` | `detach` | |
| Domain | adapter (slice) | `domain_create` | `domain_destroy` | re-created after each reset |
| Host handles | RM | RM-generated | `free` / `client_free` / `domain_destroy` | adapter maps guest handles to them [host §7.1]; never sent to a guest [nvpv §10.8] |
| Pinned guest pages | adapter (VFIO pins) | `vfio_pin_pages` | adapter unpins **after** `free`/`domain_destroy` returned | RM only DMA-maps them |
| DMA mappings of guest pages | RM | `mem_describe` | `free` / `client_free` / `domain_destroy` | released before those return, always |
| BAR1 mappings | domain | `bar1_map` | `bar1_unmap` / `domain_destroy` | |
| USERD pages | attachment | `reserve_arenas` | `detach` | page contents of an unused page: zeroed by RM before a channel is placed on it |
| Sink ctx | adapter | before `domain_create` | after `domain_destroy` returns | |

## 7. Error mapping

`HostRm` returns RM status codes (`nvstatuscodes.h`). These have a fixed meaning at this interface:

| Status | Meaning here | Adapter action → nvpv [nvpv §13.1] / errno |
|---|---|---|
| `NV_OK` | success | |
| `NV_ERR_INVALID_OBJECT_HANDLE` | handle unknown **or owned by another domain or the host**; both cases are indistinguishable (§8.2) | `NVPV_E_HANDLE`. In a call whose handles came from the adapter's own table it means an adapter bug: log and set slice FAILED |
| `NV_ERR_INVALID_OWNER` | a range or page argument outside the caller's domain | adapter bug: log, slice FAILED (`NVPV_E_HOST`) |
| `NV_ERR_INSUFFICIENT_PERMISSIONS` | refused by §8.3/§8.6 | `NVPV_E_DENIED` (the allowlist should have caught it first; counted in `denials`) |
| `NV_ERR_INVALID_ARGUMENT`, `NV_ERR_INVALID_PARAM_STRUCT`, `NV_ERR_INVALID_FLAGS` | malformed params or extras | `NVPV_E_INVAL` |
| `NV_ERR_NO_MEMORY` | domain VRAM range or `vram_budget` exhausted | `NVPV_E_QUOTA` + `NV_ERR_NO_MEMORY` |
| `NV_ERR_INSUFFICIENT_RESOURCES` | client/object/channel-ID/USERD/arena limits | `NVPV_E_QUOTA` + `NV_ERR_INSUFFICIENT_RESOURCES`; at create: `-ENOSPC` |
| `NV_ERR_INVALID_OFFSET`, `NV_ERR_INVALID_LIMIT`, `NV_ERR_INVALID_ADDRESS` | range checks | `NVPV_E_RANGE` |
| `NV_ERR_STATE_IN_USE`, `NV_ERR_INSERT_DUPLICATE_NAME` | slot/page/tag already in use | adapter bug: log, slice FAILED |
| `NV_ERR_INVALID_STATE` | not attached, arenas not reserved, domain gone | adapter bug; at arming `vgpu_reason = rm-backend` |
| `NV_ERR_TIMEOUT` | bounded wait expired | preempt: recover [R-15]; scrub: `-EIO` at create, slice FAILED at reset; otherwise `NVPV_E_HOST` |
| `NV_ERR_GPU_IS_LOST`, `NV_ERR_GPU_IN_FULLCHIP_RESET` | GPU gone or `dma_kill` done | `NVPV_E_HOST`; parent → DRAINING/FAILED [host §8.3] |
| `NV_ERR_IN_USE` | GPU already attached | arming fails, `vgpu_reason = rm-backend` |
| `NV_ERR_BUFFER_TOO_SMALL` | list output too small | retry with a larger buffer |
| `NV_ERR_NOT_SUPPORTED` | function or class not available on this GPU | `NVPV_E_RM` passthrough (or arming failure for the attachment functions) |
| any other RM status from `alloc`/`control`/`free` | RM refused a valid request | `NVPV_E_RM` with the status passed through |

Rules:
- E-1: statuses returned for refused tagged operations MUST NOT depend on another domain's state. For example, "handle exists in another domain" and "handle does not exist" both give `NV_ERR_INVALID_OBJECT_HANDLE`, so status codes are no cross-slice oracle.
- E-2: infallible functions (`client_free`, `domain_destroy`, `bar1_unmap`, `dma_kill`) report problems only through logs, `DestroyOutcome` and `gpu_fatal`.
- E-3: RM's own failure in the middle of an undo, where atomicity cannot be kept, is reported as `NV_ERR_INVALID_STATE` plus a `gpu_fatal(RmFatal)` if host state may be affected. Otherwise the adapter sets only that slice FAILED [nvpv §13.1].

## 8. Security invariants

These are the properties the slice's isolation guarantees G1-G8 [nvpv §16.2] rest on, on the RM side. Each has a test in §10.

### 8.1 Owner tagging (S-1)
- Every object created under a tagged client gets the client's tag. That covers implicit objects and memory: instance blocks, USERD, page tables, engine context buffers, notifier and event memory.
- A tag never changes.
- No call, control or alloc parameter can create a tagged object under the host, an untagged object under a tagged client, or move an object between owners.
- Duplication (`NV04_DUP_OBJECT` semantics, `RS_ACCESS_DUP_OBJECT`) across owners is refused from every entry point, including ordinary userspace clients. Userspace naming a tagged client handle sees `NV_ERR_INVALID_OBJECT_HANDLE`.
- Host userspace (`/dev/nvidia*` clients) cannot open, share, import or export tagged objects by any means: handles, file descriptors, export/import controls.

### 8.2 Handle isolation (S-2)
Every `HostRm` call checks that `(owner, h_client)` is a live client of that domain and that each other handle is a descendant of `h_client`. A failure is `NV_ERR_INVALID_OBJECT_HANDLE`, identical to "not found" (E-1).

### 8.3 Privilege forcing (S-3)
For tagged clients, RM MUST:
- give user privilege, identical to an unprivileged process's client, never admin or kernel privilege, although the call comes from kernel code;
- grant none of `RS_ACCESS_NICE`, `RS_ACCESS_DEBUG`, `RS_ACCESS_PERFMON` (`rs_access.h`). Requests for them fail with `NV_ERR_INSUFFICIENT_PERMISSIONS`;
- refuse `NVOS04_FLAGS_PRIVILEGED_CHANNEL` = TRUE (`alloc_channel.h:141`) and any other privileged channel, TSG or context attribute;
- force the copy-engine "deny physical mode" channel flag that our allowlist forces (`NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE`) on every tagged channel, whatever params say [R-16 point 1];
- refuse `bIsCallingContextVgpuPlugin` = TRUE in `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` [R-8];
- refuse through `alloc` the classes `NV01_MEMORY_SYSTEM` (`0x3E`), `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (`0x71`), `NV01_EVENT` (`0x05`), `NV01_EVENT_OS_EVENT` (`0x79`), `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) and `NV01_EVENT_KERNEL_CALLBACK_EX` (`0x7E`). They exist for tagged clients only through `mem_describe` and `event_alloc` [nvpv §10.1];
- refuse any params with a non-zero `NvP64` field. RM never follows an embedded pointer for a tagged client;
- refuse `NV0080_ALLOC_PARAMETERS.hTargetClient`/`hTargetDevice` ≠ 0 [R-8];
- treat the call as non-kernel for every RM rule that grants kernel callers extra rights, such as skipping checks, raised IRQL, lock bypass, or kernel mappings (`NVOS46_FLAGS_KERNEL_MAPPING`, `NVOS32_ALLOC_FLAGS_KERNEL_MAPPING_MAP`).

The allowlist in `allow.rs` already refuses all of these before RM sees them. These rules are defence in depth [host §7.1], so a gap in either layer is not enough on its own.

### 8.4 Placement and physical addressing (S-4)
- All VRAM consumed by tagged objects lies in the domain's VRAM range. Exhaustion fails; nothing falls back to the host heap or to system memory (VA-space flag `RETRY_PTE_ALLOC_IN_SYS` refused [R-8]).
- RM allocates **no system memory** on behalf of a tagged client, except for its own CPU-side bookkeeping. If an implicit system-memory buffer is unavoidable, it must be named in OPEN-H7-4 and approved by a spec change first.
- A GPU access by a tagged channel can only reach these three things:
  1. the domain's VRAM range;
  2. frames given to that domain's `mem_describe`;
  3. host-owned memory mapped into the domain's VA spaces with the PTE privilege bit set [R-16 point 2].
- RM never maps another domain's memory or host data into a tagged VA space as a user-accessible mapping.
- `map_va` refuses `NVOS46_FLAGS_*` values the allowlist denies [R-9], at minimum `KERNEL_MAPPING`, `PAGE_KIND_OVERRIDE`, the P2P fields, `TLB_LOCK`, `DEFER_TLB_INVALIDATION`, compressed kinds. `unmap_va` refuses `NVOS47_FLAGS_DEFER_TLB_INVALIDATION_TRUE`.
- BAR1 ranges of a domain map only the domain's VRAM.

### 8.5 No host-address leakage (S-5)
- PFNs, DMA addresses, kernel virtual addresses and BAR1 offsets are returned only by `userd_page`, `reserve_arenas`, `domain_usage` and `AllocResult::fb_offset`, all of which are consumed in the kernel.
- RM MUST NOT write a kernel virtual address, host physical address or DMA address into the params of a tagged `alloc` or `control`. FB offsets that a class documents as output (e.g. `NV_MEMORY_ALLOCATION_PARAMS.offset`) MAY be written. The adapter translates or zeroes them [nvpv §16.3 step 13].
- Log lines that name a domain object MAY include FB offsets, never DMA addresses.

### 8.6 Controls refused on tagged objects (S-6)
Whatever RM's general permission model says, `control` refuses on tagged objects, with `NV_ERR_INSUFFICIENT_PERMISSIONS`:
- every `NVA06C_CTRL_CMD_*` and `NVA06F_CTRL_CMD_*` scheduling, interleave, timeslice, runlist and preemption-mode control: `GPFIFO_SCHEDULE`, `SET_TIMESLICE`, `SET_INTERLEAVE_LEVEL`, `PREEMPT`, `MAKE_REALTIME`, `PROGRAM_VIDMEM_PROMOTE`, and the channel-level interleave control;
- `NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE` when it would select a mode outside the domain's `compute_preempt` set;
- every control whose interface name contains `INTERNAL`;
- every control that changes GPU-wide state [nvpv G7]: clocks, power, thermal policy, ECC, fuses, VBIOS, PMU, display, profiling/perfmon, debugger;
- `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for `NV2080_NOTIFIERS_RC_ERROR` [H-R15].

The full classification beyond these named groups is upstream's (OPEN-H7-5). The rule is "refuse unless an unprivileged process may issue it, and it touches only the caller's own objects".

### 8.7 Scheduling authority (S-7)
- For tagged TSGs, only `tsg_schedule` and `tsg_preempt` change runlist membership, timeslice, interleave level and preemption.
- `gpu_nice` MUST skip every TSG for which `tsg_owner` returns `Some`: no nice-derived writes, no desktop boost, no demotion preempts [host §7.3].
- `gpu_nice`'s `/proc/driver/nvidia/gpu-prio` lists such TSGs read-only as `slice <uuid>`, with the domain's UUID [host §11].
- `gpu_nice` writes to `gpu-prio` naming a tagged TSG are refused.
- RM never puts a tagged TSG in a non-preemptible mode. The compute mode is `DomainDesc::compute_preempt` or a more preemptible one [G8].

### 8.8 Revocation completeness (S-8)
- `unmap_va`, `bar1_unmap`, `free`, `client_free` and `domain_destroy` return only after the GPU can no longer reach the old translation. That means the TLB or BAR1 invalidate has completed and the TSGs referencing freed channels are off their runlists.
- `free`/`client_free`/`domain_destroy` of `mem_describe` objects also return only after every DMA mapping is gone (§5.5 item 7).
- This is what lets the adapter unpin inside `dma_unmap` without a host crash [H-R2].

### 8.9 Bounded time and DMA kill (S-9)
- No `HostRm` call waits without a bound. Recovery paths never loop forever.
- After `dma_kill`, Bus Master stays off until `detach`.

### 8.10 Resource bounds (S-10)
- Tagged channels use channel IDs and USERD pages only from the domain's ranges.
- Client and object counts are capped by `DomainDesc`.
- A domain can exhaust only its own ranges.

## 9. Mapping onto our `Backend` trait, and the thin adapter

### 9.1 Method map

`Backend` is `src/nvidia/src/vgpu_host/backend.rs`. `RmBackend` in `src/nvidia/kernel/vgpu_host.rs` becomes a thin wrapper around `&'static dyn HostRm`. "owner" below is `Partition::tag` or the adapter's owner lookup (§9.3 B-1).

| `Backend` method | `HostRm` call(s) | Adapter notes |
|---|---|---|
| `identity()` | `caps().identity` | cached at arming |
| `host_classes(out)` | `class_list(out)` | cached at arming |
| `host_engines(out)` | `engine_list(out)` | cached at arming |
| `client_alloc(part)` | `client_alloc(owner)` | the domain already exists (created at slice init, §9.2) |
| `client_free(hc)` | `client_free(owner, hc)` | |
| `alloc(req, params)` | `alloc(owner, req.host_client, req.host_parent, req.class, params, &AllocExt{ vram_budget: req.vram_budget, userd_page: is_channel(class).then(\|\| req.userd_slot - arenas.userd.first) })` | `AllocOut{ handle, vram_consumed, vram_offset: fb_offset - part.vram_offset (0 if not VRAM), size }`. The overspend check in `dispatch.rs` stays |
| `free(hc, h)` | `free(owner, hc, h)` | for `describe` objects the adapter unpins only after this returns (it already does, `device.rs` `dma_unmap` step 4→5) |
| `control(hc, h, cmd, params)` | `control(owner, hc, h, cmd, params)` | |
| `describe(part, hc, hp, sg, attr)` | `mem_describe(owner, hc, hp, runs, attr)` | `sg` holds guest IOVAs. The adapter turns them into `PinnedRun`s from the pages it pinned (gap A-1) |
| `event_alloc(part, hc, hp, idx, cookie)` | `event_alloc(owner, hc, hp, idx, cookie as u64)` | `SinkOps::notify` → `Device::notify(st, cookie as obj index, info32, info16, status)` under the slice's event spinlock (gap A-2) |
| `map_va(hc, dma, mem, off, len, flags, fixed)` | `map_va(owner, &MapVa{..., flags2: 0, fixed_va: fixed})` | |
| `unmap_va(hc, dma, mem, va)` | `unmap_va(owner, hc, dma, mem, va)` | completes the invalidate before return [R-9] |
| `window_map(part, w, len, v)` | `bar1_map(owner, Bar1Range{ base: part.bar1_offset + w, len }, part.vram_offset + v, WriteCombined)` | `w` is window-relative, `v` partition-relative (`dispatch.rs` MAP_CPU) |
| `window_unmap(part, w, len)` | `bar1_unmap(owner, Bar1Range{ base: part.bar1_offset + w, len })` | |
| `tsg_set_sched(hc, t, placed, ts, il, pr)` | `tsg_schedule(owner, hc, t, &TsgSched{ enabled: placed, timeslice_us: ts, interleave: il, preempt: pr })` | |
| `tsg_preempt(hc, t, ms)` | `tsg_preempt(owner, hc, t, ms)` | `Ok` → `Preempt::Done`, `NV_ERR_TIMEOUT` → `Preempt::TimedOut`, other errors → `TimedOut` (fail safe: forces recovery) |
| `tsg_recover(hc, t, w)` | `tsg_recover(owner, hc, t, w).is_ok()` | |
| `channel_progress(slot)` | `channel_progress(owner_of_slot, slot - arenas.userd.first)` | |
| `scrub(off, len)` | `scrub(FbRange{ base: off, len }, scrub_timeout_ms)` | `off` is absolute (`parent.slice_resources`) |
| `bus_master_off()` | `dma_kill()` | |
| `now_ns()` | none: `ktime_get_ns()` through the shim (as today) | |

### 9.2 What the adapter calls outside `Backend`

| Adapter step | `HostRm` call |
|---|---|
| Probe in host mode (`nv_rs_vgpu_attach`) | `host_rm_attach`, `caps` (refuse if `bar1_size` is too small, OPEN-H2), `reserve_arenas` → fills `CLayout` (`vram_base/bytes`, `bar1_base/bytes`, `slots`, `chids`) for `nv_rs_vgpu_parent_arm` |
| ARMING scrub self-test [host §5.4] | create a probe domain (a reserved tag, first VRAM granule, first window granule), `bar1_map`, write a pattern through BAR1, `scrub`, read zeroes back, `bar1_unmap`, `domain_destroy`. No special API |
| mdev create [host §5.3] | after the arena reservation in `parent.rs`: `scrub(partition)`, then `domain_create(DomainDesc{ owner: tag, uuid, ranges from parent, limits from profile, compute_preempt: if caps.compute_cilp {Cilp} else {Wfi} }, sink)` |
| close / reset [host §6.4, nvpv §14.1] | `Device::close`/`reset` free objects through `Backend`, then `domain_destroy(owner, preempt_timeout_ms)`, unpin, `scrub(partition)`, `domain_create` again (reset only) |
| mdev remove [host §5.5] | `domain_destroy` (no-op if already gone), `scrub`, release ranges |
| mmap fault / slow path, `Backing::Slot(s)` | `userd_page(s - arenas.userd.first)` → `vmf_insert_pfn` with the returned cache attribute (BAR2 uncached [host §6.4]) |
| mmap fault, `Backing::Vram` | none: `pci_resource_start(pdev, 1) + bar1_offset`, valid by the offset identity in §5.7 |
| `SinkOps::channel_fault` | RCU lookup tag → slice; take slice mutex; `Device::channel_error(st, b, userd_page + arenas.userd.first, rc_type, status, fault_va, access)` |
| `SinkOps::gpu_fatal` | queue the parent's existing `fatal_work` (→ every slice FAILED, parent DRAINING/FAILED [host §8.3]) |
| unbind [host §3.1] | after `mdev_unregister_parent`: `host_rm_detach` |

### 9.3 Gaps on our side (adapter work, not upstream)

- **A-1. Pinned frames for `describe`.** `nv_rs_vgpu_pin` in `vgpu_mdev.c` drops the page array after `vfio_pin_pages`, so `RmBackend::describe` only has IOVAs. Fix: keep the frames per pinned run, e.g. in a per-slice xarray keyed by IOVA page number and filled by `nv_rs_vgpu_pin`. Add a lookup FFI that `RmBackend::describe` uses to build `PinnedRun`s. Unpin removes the entries.
- **A-2. Inbound FFI.** Add `nv_rs_vgpu_slice_notify(blob, cookie, …)` (atomic, under the slice event spinlock, calls `Device::notify` and returns whether to queue work). Add `nv_rs_vgpu_slice_channel_error(h, blob, …)` (slice mutex held, calls `Device::channel_error`). Add the C `SinkOps` table with an RCU-protected tag → slice map in `vgpu_mdev.c`.
- **A-3. Real `Backing::Slot` path.** `nv_rs_vgpu_backing_pfn` handles kind 1 only in fake mode. Add the `userd_page` lookup (through a Rust FFI that returns the frame and cache attribute) and the matching `pgprot`.
- **A-4. ARMING.** Replace the `MODE_REAL` early return in `nv_rs_vgpu_parent_arm` and the empty `CLayout` in `nv_rs_vgpu_attach` with §9.2.
- **B-1. Owner on every `Backend` call (proposed trait change).** `free`, `control`, `map_va`, `unmap_va`, `tsg_*` take a host client but no owner. Preferred: add `owner: u32` (or `&Partition`) to those methods; `Device` always knows its partition. Alternative: the adapter keeps a host-client → owner table. The trait change keeps `HostRm`'s owner check meaningful, because the adapter then asserts the owner it believes, and RM verifies it.

## 10. Acceptance tests

The tests are a conformance suite over `HostRm`, written once (`tests/host_rm_conformance.rs`, `no_std`-compatible core with a std test harness). It runs:
- (a) against `FakeHostRm` in `cargo test`, in CI;
- (b) against the real implementation on the lab GPU, from a test-only kernel module build (`--cfg nv_rs_host_rm_conformance`) that loads with `vgpu_host=1` and runs the suite before arming.

`FakeHostRm` is ours: an in-memory model in the style of `vgpu_host/fake.rs`. It records every allocation's FB range and owner, every DMA mapping, every BAR1 PTE and every invalidate sequence number. It can inject faults, hangs and slow preempts, and it checks re-entrancy with a thread-local "inside `HostRm`" flag that panics if a sink runs while it is set.

The same suite also drives `RmBackend` over `FakeHostRm`. All existing host suites (`H-*` in [host §12]) then cover the adapter in CI.

Owner tagging and isolation:
- **H7-OWN-1** Every object, including implicit ones the fake models (instance block, USERD, page tables, context buffer per GR channel), reports the domain's tag. Random alloc trees, ≥ 10⁴ objects × `NV_RS_FUZZ_ITERS`.
- **H7-OWN-2** For every function taking handles: a handle of domain B used by A, a host client handle, and a never-allocated handle all give `NV_ERR_INVALID_OBJECT_HANDLE`. The three responses are byte-identical, params untouched (E-1).
- **H7-OWN-3** Duplication across owners refused from both directions (host → tagged, tagged → host, A → B).
- **H7-OWN-4** `range`/`page`/`bar1` arguments outside the domain → `NV_ERR_INVALID_OWNER`, no side effect.

Privilege:
- **H7-PRIV-1** `PRIVILEGED_CHANNEL`, `bIsCallingContextVgpuPlugin`, `hTargetClient`/`hTargetDevice` ≠ 0 → refused.
- **H7-PRIV-2** Each class of §8.3's list through `alloc` → refused.
- **H7-PRIV-3** For every class with an `NvP64` field (enumerated from the 580.178.04 headers by the ABI generator), any non-zero pointer → `NV_ERR_INVALID_ARGUMENT`, and the fake asserts that nothing was dereferenced.
- **H7-PRIV-4** Requests for `RS_ACCESS_NICE`/`DEBUG`/`PERFMON` → refused. A domain client's effective rights mask has only `DUP_OBJECT`.
- **H7-PRIV-5** Each control group of §8.6 → `NV_ERR_INSUFFICIENT_PERMISSIONS`. `EVENT_SET_NOTIFICATION` for index 37 and `event_alloc` for index 37 → refused.
- **H7-PRIV-6** A tagged channel always has the deny-physical-CE flag set, whatever params said.

Placement and accounting:
- **H7-PLACE-1** Property: after random alloc/free sequences, every FB byte the fake has handed out for domain *d* lies in `d.vram`. Host allocations never land in `Arenas::vram`.
- **H7-PLACE-2** Exhausting `vram_budget` or the range → `NV_ERR_NO_MEMORY`, nothing allocated, no fallback (the fake fails the test on any host-heap or sysmem allocation for a tagged client).
- **H7-PLACE-3** `Σ vram_consumed` of live objects == `domain_usage().vram_consumed` == the adapter's `vram_used`. All three return to 0 after `domain_destroy`.
- **H7-PLACE-4** `map_va` with each denied `NVOS46` flag, and `unmap_va` with `DEFER_TLB_INVALIDATION_TRUE` → refused.

USERD (H11):
- **H7-USERD-1** Channel alloc with `userd_page = p` places USERD at offset 0 of page *p*. `userd_page(p)` names a frame whose bytes `0x88..0x90` the fake's executor updates as `GPGet`, and `channel_progress` reads them back.
- **H7-USERD-2** Missing `userd_page` on a channel class, `userd_page` on a non-channel class, page in use, page outside domain → the four statuses of §5.5 item 4.
- **H7-USERD-3** Property: no two live channels (any owners, host included) share a USERD page. Host channels never use the arena.
- **H7-USERD-4** A page is zero when a channel is placed on it, after a previous channel of another domain wrote it.

BAR1:
- **H7-BAR1-1** `bar1_map` outside the domain's BAR1 or FB range → `NV_ERR_INVALID_OWNER`. Overlap with a mapped page → `NV_ERR_STATE_IN_USE`.
- **H7-BAR1-2** After `bar1_unmap` returns, the fake's BAR1 invalidate sequence has advanced past the unmap. A read through the old offset no longer reaches the VRAM.
- **H7-BAR1-3** Offset identity: for random maps, `bar1_base + x` resolves to `fb_offset + x`.

Guest memory and revocation:
- **H7-DESC-1** `free` of a `mem_describe` object leaves zero DMA mappings and zero descriptor references for its frames. The same holds for `client_free`, `domain_destroy`, a `free` that returns an error (injected) and any call after `dma_kill`.
- **H7-DESC-2** RM never calls pin/unpin or any adapter hook. The fake's VFIO stub panics if it is called from inside `HostRm`.
- **H7-DESC-3** Revocation race (with H-DMA-2): 10⁵ iterations of describe/map/submit against concurrent `unmap_va` + `tsg_preempt` + `free` from a second thread. No frame is DMA-mapped after `free` returns.

Events and faults:
- **H7-EV-1** `notify` runs in atomic context (the fake calls it with a spinlock held and a "may not sleep" flag). A sink that calls `HostRm` from `notify` panics the test.
- **H7-EV-2** After `domain_destroy` returns, injected notifications and faults for that owner produce no sink call. A destroy racing 10⁴ injected notifications ends with zero callbacks after return.
- **H7-EV-3** Notifications from domain A's objects reach only A's events.
- **H7-FLT-1** An injected fault on A's channel → exactly one `channel_fault` to A with correct `h_channel`, `h_tsg`, `userd_page`, `rc_type`, `fault_va`, `access`. B, C and the host see nothing. The TSG is disabled until `tsg_recover`. A second fault before recovery is coalesced.
- **H7-FLT-2** A fault on an untagged host channel → no sink call (bare-metal path).
- **H7-FLT-3** A fault the fake marks unattributable or in host engine state → `gpu_fatal` once to every sink.
- **H7-FLT-4** Attribution does not follow guest-writable data: domain A overwrites its USERD page with B's values, then faults. The fault goes to A.
- **H7-FLT-5** No sink is called from inside any `HostRm` call (re-entrancy flag), including a fault injected during `unmap_va`.
- **H7-REC-1** `tsg_recover(write_notifier = false)` never writes the error notifier memory. With `true` it writes it exactly once. A recovery failure (injected) returns `Err`.

Scheduling:
- **H7-SCHED-1** `tsg_schedule` sets exactly the four fields. Values outside [256, 8000] µs are refused.
- **H7-SCHED-2** `gpu_nice` with a renice storm on the QEMU process leaves tagged TSGs unchanged; `tsg_owner` returns the tag. `gpu-prio` shows `slice <uuid>` and refuses writes naming them.
- **H7-SCHED-3** `tsg_preempt` on a hung TSG (injected) returns `NV_ERR_TIMEOUT` within `timeout_ms` + 10 ms and leaves the TSG disabled. `timeout_ms` > 1000 → refused.
- **H7-SCHED-4** No tagged TSG ever has a non-preemptible compute mode. The fake asserts this on every context creation and on every preemption-mode control.

Scrub, DMA kill, lifecycle:
- **H7-SCRUB-1** After `scrub`, every byte of the range reads 0 in the fake. A range outside `Arenas::vram` → `NV_ERR_INVALID_LIMIT`. A range overlapping a domain with live clients → `NV_ERR_STATE_IN_USE`. An injected CE hang → `NV_ERR_TIMEOUT` within the bound.
- **H7-KILL-1** `dma_kill` from atomic context, twice. Bus Master reads 0. Every later GPU-touching call returns `NV_ERR_GPU_IS_LOST` within 10 ms. Every sink gets `gpu_fatal(GpuLost)` once, never from inside `dma_kill`. Simulated RM resume paths do not set Bus Master again.
- **H7-LIFE-1** `attach` twice → `NV_ERR_IN_USE`. `reserve_arenas` twice → `NV_ERR_INVALID_STATE`. `detach` with a live domain → `NV_ERR_STATE_IN_USE`. After clean destroy and detach, the fake's allocation tables are empty.
- **H7-LIFE-2** Property (seeded fuzz, `NV_RS_FUZZ_ITERS`): random sequences of every function over 3 domains. Invariants: all of §8 holds after every step; all usage counters return to 0 after the domains are destroyed; no leaked DMA mapping, BAR1 PTE or USERD page.
- **H7-LEAK-1** Output params of every `alloc`/`control` the suite issues on tagged objects contain no value in the fake's kernel-VA, DMA-address or host-physical ranges (the fake allocates those from distinctive, recognisable ranges). FB offsets appear only in documented output fields.
- **H7-CTX-1** (kernel build, lockdep + `CONFIG_DEBUG_ATOMIC_SLEEP`) The suite runs each per-domain call with a mutex held, `notify` under a spinlock, and the `dma_unmap`-path calls from a context that holds a mutex ranked like type1's `device_list_lock`. No lockdep splat, no sleep-in-atomic warning.

Silicon (our lab GPU, through the hardware gate [H-R12]):
- **H7-HW-1** The conformance suite (b) passes on GP102.
- **H7-HW-2** USERD at a host-chosen page, verified by GPFIFO submission through the guest-visible BAR2 page. This is nvpv C-SUB-1, and it decides H11.
- **H7-HW-3** Placement on silicon: after random allocations, the adapter reads `domain_usage` and checks every page table and instance block it can see through public queries against the range. A BAR1 read of another domain's range through a window is refused at `bar1_map`.
- **H7-HW-4** nvpv C-SEC-8..11 [R-16], which depend on S-3/S-4 holding in the real RM.

## 11. Proposed upstream process

1. Open a public RFC issue with §0-§8 and §12 (this document). We do not change RM internals ourselves; the RM side is upstream's (see the README).
2. Upstream implements `HostRm` behind a Cargo feature (e.g. `host-rm`). Their PR includes the conformance suite (§10). We supply `FakeHostRm` and the suite as a separate clean PR they can take first.
3. We submit the adapter (§9.2, §9.3) with the mdev host PR, against the trait only. CI runs it on `FakeHostRm` until the real implementation exists.
4. Hardware: H7-HW-1..4 on our lab GPU, before H-HW-2 [H-R12].

If upstream prefers different names or splits (e.g. putting the sink into the existing event-callback machinery), the contract in §5-§8 and the tests in §10 are what we need. Function names are negotiable.

## 12. Dependencies on public RM concepts

All from NVIDIA open-gpu-kernel-modules **580.178.04** (MIT), under `src/common/sdk/nvidia/inc/`:

| Concept | Header | Used for |
|---|---|---|
| `NvHandle`, `NvP64`, `NV_STATUS` | `nvtypes.h`, `nvstatuscodes.h` | handles, pointer refusal, every status in §7 |
| `NV01_ROOT` client, `NV0000_ALLOC_PARAMETERS` (`hClient`, `processID`, `pOsPidInfo`) | `class/cl0000.h` | `client_alloc` |
| `NV04_ALLOC` / `NVOS21_PARAMETERS`, `NVOS64_PARAMETERS` (`hObjectNew` 0 = generate, `pRightsRequested`) | `nvos.h` | `alloc` semantics, RM-generated handles |
| `NV01_FREE` / `NVOS00_PARAMETERS` | `nvos.h` | `free`, descendant freeing |
| `NV04_CONTROL` / `NVOS54_PARAMETERS`, `NVOS54_FLAGS_IRQL_RAISED`, `_LOCK_BYPASS`, `_FINN_SERIALIZED` | `nvos.h` | `control`; flags never applied |
| `NV04_MAP_MEMORY_DMA` / `NVOS46_PARAMETERS`, `NVOS46_FLAGS_*`, `NVOS46_FLAGS2_*` | `nvos.h` | `map_va` |
| `NV04_UNMAP_MEMORY_DMA` / `NVOS47_PARAMETERS`, `NVOS47_FLAGS_DEFER_TLB_INVALIDATION` | `nvos.h` | `unmap_va` |
| `NV_MEMORY_ALLOCATION_PARAMS` (`owner`, `offset`, `rangeLo`/`rangeHi`), `NVOS32_ALLOC_FLAGS_*` incl. `USE_BEGIN_END`, `KERNEL_MAPPING_MAP` | `nvos.h` | explicit VRAM, placement [R-6, R-7] |
| `NV01_MEMORY_LOCAL_USER` (`0x40`), `NV01_MEMORY_SYSTEM` (`0x3E`), `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (`0x71`), `NV01_MEMORY_VIRTUAL` (`0x70`), `NV50_MEMORY_VIRTUAL` (`0x50A0`) | `class/cl0040.h`, `cl003e.h`, `cl0071.h`, `cl0070.h`, `cl50a0.h` | object kinds |
| `FERMI_VASPACE_A` (`0x90F1`), `NV_VASPACE_ALLOCATION_PARAMETERS`, `NV_VASPACE_ALLOCATION_FLAGS_*` | `class/cl90f1.h`, `nvos.h` | VA spaces, `RETRY_PTE_ALLOC_IN_SYS` refusal |
| `NV01_DEVICE_0`, `NV0080_ALLOC_PARAMETERS` (`hTargetClient`, `hTargetDevice`) | `class/cl0080.h` | device parent of `mem_describe`, R-8 |
| `NV20_SUBDEVICE_0`; `NV2080_ENGINE_TYPE_*` | `class/cl2080.h`; `class/cl2080_notification.h` | `engine_type` in faults |
| `NV01_EVENT`, `NV0005_ALLOC_PARAMETERS`, `NV0005_NOTIFY_INDEX_*` | `class/cl0005.h` | `event_alloc` |
| `NV01_EVENT_KERNEL_CALLBACK_EX` (`0x7E`), `NVOS10_EVENT_KERNEL_CALLBACK_EX`, `Callback5ArgVoidReturn`; `NV01_EVENT_OS_EVENT` (`0x79`), `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) | `nvos.h` | sink `notify` semantics; classes refused through `alloc` |
| `NV2080_NOTIFIERS_RC_ERROR` (37) | `class/cl2080_notification.h` | refused index [H-R15] |
| `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` | `ctrl/ctrl2080/ctrl2080event.h` | event arming; index 37 refused |
| `KEPLER_CHANNEL_GROUP_A` (`0xA06C`), `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (`bIsCallingContextVgpuPlugin`) | `class/cla06c.h`, `nvos.h` | TSGs |
| `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE`, `_SET_TIMESLICE`, `_SET_INTERLEAVE_LEVEL`, `_PREEMPT`, `_PREEMPT_MAX_MANUAL_TIMEOUT_US`, `_MAKE_REALTIME`, `_PROGRAM_VIDMEM_PROMOTE` | `ctrl/ctrla06c.h` | `tsg_schedule`, `tsg_preempt`, §8.6 |
| `NVA06F_CTRL_CMD_*` channel scheduling controls, `NV906F_CTRL_CMD_RESET_CHANNEL` | `ctrl/ctrla06f/*.h`, `ctrl/ctrl906f.h` | §8.6 refusals; recovery semantics |
| `NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE` | `ctrl/ctrl2080/ctrl2080gr.h` | preemption mode [G8] |
| `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2`, `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` | `ctrl/ctrl0080/ctrl0080gpu.h`, `ctrl/ctrl2080/ctrl2080gpu.h` | `class_list`, `engine_list` |
| `NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO` | `ctrl/ctrl2080/ctrl2080bus.h` | meaning of `caps().bar1_size` (OPEN-H2) |
| `PASCAL_CHANNEL_GPFIFO_A` (`0xC06F`), `Nvc06fControl` (`GPGet` 0x88, `GPPut` 0x8C), `NVC06F_GP_ENTRY1_PRIV_KERNEL`, `NVC06F_MEM_OP_*` | `class/clc06f.h` | USERD page layout, `channel_progress`, R-16 |
| `NV_CHANNEL_ALLOC_PARAMS`, `NVOS04_FLAGS_PRIVILEGED_CHANNEL`, `NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE`, `hObjectError`, `hUserdMemory`/`userdOffset` | `alloc/alloc_channel.h` | §5.5 item 4, §8.3 |
| `PASCAL_DMA_COPY_A`/`_B` (`0xC0B5`/`0xC1B5`): `SET_REMAP_CONST_A`, `SET_REMAP_COMPONENTS`, `LAUNCH_DMA_REMAP_ENABLE`, `SET_SEMAPHORE_A`, `LAUNCH_DMA`, `SET_{SRC,DST}_PHYS_MODE` | `class/clc0b5.h`, `class/clc1b5.h` | `scrub` (host-owned); R-16 C-SEC-8 |
| `RS_ACCESS_DUP_OBJECT`, `RS_ACCESS_NICE`, `RS_ACCESS_DEBUG`, `RS_ACCESS_PERFMON` | `rs_access.h` | §8.1, §8.3 |
| PTE privilege bit (`NV_MMU_VER2_PTE_PRIVILEGE`) | open-gpu-doc `manuals/volta/gv100/dev_mmu.ref.txt`; Pascal `pascal/gp100-mmu-format.pdf` | §8.4 [R-16] |

Linux: `pci_clear_master`/`PCI_COMMAND_MASTER` (`include/uapi/linux/pci_regs.h`), `pci_resource_start`, `dma_map_page`/`dma_unmap_page` (`Documentation/core-api/dma-api.rst`), `vmf_insert_pfn`, `vfio_pin_pages` and the type1 `dma_unmap` contract [H-R2], RCU (`Documentation/RCU/whatisRCU.rst`).

nvdriver (public signatures and docs only): `transport::RmBackend` (`src/nvidia/src/transport.rs`), whose doc comment says the adapter copies buffers and the backend enforces ownership. `HostRm` is the slice-side counterpart. Also `docs/GPU_NICE.md` and the `gpu_nice.rs` public constants (`CMD_TSG_SET_TIMESLICE` etc.), for §8.7.

## 13. OPEN items

| ID | Item | Class | Resolution path |
|---|---|---|---|
| OPEN-H7-1 | Does nvdriver already have an in-kernel client path (no file descriptor) that can carry an owner tag and user privilege? If yes, `HostRm` is a façade over it | Upstream answer | Upstream maintainers, from their own code. Not resolvable by us under our clean-room rules (README) |
| OPEN-H7-2 | USERD aperture on GP102 (VRAM via BAR1, or system memory) and whether per-channel placement at a chosen page works (= H11) | Upstream + silicon | Upstream implements `AllocExt::userd_page`; C-SUB-1 / H7-HW-2 confirms |
| OPEN-H7-3 | Offset identity between BAR1 offsets and BAR1 PCI resource offsets on GP102, and how much BAR1 the host keeps for itself | Upstream + silicon (with OPEN-H2) | `caps()` reports it; `lspci -vv` on the lab host |
| OPEN-H7-4 | Implicit **system-memory** allocations RM makes for channels, TSGs or contexts on Pascal (e.g. fault/method buffers, ctxsw buffers). §8.4 forbids them for tagged clients | Upstream answer, then spec change if any exist | Upstream lists them. Each one gets a per-domain budget and a privileged-only GPU mapping, or a move into the domain's VRAM range |
| OPEN-H7-5 | Full classification of controls refused on tagged objects beyond §8.6's groups | Upstream + allowlist review | Upstream's permission model plus our allowlist; the allowlist stays the first gate |
| OPEN-H7-6 | Whether channel IDs can be reserved as a contiguous range per domain on Pascal, or only counted | Upstream answer | If only counted, `IdRange` becomes a count; S-10 still holds |
| OPEN-H7-7 | Default scrub timeout and CE choice (which CE instance the host uses so a busy slice cannot delay a scrub) | Silicon (H-HW-3) | Measure; start with 5 s per 3 GiB |
| OPEN-H7-8 | Whether RM's existing RC path can be told "deliver to sink, do not kill" per channel, or needs a new branch | Upstream answer | Contract §5.8/§5.9 either way |
| OPEN-H7-9 | Whether `gpu_nice`'s tracking can key on `tsg_owner` cheaply, and its `gpu-prio` output format for slices | Upstream (gpu_nice owners) | §8.7 |
| OPEN-H7-10 | CILP availability (host OPEN-H5, #545) | Upstream + silicon | `caps().compute_cilp` |
| OPEN-H7-11 | Owner-tag width. `u32` matches our `Partition::tag`; upstream may want a pointer-sized cookie | Upstream preference | Any width ≥ 32 bits works |
| OPEN-H7-12 | Our trait change B-1 (owner on every `Backend` call) vs an adapter-side table | Ours | Prefer B-1 |

Host spec items this RFC closes or narrows once implemented: OPEN-H7 (interface defined; implementation upstream), OPEN-H11 (contract in §5.5 item 4; silicon proof via H7-HW-2).

## 14. Sources

- Our specs: `mdev-host.md` (full, incl. H-R1..H-R18), `nvpv-protocol.md` (§10-§16, R-6..R-24), and the README.
- Our own host code (not yet submitted): `src/nvidia/src/vgpu_host/{backend,mod,rc,device,dispatch,fake,events}.rs` (excerpts), `src/nvidia/kernel/vgpu_host.rs` (RmBackend stub, FFI list, arming), `kernel-open/nvidia/vgpu_mdev.c` (pin, backing PFN, attach). All checked to contain no closed-binary symbols or decompiler labels.
- open-gpu-kernel-modules 580.178.04 SDK headers listed in §12.
- nvdriver files (public interfaces only): `src/nvidia/src/transport.rs` (trait signature and module doc), `src/nvidia/src/gpu_nice.rs` (public constants only), `docs/GPU_NICE.md` (headings and "How It Works").
- Linux: PCI, DMA API, VFIO type1 `dma_unmap` contract as cited in the host spec's H-R2.

---

## Review edits (third-party clean-room review, 2026-12-07)

Every edit below is **normative**. Where it conflicts with earlier text, the edit wins. Verdict: approved with these edits. B-1 (H7-R13) and OPEN-H7-14 were decided afterwards (last section).

### H7-R1 (§5) The complete trait, including the missing `map_va`/`unmap_va`
`map_va` and `unmap_va` appeared in §6.1 and §9.1 but had no signature. The interface is this one trait. Method semantics are as in §5 plus the edits below.

```rust
pub trait HostRm: Sync {
    // §5.2
    fn caps(&self) -> HostCaps;
    fn class_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;
    fn engine_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;
    // §5.3
    fn reserve_arenas(&self, req: &ArenaRequest) -> Result<Arenas, NvStatus>;
    // §5.4
    fn domain_create(&self, d: &DomainDesc, sink: Sink) -> Result<(), NvStatus>;
    fn domain_destroy(&self, owner: OwnerTag, preempt_timeout_ms: u32) -> DestroyOutcome;
    fn domain_usage(&self, owner: OwnerTag) -> Result<DomainUsage, NvStatus>;
    // §5.5
    fn client_alloc(&self, owner: OwnerTag) -> Result<Handle, NvStatus>;
    fn client_free(&self, owner: OwnerTag, h_client: Handle);
    fn alloc(&self, owner: OwnerTag, h_client: Handle, h_parent: Handle, class: u32,
             params: &mut [u8], ext: &AllocExt) -> Result<AllocResult, NvStatus>;
    fn free(&self, owner: OwnerTag, h_client: Handle, h_object: Handle) -> Result<(), NvStatus>;
    fn control(&self, owner: OwnerTag, h_client: Handle, h_object: Handle, cmd: u32,
               params: &mut [u8]) -> Result<(), NvStatus>;
    // §5.6 + H7-R5
    fn mem_describe(&self, owner: OwnerTag, h_client: Handle, h_device: Handle,
                    runs: &[PinnedRun], attr: MemAttr) -> Result<Handle, NvStatus>;
    fn mem_revoke(&self, owner: OwnerTag, h_client: Handle, h_memory: Handle,
                  preempt_timeout_ms: u32) -> DestroyOutcome;                 // infallible
    fn event_alloc(&self, owner: OwnerTag, h_client: Handle, h_parent: Handle,
                   notify_index: u32, cookie: u64) -> Result<Handle, NvStatus>;
    // GPU VA (NV04_MAP_MEMORY_DMA / NV04_UNMAP_MEMORY_DMA semantics, nvos.h)
    fn map_va(&self, owner: OwnerTag, m: &MapVa) -> Result<u64 /* VA */, NvStatus>;
    fn unmap_va(&self, owner: OwnerTag, h_client: Handle, h_dma: Handle, h_memory: Handle,
                va: u64) -> Result<(), NvStatus>;
    // §5.7 + H7-R9
    fn bar1_map(&self, owner: OwnerTag, bar1: Bar1Range, fb_offset: u64, cache: CpuCache)
        -> Result<(), NvStatus>;
    fn bar1_unmap(&self, owner: OwnerTag, bar1: Bar1Range);
    fn userd_page(&self, owner: OwnerTag, page: u32) -> Result<UserdPage, NvStatus>;
    fn channel_progress(&self, owner: OwnerTag, page: u32) -> Result<(u32, u32), NvStatus>;
    // §5.8 + H7-R7, H7-R8
    fn tsg_schedule(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, s: &TsgSched)
        -> Result<(), NvStatus>;
    fn tsg_preempt(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, timeout_ms: u32)
        -> Result<(), NvStatus>;
    fn tsg_recover(&self, owner: OwnerTag, h_client: Handle, h_tsg: Handle, write_notifier: bool)
        -> Result<(), NvStatus>;
    fn tsg_owner(&self, h_client: Handle, h_tsg: Handle) -> Option<OwnerTag>;
    fn scrub(&self, fb: FbRange, timeout_ms: u32) -> Result<u64, NvStatus>;
    fn dma_kill(&self);
}
```

- `map_va`:
  - `m.fixed_va = Some(va)` maps at `va`, with `NVOS46_FLAGS_DMA_OFFSET_FIXED` semantics; `None` lets RM choose.
  - It returns the GPU VA.
  - `m.flags`/`m.flags2` are checked against §8.4. `kindOverride` is not offered, because `PAGE_KIND_OVERRIDE` is refused.
  - `h_dma` MUST be a tagged VA space (or VA object) of `h_client`.
  - `h_memory` MUST be a memory object of the same client: VRAM, `mem_describe` or virtual.
- `unmap_va` removes the whole mapping at `(h_dma, va)` (`NVOS47_PARAMETERS.size = 0` semantics; host spec H-R18). It fails with `NV_ERR_INVALID_OBJECT_HANDLE` if `h_memory` is not the mapped object. It returns after the TLB invalidate completes (S-8).

### H7-R2 (§4, §5.1, §5.9) Sound Rust ownership; no C mirror
- `host_rm_attach(gpu) -> Result<HostRmAttachment, NvStatus>`. `HostRmAttachment` is an owned, `!Clone`, `Sync` token that dereferences to `dyn HostRm`.
- `host_rm_detach(a: HostRmAttachment) -> Result<(), (HostRmAttachment, NvStatus)>` hands the token back on failure.
- The adapter keeps the token in the parent and lends `&HostRmAttachment` to per-slice calls. Reason: a `&'static` reference that `detach` invalidates is unsound and would not pass upstream Rust review.
- `ChannelFault` is `#[repr(C)]`. `FatalReason` is `#[repr(u32)]` with explicit values: `Unattributed = 1`, `HostEngineState = 2`, `RecoveryFailed = 3`, `GpuLost = 4`, `RmFatal = 5`.
- `SinkOps` stays `#[repr(C)]`. `Sink` is declared `unsafe impl Send + Sync`: the adapter guarantees that `ctx` stays valid for the sink lifetime of §6.3.
- The "C ABI mirror" in §1 is dropped: both sides are Rust. A C mirror is added later only if a C caller appears.
- `FbRange`/`Bar1Range` comments: alignment is "as each function requires". `reserve_arenas` returns 64 MiB (VRAM) / 64 KiB (BAR1) alignment; `bar1_map` accepts 4 KiB.

### H7-R3 (§9.2, §5.4) Domain lifetime = open → close
§9.2 re-created the domain after reset only, so a slice that was closed and then reopened had no domain. Replace the rows as follows:

| Step | `HostRm` |
|---|---|
| mdev create | `scrub(partition)` only (no domain) |
| `open_device` | `domain_create(...)` before the slice reaches OPENED; failure → open fails `-EIO` |
| close | `Device::close` frees objects through `Backend`, then `domain_destroy`, unpin, `scrub(partition)` |
| reset | `domain_destroy`, unpin, `scrub`, then `domain_create` with the same ranges |
| mdev remove | `scrub` only (the domain is already gone after close); `domain_destroy` stays a safe no-op |

New test **H7-LIFE-3**: close → reopen has a live domain, and reset re-creates it with identical ranges. Fake and kernel.

### H7-R4 (§6.3, §9.2) Sinks never block (fixes a deadlock)
`domain_destroy` is called with the slice mutex held (close/reset) and waits for in-flight callbacks. A sink that takes the slice mutex therefore deadlocks. New rules:
- **R-LOCK-4.** Sink callbacks MUST NOT take any mutex or sleeping lock, and MUST NOT call `HostRm`. They may take spinlocks and queue work. `channel_fault` and `gpu_fatal` stay sleepable on the RM side, so RM can call them from deferred work, but the adapter's implementation copies the record into a per-slice bounded fault FIFO (coalesced per TSG, matching §5.9's one episode per TSG) and queues the slice worker. The worker then calls `Device::channel_error` and `tsg_recover` under the slice mutex.
- §6.3's "they MAY call `HostRm`" is deleted.
- §9.2 rows change to: `SinkOps::channel_fault` → RCU lookup tag → slice; push into the fault FIFO under the slice's event spinlock; queue work. `SinkOps::gpu_fatal` is unchanged (it queues `fatal_work`).
- Work items that run after `domain_destroy` returned drop fault records whose domain generation is stale.
- New test **H7-SINK-1**: `domain_destroy` with the slice mutex held, while 10⁴ faults and notifications are injected. No deadlock, and no callback after return.

### H7-R5 (§5.6, §6.2, §8.8) `mem_revoke`: one call for the type1 `dma_unmap` path
`mem_revoke(owner, h_client, h_memory, preempt_timeout_ms) -> DestroyOutcome` is infallible and performs R-10/H-R16 steps 1-4 for one `mem_describe` object:
1. remove every GPU mapping of the object in every VA space of the domain;
2. complete the TLB invalidates;
3. preempt every TSG of the domain (including channels without an explicit TSG, H7-R8) whose VA space mapped the object, **concurrently**, and wait once, bounded by `preempt_timeout_ms`. On timeout, do the equivalent of `dma_kill` first and return `GpuFatal`;
4. release every DMA mapping and memory descriptor, then free the RM object. The handle becomes invalid.

Further rules:
- When it returns, the caller may unpin.
- It needs no adapter lock and MUST be safe concurrently with any other call on the same domain.
- It is **linearizable** against `map_va`, `free`, `alloc` and `control` that name the object. A `map_va` that has not completed before `mem_revoke` takes effect fails with `NV_ERR_INVALID_OBJECT_HANDLE`, and no mapping of the object survives `mem_revoke`.
- Bound: `preempt_timeout_ms` + invalidate time, independent of the number of TSGs. (The previous per-TSG loop was bounded only by 512 × timeout.)
- §6.2 "inside VFIO type1's `dma_unmap` callback" now lists `mem_revoke` and `dma_kill` only.
- New test **H7-REV-1**: 10⁵ iterations of `mem_revoke` against concurrent `map_va`/`free` of the same object from a second thread. No mapping survives, no DMA mapping remains, and the time stays within the bound.

### H7-R6 (§6.1, §6.2) Concurrency within a domain; H-R19 compatibility
- §6.1 "for the same domain under the slice mutex" is replaced: calls on the same domain MAY be concurrent. RM serialises internally as needed. The adapter serialises everything except `mem_revoke`, `dma_kill`, `userd_page` and `channel_progress`.
- `mem_describe` MUST NOT wait for the GPU and MUST NOT take any lock that RM holds across a GPU wait. Its time is bounded, O(pages). It is then callable under the adapter's `pin_lock` (host spec H-R19). The adapter records the pins and creates the object atomically with respect to `dma_unmap`.
- Lock order with H-R19 adopted:
  - parent → slice → `pin_lock` → RM;
  - type1 `device_list_lock` → `pin_lock` → RM.
- Under `pin_lock` the adapter makes no vfio or mm call (in particular no `vfio_dma_rw` or `vfio_pin_pages`) and no waiting `HostRm` call.
- The `dma_unmap` sequence (adapter, A-9):
  1. under `pin_lock`: bump the generation, mark the hit objects revoked, take their pin records;
  2. drop `pin_lock`;
  3. `mem_revoke` each object;
  4. unpin;
  5. queue `EV_MEM_REVOKED` through the event spinlock FIFO.

  The slice mutex is not taken.
- If OPEN-H7-14 picks "iommufd only" instead, these rules still hold. They are then simply looser than needed.
- New test **H7-CTX-2** (L1 kernel harness, lockdep): lock classes ranked like type1's `iommu->lock` → `device_list_lock` (the registration order), `pin_lock`, slice mutex and RM. It runs the worker, `dma_unmap`, device registration and sinks concurrently. No lockdep report.

### H7-R7 (§5.8 `tsg_recover`, R-23) Who writes error notifiers
- RM writes the bound error notifier in `tsg_recover(write_notifier = true)` **only if it lies in the domain's VRAM range**.
- RM never CPU-writes, CPU-maps or kernel-maps `mem_describe` frames, for any reason. It only DMA-maps them. A `mem_describe`-backed notifier is never written by RM.
- `NV04_MAP_MEMORY` (CPU mapping) of a `mem_describe` object by a tagged client is refused.
- The adapter writes sysmem notifiers itself: the `NvNotification` layout (`nvgputypes.h`), with the values from `ChannelFault`. It writes through its own pin records (A-1), with `kmap_local_page`, under `pin_lock`, only if the object is not revoked, and before it posts `EV_CHANNEL_ERROR`. It never uses `vfio_dma_rw` under `pin_lock`.
- H-R16 step 4 ("destroy host kernel mappings") is then vacuous on the RM side and is checked by H7-DESC-1.
- H7-REC-1 gains: a `mem_describe`-backed notifier is never written by RM, even with `write_notifier = true`.

### H7-R8 (§5.5, §5.8, §5.9) Channels without an explicit TSG
Our allowlist allows `PASCAL_CHANNEL_GPFIFO_A` with a `Device` parent (`allow.rs:642`). Such a channel runs in an implicit TSG with no client handle. Rules:
- `tsg_schedule`, `tsg_preempt` and `tsg_recover` accept, as `h_tsg`, a tagged channel that is not in an explicit TSG. They apply to that channel's implicit TSG. `tsg_owner` does the same.
- `ChannelFault.h_tsg` is the explicit TSG handle, or `h_channel` when there is none. It is never 0 for a tagged channel.
- `mem_revoke` and `domain_destroy` cover these channels.
- Adapter A-8 tracks such channels as scheduling units in `Device::tsgs`. Without that, `dma_unmap` never preempts them (an R-10 hole), `sched.rs` never schedules them, and `channel_error` never recovers them.
- New test **H7-REV-2**: a channel without an explicit TSG is preempted by `mem_revoke`, recovered after a fault, and scheduled.

### H7-R9 (§5.7 `userd_page`) No RM lock on the fault path; owner check
- New signature: `userd_page(owner, page)`. A page outside the owner's USERD range returns `NV_ERR_INVALID_OWNER`.
- It MUST take no RM lock and MUST NOT allocate. The result is computed from state that is immutable after `reserve_arenas`. Reason: the caller holds `mmap_lock` (mmap fault). An RM lock that RM elsewhere holds across a user copy or a fault would form an ABBA cycle with `mmap_lock`.
- `tsg_owner` has the same no-lock rule for atomic callers: RCU or lock-free.
- New test **H7-USERD-5**: `userd_page` is called with a lock ranked like `mmap_lock` held, while another thread holds RM's lock across a simulated user copy. No lockdep report.

### H7-R10 (§4 `HostCaps`, §6.1) Numeric bounds and params size
- `HostCaps` gains `max_wait_ms: u32`: the longest any call other than `scrub`, `tsg_preempt`, `mem_revoke` and `domain_destroy` may wait for the GPU, TLB or BAR1 invalidates included. Upstream fills it in. Suite (b) measures every call against it. §6.1's "RM's own control timeouts" is replaced by `max_wait_ms`.
- §6.1 "`params` ≤ 4096 bytes" becomes "`params` ≤ `max_params_size`" (16,384 under nvpv R-25, which is already in code, `profile.rs:67`). Params buffers are heap-allocated by the adapter, never on the stack.
- §14: in our current host code, `AllocReq` is now `AllocReq<'a>` with a borrowed `&Partition`.

### H7-R11 (§8.1, §8.5) S-1 and S-5 completions
- **S-1 add:** in-kernel RM consumers other than the `HostRmAttachment` holder (UVM bridge, modeset, `gpu_nice`, RM's own internal clients) cannot name, dup, map or export tagged objects. To them a tagged object does not exist. While a GPU is attached, no host UVM instance may register that GPU. See OPEN-H7-13.
- **S-5 add:**
  - Event payloads (`info32`, `info16`, `status`) delivered to a tagged event come only from the owner's own objects. They never carry host or other-domain data or addresses.
  - `ChannelFault` handles are host handles. The adapter translates them and never forwards them to a guest [nvpv §10.8].
  - `caps()` and `domain_usage()` return no physical or DMA addresses.
- The §8.5 list of address-returning functions becomes: `userd_page`, `reserve_arenas`, `AllocResult::fb_offset`.

### H7-R12 (§7) Status mapping under concurrent revocation
`NV_ERR_INVALID_OBJECT_HANDLE` for a handle from the adapter's own table:
- If the object (or an object it references) is marked revoked, the adapter answers `NVPV_E_RANGE` and does not fail the slice.
- Only an unrevoked handle is an adapter bug that sets the slice FAILED.

The adapter skips `free` of an object that `mem_revoke` already freed.

### H7-R13 (§9.3) Adapter gaps A-5..A-9 and the B-1 decision
- **B-1 (decided, ratify).** The owner is passed in every `HostRm` call, unchanged. On our side it is bound per slice: `RmBackend` becomes a per-call value `SliceRm<'a> { rm: &'a HostRmAttachment, owner: OwnerTag }`, built in `slice_call!` from the slice's own `Device::info.part.tag`. The `Backend` method signatures stay as they are. There is **no** adapter-side host-client → owner table. Reasons:
  - The owner comes from the executing slice, so it cannot be miswired per call site, and RM still verifies it.
  - A shared table would need locking from the atomic and `dma_unmap` paths, could go stale, and would defeat RM's check on a cross-wired entry.
  - The binding removes A-5's aliasing.
  - The fake mirrors it with `SliceFake<'a> { gpu: &'a FakeGpuLock, owner }`.
- **A-5. Per-parent `&mut` aliasing.** `with_backend!`/`host()` (`kernel/vgpu_host.rs:174-189, 309-315`) hand `&mut Host` to every slice worker concurrently, under only that slice's mutex. That is UB, and a data race on `FakeBackend` in fake mode now. Fix: slice calls get `&Host`. Parent state that slices read (`slice_resources`) lives behind the parent mutex or is copied into the slice at init. Backends are per-slice values (B-1).
- **A-6. Atomic notify path.** A-2's "atomic, under the slice event spinlock, calls `Device::notify`" aliases `&mut Device` with the worker and is replaced:
  - `SinkOps::notify` sets a per-event pending bit (a bitmap sized by the profile's event limit, `test_and_set_bit`), pushes the cookie into a spinlock FIFO only on the 0→1 transition (the coalescing of R-13), and queues work.
  - The worker calls `Device::notify` under the slice mutex.
- **A-7. Backend domain hooks.** `Device::close`/`reset` call `b.scrub` directly (`device.rs:435`). Add `Backend::domain_open(&Partition) -> Result<(), u32>` and `Backend::domain_close(&Partition, preempt_ms) -> DestroyOutcome`, called at the H7-R3 points. `FakeBackend` tracks domain liveness so that the H-* suites check the order (scrub only with no live domain clients).
- **A-8.** Channels without an explicit TSG count as scheduling units (H7-R8).
- **A-9.** If H-R19 is adopted: `pin_lock`, the generation, and the pin table keyed by IOVA page. The table holds frames (A-1), `h_client`/`h_memory` per object, and the revoked flags. Use the `dma_unmap` sequence of H7-R6. On a generation mismatch the worker unpins immediately, before any other call.
- `Backend::describe`'s `attr: u32` maps to `MemAttr` as nvpv §10.3 defines it. The adapter rejects unknown bits before the call.

### H7-R14 (§11) Upstream PR split
Upstream is asked for three PRs. Each carries its conformance subset, and each can be reviewed and merged on its own:
1. **Domains, tagging, privilege:** `attach`/`detach`, discovery, `domain_*`, `client_*`, `alloc`/`free`/`control`, S-1, S-2, S-3, S-6, E-1. Tests OWN, PRIV, LIFE-1.
2. **Placement:** `reserve_arenas`, `AllocExt`, USERD pages (H11), BAR1, `scrub`, `map_va`/`unmap_va`, `mem_describe`/`mem_revoke`. S-4, S-5, S-8, S-10. Tests PLACE, USERD, BAR1, DESC, REV, SCRUB, LEAK.
3. **Faults and scheduling:** sinks, `event_alloc`, `tsg_*`, `dma_kill`, `gpu_nice` exclusion. S-7, S-9. Tests EV, FLT, REC, SCHED, KILL, SINK, CTX.

### H7-R15 (§10) Where each test runs; real triggers on silicon
- **Statement of evidence:** a pass against `FakeHostRm` proves the adapter and the suite, never RM. The isolation claims G1-G8 rest only on suite (b) on silicon and on H7-HW.
- Fake-only by nature: none. Real-only: **H7-SCHED-2** (`gpu_nice` exists only in RM). Kernel-only: **H7-CTX-1/2** (L1 QEMU harness with lockdep, `CONFIG_DEBUG_ATOMIC_SLEEP`, KASAN), plus H7-USERD-5 in the kernel variant.
- Suite (b) drives real failures by public means:
  - **hung TSG:** a pushbuffer that spins on a semaphore acquire (`clc06f.h` semaphore methods) that is never released;
  - **MMU fault:** a CE copy (`clc0b5.h`) to an unmapped VA;
  - **submission:** a minimal in-kernel GPFIFO submitter that writes GPFIFO entries and pushbuffers into domain VRAM through a `bar1_map` window and `GPPut` through the `userd_page` frame.
- Only unattributable/host-engine faults, CE hang during `scrub`, and RM recovery failure need an upstream test hook: `#[cfg(nv_rs_host_rm_conformance)] trait HostRmInject`, absent from production builds (compile-time, as host spec H-R3 requires for the fake).
- **H7-HW-3 replaced** (page-table placement is not observable through public queries). On silicon:
  - `caps().vram_free` of the host heap is unchanged across 10⁴ tagged allocations;
  - allocating until `NV_ERR_NO_MEMORY` consumes `vram.len` ± one granule;
  - a guard pattern written through a test BAR1 mapping into arena VRAM outside the domain is intact afterwards.
- H7-HW runs on our lab host with the deployment's periodic slice check (host spec §9.3) paused, and restores it afterwards. H7-HW is blocked on upstream's real `HostRm`.

### H7-R16 (§13) OPEN items: classification and new items
| ID | Class |
|---|---|
| OPEN-H7-1 | upstream-only |
| OPEN-H7-2 | silicon (C-SUB-1 / H7-HW-2 decides; upstream implements first) |
| OPEN-H7-3 | silicon (`lspci -vv`, `caps()`; with OPEN-H2) |
| OPEN-H7-4 | upstream-only (answer), then a spec change if any exist |
| OPEN-H7-5 | upstream-only (plus our allowlist review) |
| OPEN-H7-6 | upstream-only |
| OPEN-H7-7 | silicon (H-HW-3) |
| OPEN-H7-8 | upstream-only |
| OPEN-H7-9 | upstream-only |
| OPEN-H7-10 | silicon (+ upstream #545) |
| OPEN-H7-11 | decision (upstream preference; any width ≥ 32 bits) |
| OPEN-H7-12 | decision: **decided** by H7-R13 (per-slice binding, owner in every call, no table); ratified (last section) |
| **OPEN-H7-13** (new) | upstream-only: which in-kernel RM consumers can reach other clients' objects; all must treat tagged objects as nonexistent (H7-R11) |
| **OPEN-H7-14** (new) | decision: adopt host H-R19 (`pin_lock` split, with H7-R5..R7), or require iommufd for slices. Reviewer recommends H-R19. Assumption to verify on the lab host: common VM managers still use the legacy type1 container, so "iommufd only" would need VM-manager changes |

## Decisions after review (2026-12-07)
- H7-12 / B-1: RATIFIED. The owner is passed on every HostRm call, bound per slice through a per-call `SliceRm { rm, owner }`. There is no adapter-side owner table.
- H7-14: H-R19 adopted (pin bookkeeping on a short `pin_lock`, safe with the legacy type1 container that common VM managers use). iommufd is NOT required.
- H7-11: the owner tag is u64.
