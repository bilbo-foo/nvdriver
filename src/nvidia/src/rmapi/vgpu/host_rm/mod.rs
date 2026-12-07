//! Host RM API for mediated GPU slices (`HostRm`, RFC #754 "H7").
//!
//! One in-kernel interface through which a slice adapter (a VFIO mdev parent driver)
//! drives RM on behalf of guest VMs. Every object a slice creates lives in an
//! **owner-tagged domain**. RM checks the tag on every call, creates the slice's clients
//! with user privilege only, places all of their memory (explicit and implicit) inside
//! the domain's VRAM range, and reports faults and notifications to the attachment's
//! sink, always naming the owner and never across owners.
//!
//! This module is the contract only: types, the [`HostRm`] trait and its rules, and the
//! [`HostRmSink`] callbacks. It contains no RM code and changes no runtime behaviour.
//! - [`consts`]: the public RM values the contract names (classes, controls, flag fields,
//!   parameter structure sizes), from NVIDIA's MIT open-gpu-kernel-modules 580.178.04
//!   SDK headers.
//! - `HostRmInject`, `HostRmTrigger`, `HostRmObserve`: test hooks for the conformance
//!   suite, compiled only under `cfg(test)`, `--cfg nv_rs_host_rm_conformance` or the
//!   `host-rm-fake` feature. Production builds have none of them.
//! - `conformance` (same gate) checks any implementation; `fake` (`cfg(test)` or the
//!   `host-rm-fake` feature) is an in-memory model used to prove the suite and adapters
//!   in CI. A pass against the fake proves the suite and the adapter, never RM.
//!
//! Status values are [`NvStatus`] codes from [`crate::rmapi::status`] (`nvstatuscodes.h`);
//! `Ok(..)` is `NV_OK`.
//!
//! # Attachment and the sink
//!
//! RM hands out the implementation through `host_rm_attach` (RFC H7-R2). Its shape depends
//! on upstream's GPU registry, so it is not part of this module. The proposed shape is:
//!
//! ```text
//! fn host_rm_attach<'s>(gpu: GpuId, sink: &'s dyn HostRmSink)
//!     -> Result<HostRmAttachment<'s>, NvStatus>;
//! fn host_rm_detach<'s>(a: HostRmAttachment<'s>)
//!     -> Result<(), (HostRmAttachment<'s>, NvStatus)>;
//! ```
//!
//! `HostRmAttachment<'s>` is an owned, `!Clone`, `Sync` token that dereferences to
//! `dyn HostRm`. The sink is borrowed once, for the whole attachment: the borrow checker
//! guarantees it outlives every callback, without `'static`, `unsafe` or a raw context
//! pointer. RM calls it for an owner only after `domain_create` for that owner has
//! returned `Ok`, and never after `domain_destroy` for that owner has returned. Every
//! callback names the owner; the adapter maps the owner to its slice (the RFC's RCU
//! tag-to-slice lookup).
//!
//! # Rules for every method
//!
//! - `&self` and thread-safe. Calls on different domains run concurrently; calls on the
//!   same domain may be concurrent, and RM serialises internally as needed (H7-R6).
//! - Owner checks (S-1, S-2): `(owner, h_client)` must be a live client of the owner's
//!   domain and every other handle a descendant of `h_client`. Otherwise
//!   `NV_ERR_INVALID_OBJECT_HANDLE`, identical for a handle of another domain, of the
//!   host and one never allocated (E-1). Parameter buffers are then left untouched.
//! - Privilege (S-3): domain clients have user privilege. Privileged flags,
//!   kernel-callback classes and embedded pointers (`NvP64`) are refused.
//! - Placement (S-4): every VRAM byte a tagged object consumes, explicit or implicit,
//!   comes from the domain's VRAM range. Exhaustion fails with `NV_ERR_NO_MEMORY` and
//!   never falls back to the host heap or system memory.
//! - Parameter buffers (H7-R10): `params.len()` must equal the size of the class's or
//!   control's parameter structure, and never exceeds [`HostCaps::max_params_size`].
//!   Otherwise `NV_ERR_INVALID_PARAM_STRUCT`.
//! - Atomic failure (P7): an `Err` has no effect. Infallible methods always complete.
//! - Bounded time (S-9): no call waits without a bound; [`HostCaps::max_wait_ms`] bounds
//!   every call except `scrub`, `tsg_preempt`, `mem_revoke` and `domain_destroy`, which
//!   take their own bound as an argument.
//! - Re-entrancy (R-LOCK-2): RM never calls the sink from inside a `HostRm` call.
//! - After [`HostRm::dma_kill`], the methods whose `# Errors` section lists
//!   `NV_ERR_GPU_IS_LOST` fail with it before any other check. The others keep working
//!   and do their host-side bookkeeping only.
//!
//! # Error precedence
//!
//! Each `# Errors` section lists the statuses in the order RM checks them: when several
//! apply, the first one listed is returned. A refused call never reveals another domain's
//! state (E-1). "Unit" means a scheduling unit: a TSG, or a channel without an explicit
//! TSG (H7-R8).

#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
pub mod conformance;
pub mod consts;
#[cfg(any(test, feature = "host-rm-fake"))]
pub mod fake;
#[cfg(test)]
mod tests;

use core::num::NonZeroU64;
pub use nv_rs_abi::NvStatus;

/// RM object handle (`NvHandle`). 0 is never a valid handle.
pub type Handle = u32;

/// Slice owner tag. 0 means "host" and is unrepresentable.
///
/// OPEN-H7-11 leaves the width to upstream; this proposal uses `u64`, and any width of
/// at least 32 bits works for the adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct OwnerTag(NonZeroU64);

impl OwnerTag {
    /// The tag with value `v`.
    pub const fn new(v: NonZeroU64) -> Self {
        Self(v)
    }
    /// The tag's value.
    pub const fn get(self) -> NonZeroU64 {
        self.0
    }
}

/// A range of FB offsets (bytes into VRAM). Alignment: as each function requires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FbRange {
    /// First FB offset.
    pub base: u64,
    /// Length in bytes.
    pub len: u64,
}

/// A range of BAR1 offsets (bytes from `pci_resource_start(pdev, 1)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar1Range {
    /// First BAR1 offset.
    pub base: u64,
    /// Length in bytes.
    pub len: u64,
}

/// A range of USERD page indices or hardware channel IDs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdRange {
    /// First index.
    pub first: u32,
    /// Number of indices.
    pub count: u32,
}

macro_rules! range_ops {
    ($t:ty, $base:ident, $len:ident, $n:ty) => {
        impl $t {
            /// One past the last element (saturating).
            pub const fn end(&self) -> $n {
                self.$base.saturating_add(self.$len)
            }
            /// `other` lies entirely inside `self`.
            pub const fn contains(&self, other: &Self) -> bool {
                other.$base >= self.$base && other.end() <= self.end()
            }
            /// `self` and `other` share at least one element.
            pub const fn overlaps(&self, other: &Self) -> bool {
                self.$len != 0
                    && other.$len != 0
                    && other.$base < self.end()
                    && self.$base < other.end()
            }
        }
    };
}
range_ops!(FbRange, base, len, u64);
range_ops!(Bar1Range, base, len, u64);
range_ops!(IdRange, first, count, u32);

/// Identity reported to guests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuIdentity {
    /// PCI vendor ID.
    pub pci_vendor: u16,
    /// PCI device ID.
    pub pci_device: u16,
    /// PCI subsystem vendor ID.
    pub pci_subsys_vendor: u16,
    /// PCI subsystem device ID.
    pub pci_subsys_device: u16,
    /// Architecture (`NV2080_CTRL_MC_ARCH_INFO_ARCHITECTURE_*`).
    pub arch: u32,
    /// Implementation (`NV2080_CTRL_MC_ARCH_INFO_IMPLEMENTATION_*`).
    pub impl_: u32,
    /// Revision.
    pub revision: u32,
}

/// Where a USERD page lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aperture {
    /// Video memory.
    Vidmem,
    /// System memory.
    Sysmem,
}

/// CPU caching attribute of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuCache {
    /// Uncached.
    Uncached,
    /// Write-combined.
    WriteCombined,
    /// Cached.
    Cached,
}

/// What the GPU can give to host mode right now (read before reserving).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCaps {
    /// Identity reported to guests.
    pub identity: GpuIdentity,
    /// Largest contiguous free FB range.
    pub vram_free: u64,
    /// BAR1 aperture bytes.
    pub bar1_size: u64,
    /// Largest contiguous free BAR1 range.
    pub bar1_free: u64,
    /// Free hardware channel IDs.
    pub chids_free: u32,
    /// USERD pages host mode can reserve.
    pub userd_pages_max: u32,
    /// Where USERD pages live.
    pub userd_aperture: Aperture,
    /// CILP available for compute TSGs.
    pub compute_cilp: bool,
    /// Longest any call other than `scrub`, `tsg_preempt`, `mem_revoke` and
    /// `domain_destroy` may wait for the GPU, TLB or BAR1 invalidates included (H7-R10).
    pub max_wait_ms: u32,
    /// Largest `params` buffer `alloc` and `control` accept (H7-R10).
    pub max_params_size: u32,
}

/// What `reserve_arenas` should set aside for slices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArenaRequest {
    /// VRAM bytes; 0 = all of `vram_free` minus `vram_keep`.
    pub vram_bytes: u64,
    /// VRAM bytes kept for the host.
    pub vram_keep: u64,
    /// BAR1 bytes.
    pub bar1_bytes: u64,
    /// USERD pages.
    pub userd_pages: u32,
    /// Hardware channel IDs.
    pub chids: u32,
}

/// The arenas `reserve_arenas` set aside. Each range is contiguous.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arenas {
    /// VRAM arena, 64 MiB aligned.
    pub vram: FbRange,
    /// BAR1 arena, 64 KiB aligned.
    pub bar1: Bar1Range,
    /// USERD pages.
    pub userd: IdRange,
    /// Hardware channel IDs.
    pub chids: IdRange,
}

/// Compute preemption a domain's TSGs get; never "disabled".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputePreempt {
    /// Compute instruction-level preemption.
    Cilp,
    /// Wait for idle.
    Wfi,
}

/// One domain: an owner tag and its share of each arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainDesc {
    /// The domain's owner tag.
    pub owner: OwnerTag,
    /// mdev UUID (logs, `gpu-prio`).
    pub uuid: [u8; 16],
    /// VRAM range, inside `Arenas::vram`.
    pub vram: FbRange,
    /// BAR1 range, inside `Arenas::bar1`.
    pub bar1: Bar1Range,
    /// USERD pages, inside `Arenas::userd`.
    pub userd: IdRange,
    /// Hardware channel IDs, inside `Arenas::chids`.
    pub chids: IdRange,
    /// Most live clients.
    pub max_clients: u32,
    /// Most live objects, clients included.
    pub max_objects: u32,
    /// Compute preemption mode of the domain's TSGs.
    pub compute_preempt: ComputePreempt,
}

/// Per-allocation extras only `HostRm` callers can pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocExt {
    /// Upper bound on VRAM this allocation may consume, explicit plus implicit.
    pub vram_budget: u64,
    /// USERD page index (inside the domain's range): required for channel classes,
    /// `None` for everything else.
    pub userd_page: Option<u32>,
}

/// What `alloc` created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocResult {
    /// RM-generated handle.
    pub handle: Handle,
    /// Exact bytes of the domain's VRAM range consumed, explicit plus implicit.
    pub vram_consumed: u64,
    /// Absolute FB offset of an explicit VRAM allocation, else 0.
    pub fb_offset: u64,
    /// Object size for memory objects, else 0.
    pub size: u64,
}

/// A run of host-physical frames of pinned guest pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinnedRun {
    /// First page frame number.
    pub first_pfn: u64,
    /// Number of 4 KiB pages.
    pub pages: u32,
}

/// Attributes of a `mem_describe` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemAttr {
    /// CPU caching of the frames.
    pub cpu_cache: CpuCache,
    /// GPU mappings are read-only.
    pub gpu_read_only: bool,
}

/// `NV04_MAP_MEMORY_DMA` semantics (`NVOS46_PARAMETERS`), minus `kindOverride`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapVa {
    /// Client of both objects.
    pub h_client: Handle,
    /// VA space (`FERMI_VASPACE_A`) of the client.
    pub h_dma: Handle,
    /// Memory object of the client: VRAM, `mem_describe` or virtual.
    pub h_memory: Handle,
    /// Offset into the memory object.
    pub offset: u64,
    /// Bytes to map.
    pub length: u64,
    /// `NVOS46_FLAGS_*`.
    pub flags: u32,
    /// `NVOS46_FLAGS2_*`.
    pub flags2: u32,
    /// `NVOS46_FLAGS_DMA_OFFSET_FIXED` semantics when `Some`.
    pub fixed_va: Option<u64>,
}

/// One scheduler decision for a unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TsgSched {
    /// On the runlist (`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` semantics).
    pub enabled: bool,
    /// `NVA06C_CTRL_CMD_SET_TIMESLICE` semantics, between [`consts::TIMESLICE_MIN_US`] and
    /// [`consts::TIMESLICE_MAX_US`] inclusive.
    pub timeslice_us: u32,
    /// `NVA06C_CTRL_INTERLEAVE_LEVEL_*`.
    pub interleave: u32,
    /// Non-blocking preempt after applying.
    pub preempt: bool,
}

/// The CPU view of a USERD page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserdPage {
    /// CPU page frame number. Never leaves the kernel.
    pub pfn: u64,
    /// CPU caching attribute to map it with.
    pub cache: CpuCache,
}

/// Exact counters of one domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomainUsage {
    /// VRAM bytes of the domain's range consumed, explicit plus implicit.
    pub vram_consumed: u64,
    /// BAR1 bytes mapped.
    pub bar1_mapped: u64,
    /// Live clients.
    pub clients: u32,
    /// Live objects, clients included.
    pub objects: u32,
    /// Live channels.
    pub channels: u32,
    /// Live explicit TSGs.
    pub tsgs: u32,
    /// Pages under live `mem_describe` objects.
    pub described_pages: u64,
}

/// How an infallible teardown ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestroyOutcome {
    /// Every unit yielded.
    Clean,
    /// A unit did not yield and per-unit recovery freed it.
    RecoveredHung,
    /// A unit could not be recovered: RM did the equivalent of `dma_kill` before it
    /// released any DMA mapping.
    GpuFatal,
}

/// A notification for a tagged event (`EV_NOTIFY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notification {
    /// The `cookie` given to `event_alloc`.
    pub cookie: u64,
    /// `NV0005_NOTIFY_INDEX_*` of the event.
    pub notify_index: u32,
    /// Payload; comes only from the owner's own objects (S-5).
    pub info32: u32,
    /// Payload; comes only from the owner's own objects (S-5).
    pub info16: u16,
    /// Payload status.
    pub status: NvStatus,
}

/// A channel fault attributed to one owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct ChannelFault {
    /// Host handle of the channel's client.
    pub h_client: Handle,
    /// Host handle of the channel.
    pub h_channel: Handle,
    /// The explicit TSG, or `h_channel` when the channel has none. Never 0.
    pub h_tsg: Handle,
    /// The channel's USERD page.
    pub userd_page: u32,
    /// Robust-channel error type.
    pub rc_type: u32,
    /// `NV2080_ENGINE_TYPE_*` of the channel.
    pub engine_type: u32,
    /// Error status; never `NV_OK`.
    pub status: NvStatus,
    /// 0 unless an MMU fault.
    pub fault_va: u64,
    /// 0 read, 1 write, 2 atomic, 3 prefetch, `u32::MAX` not applicable.
    pub access: u32,
}

/// Why RM reports a GPU-wide failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FatalReason {
    /// A fault RM cannot attribute to an owner.
    Unattributed = 1,
    /// A fault in host-owned engine state.
    HostEngineState = 2,
    /// Per-unit recovery failed.
    RecoveryFailed = 3,
    /// The GPU is off the bus, or `dma_kill` stopped it.
    GpuLost = 4,
    /// RM hit a fatal status.
    RmFatal = 5,
}

/// Callbacks RM uses to report to domains (the RFC's `SinkOps`).
///
/// One sink serves the whole attachment and every callback names the owner (see the
/// module docs). Every callback is a non-blocking hand-off (R-LOCK-4): it MUST NOT take a
/// mutex or other sleeping lock and MUST NOT call `HostRm`. It may take spinlocks and
/// queue work.
pub trait HostRmSink: Sync {
    /// Event callback (`EV_NOTIFY`). Atomic context.
    fn notify(&self, owner: OwnerTag, n: &Notification);
    /// Channel fault attributed to `owner`; once per fault episode per unit. Sleepable
    /// context, no RM lock held.
    fn channel_fault(&self, owner: OwnerTag, f: &ChannelFault);
    /// GPU-wide failure; at most once per domain. Sleepable context, no RM lock held.
    fn gpu_fatal(&self, owner: OwnerTag, reason: FatalReason);
}

/// The host RM API. See the module docs for the rules every method follows.
pub trait HostRm: Sync {
    // ---------------------------------------------------------------- discovery

    /// What host mode can use now. Never fails; works after `dma_kill`.
    fn caps(&self) -> HostCaps;

    /// The classes a bare-metal client of this GPU would see
    /// (`NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` semantics). Returns how many were written.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_BUFFER_TOO_SMALL`: `out` is too small; nothing is written.
    fn class_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;

    /// The engines a bare-metal client of this GPU would see
    /// (`NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` semantics). Returns how many were written.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_BUFFER_TOO_SMALL`: `out` is too small; nothing is written.
    fn engine_list(&self, out: &mut [u32]) -> Result<usize, NvStatus>;

    // ---------------------------------------------------------------- arenas

    /// Set aside the arenas slices are carved from; once per attachment. After success RM
    /// places no host object, explicit or implicit, in any arena.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: arenas already reserved for this attachment.
    /// - `NV_ERR_NO_MEMORY`: the VRAM request cannot be met in full.
    /// - `NV_ERR_INSUFFICIENT_RESOURCES`: the BAR1, USERD or channel-ID request cannot be
    ///   met in full.
    ///
    /// Nothing is reserved on error.
    fn reserve_arenas(&self, req: &ArenaRequest) -> Result<Arenas, NvStatus>;

    // ---------------------------------------------------------------- domains

    /// Create the domain `d.owner`. From the moment this returns `Ok`, RM may call the
    /// sink for `d.owner`.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: arenas not reserved.
    /// - `NV_ERR_INSERT_DUPLICATE_NAME`: `d.owner` already has a live domain. Checked
    ///   before any range, so re-sending a live domain's own descriptor gives this status.
    /// - `NV_ERR_INVALID_LIMIT`: a range is empty, lies outside its arena, or overlaps a
    ///   live domain's range.
    fn domain_create(&self, d: &DomainDesc) -> Result<(), NvStatus>;

    /// Destroy a domain: preempt and remove every unit (bounded by
    /// `preempt_timeout_ms`), recover units that do not yield, free every client with its
    /// descendants, remove every GPU VA and BAR1 mapping and complete the invalidates,
    /// release every DMA mapping of `mem_describe` objects.
    ///
    /// Infallible; an unknown owner is a no-op returning `Clean`. When it returns:
    /// nothing of the domain remains; no sink callback for the owner runs or will start;
    /// every described page is free of RM references. On `GpuFatal`, RM did the
    /// equivalent of `dma_kill` before it released any DMA mapping.
    fn domain_destroy(&self, owner: OwnerTag, preempt_timeout_ms: u32) -> DestroyOutcome;

    /// Exact counters of a live domain. Contains no address (S-5).
    ///
    /// # Errors
    ///
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    fn domain_usage(&self, owner: OwnerTag) -> Result<DomainUsage, NvStatus>;

    // ---------------------------------------------------------------- clients, objects

    /// Create an `NV01_ROOT` client of the domain, with user privilege, no host process
    /// association and only `RS_ACCESS_DUP_OBJECT` within the domain.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INSUFFICIENT_RESOURCES`: `max_clients` or `max_objects` reached.
    fn client_alloc(&self, owner: OwnerTag) -> Result<Handle, NvStatus>;

    /// Free a client and all its descendants, with the guarantees of [`HostRm::free`].
    /// Infallible; a client that is unknown or not the owner's is a no-op.
    fn client_free(&self, owner: OwnerTag, h_client: Handle);

    /// `NV04_ALLOC` with `hObjectNew = 0` (RM generates the handle), charged to the
    /// domain. A channel's `NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE` is forced on and
    /// written back to `params`. An explicit VRAM allocation reports its absolute FB
    /// offset in [`AllocResult::fb_offset`] (and in the class's documented `offset`
    /// output field). A channel's USERD lives at offset 0 of `ext.userd_page`, which no
    /// other channel shares (H11), and its channel ID comes from the domain's range.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client` or `h_parent` is not the owner's
    ///   (E-1).
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: `class` is reachable only through
    ///   `mem_describe` / `event_alloc` ([`consts::REFUSED_ALLOC_CLASSES`]), whatever
    ///   `params` holds.
    /// - `NV_ERR_INVALID_CLASS`: `class` is not offered to tagged clients (including
    ///   `NV01_ROOT`).
    /// - `NV_ERR_INVALID_PARAM_STRUCT`: `params.len()` is not the size of the class's
    ///   parameter structure.
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: a privileged field is set
    ///   (`hTargetClient`/`hTargetDevice`, `bIsCallingContextVgpuPlugin`,
    ///   `NVOS04_FLAGS_PRIVILEGED_CHANNEL`).
    /// - `NV_ERR_INVALID_ARGUMENT`: other malformed parameters (a non-zero `NvP64`
    ///   field, a zero VRAM size), or `ext.userd_page` missing on a channel class or
    ///   present on another class.
    /// - `NV_ERR_INVALID_OWNER`: `ext.userd_page` outside the domain's USERD range.
    /// - `NV_ERR_STATE_IN_USE`: `ext.userd_page` used by a live channel.
    /// - `NV_ERR_INSUFFICIENT_RESOURCES`: `max_objects` reached, or no free channel ID
    ///   in the domain's range.
    /// - `NV_ERR_NO_MEMORY`: `ext.vram_budget` or the domain's VRAM range cannot hold
    ///   the explicit plus implicit VRAM.
    /// - Any other status: RM refused a valid request (passed through).
    fn alloc(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_parent: Handle,
        class: u32,
        params: &mut [u8],
        ext: &AllocExt,
    ) -> Result<AllocResult, NvStatus>;

    /// `NV01_FREE` of an object and its descendants. Mappings go first (TLB invalidate
    /// complete), then runlist membership, then memory. For a `mem_describe` object it
    /// returns only after every GPU mapping and every DMA mapping of its frames is gone;
    /// that release happens even after `dma_kill`.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client` or `h_object` is not the owner's
    ///   (E-1).
    fn free(&self, owner: OwnerTag, h_client: Handle, h_object: Handle) -> Result<(), NvStatus>;

    /// `NV04_CONTROL` with the permission checks of a user-mode client without extra
    /// rights; the kernel origin of the call changes nothing.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client` or `h_object` is not the owner's
    ///   (E-1). `params` is left untouched.
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: `cmd` is refused on tagged objects
    ///   ([`consts::REFUSED_SCHED_CONTROLS`], S-6), whatever `params` holds.
    /// - `NV_ERR_NOT_SUPPORTED`: `cmd` does not exist on the object's class.
    /// - `NV_ERR_INVALID_PARAM_STRUCT`: `params.len()` is not the size of the command's
    ///   parameter structure.
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: refused for these parameters (S-6:
    ///   `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for `NV2080_NOTIFIERS_RC_ERROR`).
    /// - Any other status: as for a user-mode client (passed through).
    fn control(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_object: Handle,
        cmd: u32,
        params: &mut [u8],
    ) -> Result<(), NvStatus>;

    // ---------------------------------------------------------------- guest memory, events

    /// A system-memory object (`NV01_MEMORY_SYSTEM` semantics) over frames the caller
    /// pinned. RM DMA-maps them itself and never pins, unpins, CPU-maps or writes them.
    /// Does not wait for the GPU (callable under the adapter's pin lock). Counts against
    /// `max_objects`, not VRAM.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client` is not the owner's, or `h_device` is
    ///   not an `NV01_DEVICE_0` of that client (E-1).
    /// - `NV_ERR_INVALID_ARGUMENT`: `runs` empty, a run of 0 pages, or more than 2^20
    ///   pages in total.
    /// - `NV_ERR_INSUFFICIENT_RESOURCES`: `max_objects` reached.
    /// - `NV_ERR_NO_MEMORY`: RM could not create the DMA mappings.
    fn mem_describe(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_device: Handle,
        runs: &[PinnedRun],
        attr: MemAttr,
    ) -> Result<Handle, NvStatus>;

    /// Revoke a `mem_describe` object for VFIO `dma_unmap` (H7-R5): remove its GPU
    /// mappings, complete the invalidates, preempt the domain's units that mapped it once
    /// (bounded by `preempt_timeout_ms`; on timeout `dma_kill` first and `GpuFatal`),
    /// release its DMA mappings and free it. When it returns the caller may unpin.
    ///
    /// Infallible and needs no adapter lock. Linearizable against `map_va`, `free`,
    /// `alloc` and `control` naming the object: a `map_va` that did not complete before
    /// the revoke takes effect fails with `NV_ERR_INVALID_OBJECT_HANDLE`. An object that
    /// is unknown, already gone, not a `mem_describe` object or not the owner's is a
    /// no-op returning `Clean`.
    fn mem_revoke(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_memory: Handle,
        preempt_timeout_ms: u32,
    ) -> DestroyOutcome;

    /// An event like `NV01_EVENT_KERNEL_CALLBACK_EX` on `h_parent` whose callback is the
    /// sink's `notify` with `cookie`. `notify_index` follows `NV0005_NOTIFY_INDEX_*`:
    /// index in bits 15:0, bits 31:16 zero.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client` or `h_parent` is not the owner's
    ///   (E-1).
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: index `NV2080_NOTIFIERS_RC_ERROR` (H-R15).
    /// - `NV_ERR_INVALID_ARGUMENT`: bits 31:16 of `notify_index` not zero.
    /// - `NV_ERR_INSUFFICIENT_RESOURCES`: `max_objects` reached.
    fn event_alloc(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_parent: Handle,
        notify_index: u32,
        cookie: u64,
    ) -> Result<Handle, NvStatus>;

    // ---------------------------------------------------------------- GPU VA

    /// `NV04_MAP_MEMORY_DMA` of `m.h_memory` into the VA space `m.h_dma`. Returns the GPU
    /// VA.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `m.h_client` is not the owner's, `m.h_dma` is
    ///   not a VA space of it, or `m.h_memory` is not a memory object of it (E-1). This
    ///   includes an object `mem_revoke` already took.
    /// - `NV_ERR_INSUFFICIENT_PERMISSIONS`: a flag of [`consts::MAP_FLAGS_REFUSED`] set.
    /// - `NV_ERR_INVALID_LIMIT`: `m.length` is 0, or `m.offset + m.length` runs past the
    ///   memory object.
    /// - `NV_ERR_INVALID_ADDRESS`: `m.fixed_va` is not 4 KiB aligned or overlaps a live
    ///   mapping of `m.h_dma`.
    fn map_va(&self, owner: OwnerTag, m: &MapVa) -> Result<u64, NvStatus>;

    /// Remove the whole mapping at `(h_dma, va)` (`NVOS47_PARAMETERS.size = 0`
    /// semantics). Returns after the TLB invalidate completed (S-8).
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_client`, `h_dma` or `h_memory` is not the
    ///   owner's (E-1).
    /// - `NV_ERR_INVALID_ADDRESS`: no mapping starts at `va` in `h_dma`.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: the mapping at `va` is not of `h_memory`.
    fn unmap_va(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_dma: Handle,
        h_memory: Handle,
        va: u64,
    ) -> Result<(), NvStatus>;

    // ---------------------------------------------------------------- BAR1, USERD

    /// Point `[bar1.base, +len)` of BAR1 at `[fb_offset, +len)` of VRAM. On return a CPU
    /// access to BAR1 offset `bar1.base + x` reaches FB offset `fb_offset + x`.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OWNER`: the BAR1 range or the FB range `[fb_offset, +len)` is
    ///   not entirely inside the domain's ranges (straddling the end counts).
    /// - `NV_ERR_INVALID_OFFSET`: `bar1.base`, `bar1.len` or `fb_offset` not 4 KiB
    ///   aligned.
    /// - `NV_ERR_INVALID_LIMIT`: `bar1.len` is 0.
    /// - `NV_ERR_STATE_IN_USE`: a page of the BAR1 range is already mapped.
    fn bar1_map(
        &self,
        owner: OwnerTag,
        bar1: Bar1Range,
        fb_offset: u64,
        cache: CpuCache,
    ) -> Result<(), NvStatus>;

    /// Remove every mapping of the owner's domain that overlaps `bar1` (whole mappings)
    /// and complete the BAR1 invalidate before returning. Infallible; mappings of other
    /// domains are never touched.
    fn bar1_unmap(&self, owner: OwnerTag, bar1: Bar1Range);

    /// The CPU frame of USERD page `page`, valid for the whole attachment. Takes no RM
    /// lock and does not allocate (mmap fault path, H7-R9). Never leaves the kernel.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OWNER`: `page` outside the domain's USERD range.
    fn userd_page(&self, owner: OwnerTag, page: u32) -> Result<UserdPage, NvStatus>;

    /// `(GPGet, GPPut)` of a USERD page of the domain. Guest-writable: never a security
    /// input.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OWNER`: `page` outside the domain's USERD range.
    fn channel_progress(&self, owner: OwnerTag, page: u32) -> Result<(u32, u32), NvStatus>;

    // ---------------------------------------------------------------- scheduling

    /// Apply one scheduler decision to a unit. The only writer of these settings for
    /// tagged units (S-7).
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_tsg` is not a unit of the owner's `h_client`
    ///   (E-1).
    /// - `NV_ERR_INVALID_ARGUMENT`: `timeslice_us` below [`consts::TIMESLICE_MIN_US`] or
    ///   above [`consts::TIMESLICE_MAX_US`], or `interleave` above
    ///   [`consts::NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH`].
    /// - `NV_ERR_INVALID_STATE`: `s.enabled` on a unit that a fault, a preempt timeout or
    ///   `tsg_recover` left disabled. Such a unit never runs again; only `free` releases
    ///   it.
    fn tsg_schedule(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        s: &TsgSched,
    ) -> Result<(), NvStatus>;

    /// Preempt a unit and wait until it is off the engine.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_tsg` is not a unit of the owner's `h_client`
    ///   (E-1).
    /// - `NV_ERR_INVALID_ARGUMENT`: `timeout_ms` above
    ///   [`consts::PREEMPT_MAX_TIMEOUT_MS`].
    /// - `NV_ERR_TIMEOUT`: not off the engine within `timeout_ms`. The unit is then left
    ///   disabled for good (see `tsg_schedule`); this is the one error with an effect.
    fn tsg_preempt(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        timeout_ms: u32,
    ) -> Result<(), NvStatus>;

    /// Per-unit robust-channel recovery: stop the unit, remove it from its runlist, mark
    /// its channels errored and end its fault episode. The unit stays disabled for good;
    /// nothing is freed. Writes each channel's bound error notifier only if
    /// `write_notifier` and the notifier lies in the domain's VRAM; never a
    /// `mem_describe`-backed one (H7-R7). RM never runs its own bare-metal RC for a
    /// tagged channel.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: `owner` has no live domain.
    /// - `NV_ERR_INVALID_OBJECT_HANDLE`: `h_tsg` is not a unit of the owner's `h_client`
    ///   (E-1).
    /// - Any other status: recovery failed; the adapter escalates (R-15).
    fn tsg_recover(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        write_notifier: bool,
    ) -> Result<(), NvStatus>;

    /// The owner of a unit of `h_client`, or `None` for anything else. Cheap and
    /// lock-free (RCU or atomics): callable from atomic context.
    fn tsg_owner(&self, h_client: Handle, h_tsg: Handle) -> Option<OwnerTag>;

    // ---------------------------------------------------------------- scrub, DMA kill

    /// Zero-fill `fb` with a host-owned copy engine and wait; returns the elapsed ns.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_GPU_IS_LOST`: after `dma_kill`.
    /// - `NV_ERR_INVALID_STATE`: arenas not reserved.
    /// - `NV_ERR_INVALID_LIMIT`: `fb` empty or not entirely inside `Arenas::vram`.
    /// - `NV_ERR_STATE_IN_USE`: `fb` overlaps a live domain that has clients.
    /// - `NV_ERR_TIMEOUT` or the copy engine's status: not done within `timeout_ms`; the
    ///   range's contents are then undefined.
    fn scrub(&self, fb: FbRange, timeout_ms: u32) -> Result<u64, NvStatus>;

    /// Clear Bus Master in the GPU's PCI Command register. It stays off until detach,
    /// through every path (resume and recovery included). `gpu_fatal(GpuLost)` reaches
    /// every domain once, later, never from inside this call. Infallible, idempotent,
    /// any context (atomic included).
    fn dma_kill(&self);
}

// -------------------------------------------------------------------- test hooks

/// The three hooks suite (b) needs from RM itself (RFC H7-R15): failures with no public
/// trigger. Upstream implements it only under `cfg(nv_rs_host_rm_conformance)`.
#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
pub trait HostRmInject {
    /// A fault RM cannot attribute (or in host-owned engine state) while domains exist.
    fn inject_unattributed_fault(&self);
    /// Make the scrub copy engine hang (`true`) or work again (`false`).
    fn set_scrub_hangs(&self, on: bool);
    /// Make per-unit recovery fail (`true`) or work again (`false`).
    fn set_recover_fails(&self, on: bool);
}

/// Events the fake injects and that suite (b)'s harness drives with real GPU work
/// (RFC H7-R15: a semaphore-acquire spin for a hang, a CE copy to an unmapped VA for an
/// MMU fault, GPFIFO submission through `bar1_map` and `userd_page`).
#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
pub trait HostRmTrigger {
    /// Wait until RM's deferred context has delivered every queued sink record. Runs
    /// outside any `HostRm` call. Returns the callbacks it saw run (0 if unknown).
    fn settle(&self) -> u32;
    /// An MMU fault on a tagged channel. `false` if the channel is unknown.
    fn channel_fault(&self, h_channel: Handle, rc_type: u32, fault_va: u64, access: u32) -> bool;
    /// The event's source fires with `info32`. `false` if the event is unknown.
    fn notify(&self, h_event: Handle, info32: u32) -> bool;
    /// Make a unit ignore (`true`) or honour (`false`) preemption.
    fn hang(&self, h_tsg: Handle, on: bool) -> bool;
    /// Write `GPGet`/`GPPut` into a USERD page (the GPU's executor or a guest).
    fn userd_write(&self, page: u32, get: u32, put: u32) -> bool;
    /// Write `v` at FB offset `fb` (a test BAR1 mapping on silicon).
    fn fb_write(&self, fb: u64, v: u8) -> bool;
    /// An untagged (host) client and one of its objects, or `None` if the harness has
    /// none.
    fn host_object(&self) -> Option<(Handle, Handle)>;
}

/// What [`HostRmObserve`] can see on an implementation. Checks that need an observation
/// the implementation lacks are skipped and counted.
#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observable {
    /// [`HostRmObserve::now_ns`].
    Clock,
    /// [`HostRmObserve::bus_master`].
    BusMaster,
    /// [`HostRmObserve::dma_mapped_pages`] and [`HostRmObserve::described_frame_writes`].
    DmaMappings,
    /// [`HostRmObserve::gpu_mappings`] and [`HostRmObserve::tlb_seq`].
    GpuMappings,
    /// [`HostRmObserve::bar1_seq`] and [`HostRmObserve::bar1_translate`].
    Bar1,
    /// [`HostRmObserve::fb_read`].
    FbContents,
    /// [`HostRmObserve::for_each_tagged_fb`].
    TaggedFb,
    /// [`HostRmObserve::unit_state`].
    UnitState,
    /// [`HostRmObserve::userd_is_zero`].
    UserdContents,
    /// [`HostRmObserve::notifier_writes`].
    NotifierWrites,
}

/// The state of a unit, as RM holds it.
#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitState {
    /// The last decision `tsg_schedule` applied.
    pub sched: TsgSched,
    /// Off its runlist for good (fault, preempt timeout or recovery).
    pub disabled: bool,
}

/// Read-only observation of state no public call reports.
#[cfg(any(test, nv_rs_host_rm_conformance, feature = "host-rm-fake"))]
pub trait HostRmObserve {
    /// Whether this implementation can see `what`.
    fn observable(&self, what: Observable) -> bool;
    /// A monotonic clock in ns.
    fn now_ns(&self) -> u64;
    /// The PCI Bus Master bit of the GPU.
    fn bus_master(&self) -> bool;
    /// Pages of the owner's described frames that are DMA-mapped now.
    fn dma_mapped_pages(&self, owner: OwnerTag) -> u64;
    /// CPU writes RM made into the owner's described frames, ever (must stay 0, H7-R7).
    fn described_frame_writes(&self, owner: OwnerTag) -> u64;
    /// Live GPU VA mappings of a memory object.
    fn gpu_mappings(&self, h_client: Handle, h_memory: Handle) -> usize;
    /// Completed TLB invalidates.
    fn tlb_seq(&self) -> u64;
    /// Completed BAR1 invalidates.
    fn bar1_seq(&self) -> u64;
    /// The FB offset a BAR1 offset reaches now, if mapped.
    fn bar1_translate(&self, bar1_off: u64) -> Option<u64>;
    /// The byte at FB offset `fb`.
    fn fb_read(&self, fb: u64) -> u8;
    /// Call `f` for every FB range the owner's objects consume, explicit and implicit.
    fn for_each_tagged_fb(&self, owner: OwnerTag, f: &mut dyn FnMut(FbRange));
    /// Scheduling state of a unit of `h_client`.
    fn unit_state(&self, h_client: Handle, h_tsg: Handle) -> Option<UnitState>;
    /// The USERD page is all zero.
    fn userd_is_zero(&self, page: u32) -> bool;
    /// Error-notifier writes RM made for one channel, ever.
    fn notifier_writes(&self, h_client: Handle, h_channel: Handle) -> u32;
}
