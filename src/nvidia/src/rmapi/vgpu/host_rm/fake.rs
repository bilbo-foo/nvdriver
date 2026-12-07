//! `FakeHostRm`: an in-memory model of the [`HostRm`] contract, for host-side tests.
//!
//! It models owner-tagged domains; per-domain VRAM placement with the implicit VRAM of
//! channels and VA spaces; exact parameter-structure sizes; USERD pages with a
//! `GPGet`/`GPPut` executor; BAR1 PTEs and the BAR1 and TLB invalidate sequences; the DMA
//! mappings of described frames; scheduling units (TSGs and channels without one); sink
//! records delivered later from a "deferred context" ([`HostRmTrigger::settle`]), never
//! from inside a `HostRm` call; and the injection and observation hooks
//! ([`HostRmInject`], [`HostRmTrigger`], [`HostRmObserve`]). `tsg_owner` and `userd_page`
//! read lock-free tables, as the contract requires of RM.
//!
//! [`Mutation`] switches on one deliberate contract violation at a time, so tests can
//! show that the conformance suite catches it.
//!
//! A pass against this fake proves the conformance suite and the adapters built on it,
//! never RM. Built only for `cfg(test)` or with the `host-rm-fake` feature (needs `std`).

extern crate std;

use super::consts::*;
use super::*;
use crate::rmapi::status;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;
use std::vec::Vec;

/// FB granule the fake allocates in.
pub const GRANULE: u64 = 64 << 10;
/// Fake VRAM size. The host keeps the bottom [`HOST_VRAM`]; arenas come from the top.
pub const VRAM_BYTES: u64 = 4 << 30;
/// VRAM the host keeps at the bottom.
pub const HOST_VRAM: u64 = 256 << 20;
/// Fake BAR1 size. The host keeps the bottom [`HOST_BAR1`].
pub const BAR1_BYTES: u64 = 256 << 20;
/// BAR1 the host keeps at the bottom.
pub const HOST_BAR1: u64 = 16 << 20;
/// First USERD page and first channel ID available to the arenas.
pub const FIRST_ARENA_ID: u32 = 64;
/// USERD pages available to the arenas.
pub const USERD_PAGES: u32 = 512;
/// Channel IDs available to the arenas.
pub const CHIDS: u32 = 2048;
/// `HostCaps::max_params_size` of the fake (the RFC's nvpv R-25 value).
pub const MAX_PARAMS_SIZE: u32 = 16 << 10;
/// `HostCaps::max_wait_ms` of the fake.
pub const MAX_WAIT_MS: u32 = 100;
/// Most live domains and most live scheduling units (lock-free table capacity).
pub const MAX_DOMAINS: usize = 64;
/// Most live scheduling units across all domains.
pub const MAX_UNITS: usize = 4096;
/// Page frame of USERD page 0 in the fake's CPU view.
const USERD_PFN_BASE: u64 = 0xf_0000;

/// One deliberate contract violation of the fake (default: none).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mutation {
    /// Behave as the contract says.
    #[default]
    None,
    /// `tsg_recover(write_notifier = true)` also writes a `mem_describe`-backed
    /// notifier (breaks H7-R7 / H7-REC-1).
    WriteDescribedNotifier,
    /// Every `HostRm` call first delivers queued sink records itself (breaks H7-FLT-5).
    DeliverInsideCall,
    /// `alloc` and `control` accept any parameter buffer length (breaks H7-R10).
    IgnoreParamsSize,
    /// `bar1_unmap` removes overlapping mappings of every domain (breaks H7-OWN-2).
    Bar1UnmapAnyOwner,
    /// Implicit VRAM comes from the host's VRAM (breaks H7-PLACE-1).
    ImplicitOutsideDomain,
    /// `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for `RC_ERROR` is accepted (breaks
    /// H7-PRIV-5).
    AcceptRcErrorEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Client,
    Device,
    Subdevice,
    Vram,
    VaSpace,
    Tsg,
    Channel,
    SysMem,
    Event,
}

/// The classes the fake offers ([`HostRm::class_list`]).
const CLASSES: [u32; 7] = [
    NV01_ROOT,
    NV01_DEVICE_0,
    NV20_SUBDEVICE_0,
    NV01_MEMORY_LOCAL_USER,
    FERMI_VASPACE_A,
    KEPLER_CHANNEL_GROUP_A,
    PASCAL_CHANNEL_GPFIFO_A,
];

/// The engines the fake reports ([`HostRm::engine_list`]).
const ENGINES: [u32; 2] = [NV2080_ENGINE_TYPE_GRAPHICS, NV2080_ENGINE_TYPE_COPY0];

fn kind_of(class: u32) -> Option<Kind> {
    match class {
        NV01_DEVICE_0 => Some(Kind::Device),
        NV20_SUBDEVICE_0 => Some(Kind::Subdevice),
        NV01_MEMORY_LOCAL_USER => Some(Kind::Vram),
        FERMI_VASPACE_A => Some(Kind::VaSpace),
        KEPLER_CHANNEL_GROUP_A => Some(Kind::Tsg),
        PASCAL_CHANNEL_GPFIFO_A => Some(Kind::Channel),
        _ => None,
    }
}

/// Implicit VRAM per kind (instance memory, page tables).
fn implicit_bytes(k: Kind) -> u64 {
    match k {
        Kind::Channel => 2 * GRANULE,
        Kind::VaSpace => 4 * GRANULE,
        _ => 0,
    }
}

#[derive(Clone, Debug)]
struct Obj {
    handle: Handle,
    /// `None`: a host (untagged) object.
    owner: Option<OwnerTag>,
    client: Handle,
    parent: Handle,
    kind: Kind,
    /// FB ranges this object consumes (explicit and implicit).
    fb: Vec<FbRange>,
    size: u64,
    userd_page: Option<u32>,
    chid: Option<u32>,
    engine: u32,
    /// Channel: bound error notifier object (0 = none).
    error_notifier: Handle,
    sched: TsgSched,
    disabled: bool,
    hung: bool,
    fault_pending: bool,
    /// Describe: pages DMA-mapped while the object lives.
    pages: u64,
    notify_index: u32,
    cookie: u64,
}

impl Obj {
    fn new(
        handle: Handle,
        owner: Option<OwnerTag>,
        client: Handle,
        parent: Handle,
        kind: Kind,
    ) -> Self {
        Self {
            handle,
            owner,
            client,
            parent,
            kind,
            fb: Vec::new(),
            size: 0,
            userd_page: None,
            chid: None,
            engine: 0,
            error_notifier: 0,
            sched: TsgSched::default(),
            disabled: false,
            hung: false,
            fault_pending: false,
            pages: 0,
            notify_index: 0,
            cookie: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct VaMap {
    client: Handle,
    dma: Handle,
    mem: Handle,
    va: u64,
    len: u64,
}

#[derive(Clone, Copy, Debug)]
struct Bar1Pte {
    owner: OwnerTag,
    bar1: Bar1Range,
    fb: u64,
}

#[derive(Clone, Copy, Debug)]
enum Delivery {
    Notify(OwnerTag, Notification),
    Fault(OwnerTag, ChannelFault),
    Fatal(OwnerTag, FatalReason),
}

impl Delivery {
    fn owner(&self) -> OwnerTag {
        match *self {
            Delivery::Notify(o, _) | Delivery::Fault(o, _) | Delivery::Fatal(o, _) => o,
        }
    }
}

/// A fixed-capacity `u64 -> u64` table with lock-free readers (a seqlock per slot,
/// atomics only). Writers are serialised by the fake's state mutex. Key 0 marks a free
/// slot.
struct LockFreeTable {
    slots: Vec<[AtomicU64; 3]>,
}

impl LockFreeTable {
    fn new(n: usize) -> Self {
        Self {
            slots: (0..n)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
        }
    }

    fn write(slot: &[AtomicU64; 3], key: u64, val: u64) {
        let [seq, k, v] = slot;
        seq.fetch_add(1, Ordering::SeqCst);
        k.store(key, Ordering::SeqCst);
        v.store(val, Ordering::SeqCst);
        seq.fetch_add(1, Ordering::SeqCst);
    }

    /// Insert or replace. Caller holds the writer lock. `false` when full.
    fn set(&self, key: u64, val: u64) -> bool {
        let slot = self
            .slots
            .iter()
            .find(|s| s[1].load(Ordering::SeqCst) == key)
            .or_else(|| self.slots.iter().find(|s| s[1].load(Ordering::SeqCst) == 0));
        match slot {
            Some(s) => {
                Self::write(s, key, val);
                true
            }
            None => false,
        }
    }

    /// Caller holds the writer lock.
    fn clear(&self, key: u64) {
        if let Some(s) = self
            .slots
            .iter()
            .find(|s| s[1].load(Ordering::SeqCst) == key)
        {
            Self::write(s, 0, 0);
        }
    }

    /// Lock-free read.
    fn get(&self, key: u64) -> Option<u64> {
        for [seq, k, v] in &self.slots {
            loop {
                let a = seq.load(Ordering::SeqCst);
                if a % 2 == 1 {
                    core::hint::spin_loop();
                    continue;
                }
                let (kk, vv) = (k.load(Ordering::SeqCst), v.load(Ordering::SeqCst));
                if seq.load(Ordering::SeqCst) != a {
                    continue;
                }
                if kk == key {
                    return Some(vv);
                }
                break;
            }
        }
        None
    }

    fn has_room(&self) -> bool {
        self.slots.iter().any(|s| s[1].load(Ordering::SeqCst) == 0)
    }
}

fn unit_key(client: Handle, h: Handle) -> u64 {
    (u64::from(client) << 32) | u64::from(h)
}

#[derive(Default)]
struct State {
    arenas: Option<Arenas>,
    /// Live domains.
    domains: Vec<DomainDesc>,
    objs: Vec<Obj>,
    maps: Vec<VaMap>,
    bar1: Vec<Bar1Pte>,
    next_handle: u32,
    next_va: u64,
    tlb_seq: u64,
    bar1_seq: u64,
    /// FB bytes written (absent = 0).
    fb_data: BTreeMap<u64, u8>,
    /// USERD pages: `(GPGet, GPPut)` and "written since placed" marks.
    userd_progress: Vec<(u32, u32)>,
    userd_dirty: Vec<bool>,
    pending: VecDeque<Delivery>,
    /// Owners already sent `gpu_fatal`.
    fatal_sent: Vec<OwnerTag>,
    recover_fails: bool,
    scrub_hangs: bool,
    /// Error-notifier writes RM did: (client, channel).
    notifier_writes: Vec<(Handle, Handle)>,
    /// CPU writes into described frames, per owner (must stay empty, H7-R7).
    described_writes: Vec<OwnerTag>,
    mutation: Mutation,
}

/// In-memory model of [`HostRm`]. The sink is borrowed for the fake's lifetime, as
/// `host_rm_attach` borrows it for the attachment's.
pub struct FakeHostRm<'s> {
    sink: &'s dyn HostRmSink,
    st: Mutex<State>,
    bus_master: AtomicBool,
    killed: AtomicBool,
    /// `dma_kill` ran and `gpu_fatal(GpuLost)` is not queued yet. Drained by `settle`,
    /// so `dma_kill` takes no lock.
    gpu_lost_pending: AtomicBool,
    /// Sink callbacks running, per owner (`domain_destroy` waits for 0).
    in_flight: Mutex<Vec<(OwnerTag, u32)>>,
    /// Live domains: owner -> (USERD first << 32 | count). Lock-free for `userd_page`.
    domain_table: LockFreeTable,
    /// Live units: (client << 32 | handle) -> owner. Lock-free for `tsg_owner`.
    unit_table: LockFreeTable,
    epoch: Instant,
}

impl<'s> FakeHostRm<'s> {
    /// An attached fake reporting to `sink`.
    pub fn new(sink: &'s dyn HostRmSink) -> Self {
        let pages = (FIRST_ARENA_ID + USERD_PAGES) as usize;
        let st = State {
            next_handle: 0xd000_0000,
            next_va: 0x10_0000_0000,
            userd_progress: std::vec![(0, 0); pages],
            userd_dirty: std::vec![false; pages],
            ..State::default()
        };
        Self {
            sink,
            st: Mutex::new(st),
            bus_master: AtomicBool::new(true),
            killed: AtomicBool::new(false),
            gpu_lost_pending: AtomicBool::new(false),
            in_flight: Mutex::new(Vec::new()),
            domain_table: LockFreeTable::new(MAX_DOMAINS),
            unit_table: LockFreeTable::new(MAX_UNITS),
            epoch: Instant::now(),
        }
    }

    /// Switch on one deliberate contract violation (or [`Mutation::None`]).
    pub fn set_mutation(&self, m: Mutation) {
        self.state().mutation = m;
    }

    /// The `host_rm_detach` precondition (H7-LIFE-1): no domain may exist. Releases the
    /// arenas.
    ///
    /// # Errors
    ///
    /// - `NV_ERR_STATE_IN_USE`: a domain is live.
    pub fn detach(&self) -> Result<(), NvStatus> {
        let mut st = self.state();
        if !st.domains.is_empty() {
            return Err(status::STATE_IN_USE);
        }
        st.arenas = None;
        Ok(())
    }

    /// Live tagged objects of every domain (leak checks).
    pub fn tagged_objects(&self) -> usize {
        self.state()
            .objs
            .iter()
            .filter(|o| o.owner.is_some())
            .count()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock already failed the test; keep going.
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn in_flight(&self) -> std::sync::MutexGuard<'_, Vec<(OwnerTag, u32)>> {
        self.in_flight.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Prologue of every `HostRm` method.
    fn enter(&self) {
        if self.state().mutation == Mutation::DeliverInsideCall {
            self.deliver();
        }
    }

    fn gpu(&self) -> Result<(), NvStatus> {
        if self.killed.load(Ordering::SeqCst) {
            Err(status::GPU_IS_LOST)
        } else {
            Ok(())
        }
    }

    /// The equivalent of `dma_kill` (also used by fatal teardown).
    fn kill(&self) {
        self.bus_master.store(false, Ordering::SeqCst);
        if !self.killed.swap(true, Ordering::SeqCst) {
            self.gpu_lost_pending.store(true, Ordering::SeqCst);
        }
    }

    /// RM's deferred context: deliver queued records, outside any lock the sink could
    /// need. Returns the callbacks run.
    fn deliver(&self) -> u32 {
        let mut n = 0u32;
        loop {
            let item = {
                let mut st = self.state();
                if self.gpu_lost_pending.swap(false, Ordering::SeqCst) {
                    let owners: Vec<OwnerTag> = st.domains.iter().map(|d| d.owner).collect();
                    for o in owners {
                        st.pending
                            .push_back(Delivery::Fatal(o, FatalReason::GpuLost));
                    }
                }
                let Some(item) = st.pending.pop_front() else {
                    break;
                };
                let owner = item.owner();
                if !st.domains.iter().any(|d| d.owner == owner) {
                    continue;
                }
                if let Delivery::Fatal(..) = item {
                    if st.fatal_sent.contains(&owner) {
                        continue;
                    }
                    st.fatal_sent.push(owner);
                }
                // Counted before the state lock drops: domain_destroy waits for it.
                let mut f = self.in_flight();
                match f.iter_mut().find(|(o, _)| *o == owner) {
                    Some(e) => e.1 += 1,
                    None => f.push((owner, 1)),
                }
                item
            };
            match item {
                Delivery::Notify(o, ref x) => self.sink.notify(o, x),
                Delivery::Fault(o, ref x) => self.sink.channel_fault(o, x),
                Delivery::Fatal(o, r) => self.sink.gpu_fatal(o, r),
            }
            if let Some(e) = self
                .in_flight()
                .iter_mut()
                .find(|(o, _)| *o == item.owner())
            {
                e.1 = e.1.saturating_sub(1);
            }
            n = n.saturating_add(1);
        }
        n
    }
}

impl State {
    fn live(&self, owner: OwnerTag) -> Result<DomainDesc, NvStatus> {
        self.domains
            .iter()
            .find(|d| d.owner == owner)
            .copied()
            .ok_or(status::INVALID_STATE)
    }

    fn handle(&mut self) -> Handle {
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.next_handle
    }

    fn find(&self, h: Handle) -> Option<usize> {
        self.objs.iter().position(|o| o.handle == h)
    }

    fn obj(&self, i: usize) -> &Obj {
        &self.objs[i]
    }

    /// S-2: `(owner, client)` live, and `h` the client or one of its objects.
    fn owned(&self, owner: OwnerTag, client: Handle, h: Handle) -> Result<usize, NvStatus> {
        let bad = status::INVALID_OBJECT_HANDLE;
        let ci = self
            .find(client)
            .filter(|&i| self.obj(i).kind == Kind::Client && self.obj(i).owner == Some(owner))
            .ok_or(bad)?;
        if h == client {
            return Ok(ci);
        }
        self.find(h)
            .filter(|&i| self.obj(i).client == client && self.obj(i).owner == Some(owner))
            .ok_or(bad)
    }

    fn fb_used(&self, r: &FbRange, extra: &[FbRange]) -> bool {
        self.objs.iter().any(|o| o.fb.iter().any(|f| f.overlaps(r)))
            || extra.iter().any(|f| f.overlaps(r))
    }

    /// First fit of `len` bytes inside `within`.
    fn fb_alloc(&self, within: FbRange, len: u64, extra: &[FbRange]) -> Option<FbRange> {
        let mut base = within.base;
        loop {
            let r = FbRange { base, len };
            if r.end() > within.end() || base.checked_add(len).is_none() {
                return None;
            }
            if !self.fb_used(&r, extra) {
                return Some(r);
            }
            base = base.checked_add(GRANULE)?;
        }
    }

    fn usage(&self, owner: OwnerTag) -> DomainUsage {
        let mut u = DomainUsage::default();
        for o in self.objs.iter().filter(|o| o.owner == Some(owner)) {
            u.vram_consumed += o.fb.iter().map(|f| f.len).sum::<u64>();
            u.objects += 1;
            match o.kind {
                Kind::Client => u.clients += 1,
                Kind::Channel => u.channels += 1,
                Kind::Tsg => u.tsgs += 1,
                Kind::SysMem => u.described_pages += o.pages,
                _ => {}
            }
        }
        u.bar1_mapped = self
            .bar1
            .iter()
            .filter(|p| p.owner == owner)
            .map(|p| p.bar1.len)
            .sum();
        u
    }

    fn is_unit(&self, i: usize) -> bool {
        let o = self.obj(i);
        match o.kind {
            Kind::Tsg => true,
            Kind::Channel => self
                .find(o.parent)
                .is_none_or(|p| self.obj(p).kind != Kind::Tsg),
            _ => false,
        }
    }

    /// The unit `h` names (H7-R8).
    fn unit(&self, owner: OwnerTag, client: Handle, h: Handle) -> Result<usize, NvStatus> {
        let i = self.owned(owner, client, h)?;
        if self.is_unit(i) {
            Ok(i)
        } else {
            Err(status::INVALID_OBJECT_HANDLE)
        }
    }

    fn units(&self, owner: OwnerTag) -> Vec<usize> {
        (0..self.objs.len())
            .filter(|&i| self.obj(i).owner == Some(owner) && self.is_unit(i))
            .collect()
    }

    /// Remove `i` and its descendants: mappings first (TLB invalidate), then units,
    /// then memory (S-8).
    fn free_tree(&mut self, i: usize, units: &LockFreeTable) {
        let mut victims = std::vec![self.obj(i).handle];
        let mut k = 0;
        while let Some(&p) = victims.get(k) {
            for o in &self.objs {
                if o.parent == p && o.handle != p && !victims.contains(&o.handle) {
                    victims.push(o.handle);
                }
            }
            k += 1;
        }
        let before = self.maps.len();
        self.maps
            .retain(|m| !victims.contains(&m.mem) && !victims.contains(&m.dma));
        if self.maps.len() != before {
            self.tlb_seq += 1;
        }
        for o in self.objs.iter().filter(|o| victims.contains(&o.handle)) {
            units.clear(unit_key(o.client, o.handle));
        }
        self.objs.retain(|o| !victims.contains(&o.handle));
    }

    fn take_fatal(&mut self, owner: OwnerTag) {
        self.pending.retain(|p| p.owner() != owner);
    }
}

impl HostRm for FakeHostRm<'_> {
    fn caps(&self) -> HostCaps {
        self.enter();
        HostCaps {
            identity: GpuIdentity {
                pci_vendor: 0x10de,
                pci_device: 0x1b06,
                ..GpuIdentity::default()
            },
            vram_free: VRAM_BYTES - HOST_VRAM,
            bar1_size: BAR1_BYTES,
            bar1_free: BAR1_BYTES - HOST_BAR1,
            chids_free: CHIDS,
            userd_pages_max: USERD_PAGES,
            userd_aperture: Aperture::Vidmem,
            compute_cilp: true,
            max_wait_ms: MAX_WAIT_MS,
            max_params_size: MAX_PARAMS_SIZE,
        }
    }

    fn class_list(&self, out: &mut [u32]) -> Result<usize, NvStatus> {
        self.enter();
        let dst = out
            .get_mut(..CLASSES.len())
            .ok_or(status::BUFFER_TOO_SMALL)?;
        dst.copy_from_slice(&CLASSES);
        Ok(CLASSES.len())
    }

    fn engine_list(&self, out: &mut [u32]) -> Result<usize, NvStatus> {
        self.enter();
        let dst = out
            .get_mut(..ENGINES.len())
            .ok_or(status::BUFFER_TOO_SMALL)?;
        dst.copy_from_slice(&ENGINES);
        Ok(ENGINES.len())
    }

    fn reserve_arenas(&self, req: &ArenaRequest) -> Result<Arenas, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        if st.arenas.is_some() {
            return Err(status::INVALID_STATE);
        }
        let free = VRAM_BYTES - HOST_VRAM;
        let want = if req.vram_bytes == 0 {
            free.saturating_sub(req.vram_keep)
        } else {
            req.vram_bytes
        };
        let want = want / (64 << 20) * (64 << 20);
        if want == 0 || want.saturating_add(req.vram_keep) > free {
            return Err(status::NO_MEMORY);
        }
        if req.bar1_bytes > BAR1_BYTES - HOST_BAR1
            || req.userd_pages > USERD_PAGES
            || req.chids > CHIDS
        {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let a = Arenas {
            vram: FbRange {
                base: VRAM_BYTES - want,
                len: want,
            },
            bar1: Bar1Range {
                base: HOST_BAR1,
                len: req.bar1_bytes / (64 << 10) * (64 << 10),
            },
            userd: IdRange {
                first: FIRST_ARENA_ID,
                count: req.userd_pages,
            },
            chids: IdRange {
                first: FIRST_ARENA_ID,
                count: req.chids,
            },
        };
        st.arenas = Some(a);
        Ok(a)
    }

    fn domain_create(&self, d: &DomainDesc) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let a = st.arenas.ok_or(status::INVALID_STATE)?;
        if st.domains.iter().any(|x| x.owner == d.owner) {
            return Err(status::INSERT_DUPLICATE_NAME);
        }
        let empty = d.vram.len == 0 || d.bar1.len == 0 || d.userd.count == 0 || d.chids.count == 0;
        let outside = !a.vram.contains(&d.vram)
            || !a.bar1.contains(&d.bar1)
            || !a.userd.contains(&d.userd)
            || !a.chids.contains(&d.chids);
        let overlap = st.domains.iter().any(|x| {
            x.vram.overlaps(&d.vram)
                || x.bar1.overlaps(&d.bar1)
                || x.userd.overlaps(&d.userd)
                || x.chids.overlaps(&d.chids)
        });
        if empty || outside || overlap {
            return Err(status::INVALID_LIMIT);
        }
        let range = (u64::from(d.userd.first) << 32) | u64::from(d.userd.count);
        if !self.domain_table.set(d.owner.get().get(), range) {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        st.domains.push(*d);
        st.fatal_sent.retain(|o| *o != d.owner);
        Ok(())
    }

    fn domain_destroy(&self, owner: OwnerTag, _preempt_timeout_ms: u32) -> DestroyOutcome {
        self.enter();
        let outcome = {
            let mut st = self.state();
            let Some(di) = st.domains.iter().position(|d| d.owner == owner) else {
                return DestroyOutcome::Clean;
            };
            // No new deliveries for this owner from here on.
            st.domains.remove(di);
            self.domain_table.clear(owner.get().get());
            st.take_fatal(owner);
            let hung = st.units(owner).iter().any(|&i| st.obj(i).hung);
            let outcome = match (hung, st.recover_fails) {
                (false, _) => DestroyOutcome::Clean,
                (true, false) => DestroyOutcome::RecoveredHung,
                (true, true) => DestroyOutcome::GpuFatal,
            };
            if outcome == DestroyOutcome::GpuFatal {
                // dma_kill before any DMA mapping is released.
                self.kill();
            }
            while let Some(i) = st
                .objs
                .iter()
                .position(|o| o.owner == Some(owner) && o.kind == Kind::Client)
            {
                st.free_tree(i, &self.unit_table);
            }
            let before = st.bar1.len();
            st.bar1.retain(|p| p.owner != owner);
            if st.bar1.len() != before {
                st.bar1_seq += 1;
            }
            outcome
        };
        // Wait for this owner's in-flight callbacks (RFC §6.3).
        while self.in_flight().iter().any(|(o, n)| *o == owner && *n > 0) {
            std::thread::yield_now();
        }
        outcome
    }

    fn domain_usage(&self, owner: OwnerTag) -> Result<DomainUsage, NvStatus> {
        self.enter();
        let st = self.state();
        st.live(owner)?;
        Ok(st.usage(owner))
    }

    fn client_alloc(&self, owner: OwnerTag) -> Result<Handle, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let d = st.live(owner)?;
        let u = st.usage(owner);
        if u.clients >= d.max_clients || u.objects >= d.max_objects {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let h = st.handle();
        st.objs.push(Obj::new(h, Some(owner), h, 0, Kind::Client));
        Ok(h)
    }

    fn client_free(&self, owner: OwnerTag, h_client: Handle) {
        self.enter();
        let mut st = self.state();
        if let Ok(i) = st.owned(owner, h_client, h_client) {
            st.free_tree(i, &self.unit_table);
        }
    }

    fn alloc(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_parent: Handle,
        class: u32,
        params: &mut [u8],
        ext: &AllocExt,
    ) -> Result<AllocResult, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let d = st.live(owner)?;
        let pi = st.owned(owner, h_client, h_parent)?;
        if REFUSED_ALLOC_CLASSES.contains(&class) {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        let kind = kind_of(class).ok_or(status::INVALID_CLASS)?;
        let size = alloc_params_size(class).ok_or(status::INVALID_CLASS)?;
        if params.len() != size && st.mutation != Mutation::IgnoreParamsSize {
            return Err(status::INVALID_PARAM_STRUCT);
        }
        // S-3: privileged fields.
        let privileged = match kind {
            Kind::Device => {
                rd(params, nv0080_alloc::H_TARGET_CLIENT) != 0
                    || rd(params, nv0080_alloc::H_TARGET_DEVICE) != 0
            }
            Kind::Tsg => rd(params, tsg_alloc::B_IS_CALLING_CONTEXT_VGPU_PLUGIN) != 0,
            Kind::Channel => {
                rd(params, channel_alloc::FLAGS) as u32
                    & field_mask(NVOS04_FLAGS_PRIVILEGED_CHANNEL)
                    != 0
            }
            _ => false,
        };
        if privileged {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        // Malformed parameters and extras.
        let explicit_req = if kind == Kind::Vram {
            rd(params, mem_alloc::SIZE_FIELD)
        } else {
            0
        };
        if kind == Kind::Vram && explicit_req == 0 {
            return Err(status::INVALID_ARGUMENT);
        }
        let userd = match (kind, ext.userd_page) {
            (Kind::Channel, None) | (Kind::Client, _) => return Err(status::INVALID_ARGUMENT),
            (Kind::Channel, Some(p)) => Some(p),
            (_, Some(_)) => return Err(status::INVALID_ARGUMENT),
            (_, None) => None,
        };
        if let Some(p) = userd {
            if !d.userd.contains(&IdRange { first: p, count: 1 }) {
                return Err(status::INVALID_OWNER);
            }
            if st.objs.iter().any(|o| o.userd_page == Some(p)) {
                return Err(status::STATE_IN_USE);
            }
        }
        // Limits.
        if st.usage(owner).objects >= d.max_objects {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let parent_kind = st.obj(pi).kind;
        let is_unit = kind == Kind::Tsg || (kind == Kind::Channel && parent_kind != Kind::Tsg);
        if is_unit && !self.unit_table.has_room() {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let chid = if kind == Kind::Channel {
            let used: Vec<u32> = st.objs.iter().filter_map(|o| o.chid).collect();
            Some(
                (d.chids.first..d.chids.end())
                    .find(|c| !used.contains(c))
                    .ok_or(status::INSUFFICIENT_RESOURCES)?,
            )
        } else {
            None
        };
        // Placement and charging (S-4): explicit + implicit, from the domain range only.
        let explicit = explicit_req
            .checked_next_multiple_of(GRANULE)
            .ok_or(status::NO_MEMORY)?;
        let implicit = implicit_bytes(kind);
        let total = explicit.checked_add(implicit).ok_or(status::NO_MEMORY)?;
        if total > ext.vram_budget {
            return Err(status::NO_MEMORY);
        }
        let mut fb = Vec::new();
        for (len, is_implicit) in [(explicit, false), (implicit, true)] {
            if len == 0 {
                continue;
            }
            let within = if is_implicit && st.mutation == Mutation::ImplicitOutsideDomain {
                FbRange {
                    base: 0,
                    len: HOST_VRAM,
                }
            } else {
                d.vram
            };
            // Atomic failure (P7): nothing is kept on error.
            let r = st.fb_alloc(within, len, &fb).ok_or(status::NO_MEMORY)?;
            fb.push(r);
        }
        let h = st.handle();
        let parent = st.obj(pi).handle;
        let mut o = Obj::new(h, Some(owner), h_client, parent, kind);
        o.fb = fb;
        o.userd_page = userd;
        o.chid = chid;
        let mut fb_offset = 0;
        match kind {
            Kind::Channel => {
                o.engine = rd(params, channel_alloc::ENGINE_TYPE) as u32;
                o.error_notifier = rd(params, channel_alloc::H_OBJECT_ERROR) as u32;
                // S-3: deny-physical CE forced on every tagged channel.
                let f = rd(params, channel_alloc::FLAGS) as u32
                    | field_mask(NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE);
                wr(params, channel_alloc::FLAGS, f.into());
                // USERD at offset 0 of a zeroed page (H7-USERD-4).
                if let Some(p) = userd {
                    if let Some(x) = st.userd_dirty.get_mut(p as usize) {
                        *x = false;
                    }
                    if let Some(x) = st.userd_progress.get_mut(p as usize) {
                        *x = (0, 0);
                    }
                }
            }
            Kind::Tsg => o.engine = rd(params, tsg_alloc::ENGINE_TYPE) as u32,
            Kind::Vram => {
                fb_offset = o.fb.first().map_or(0, |r| r.base);
                o.size = explicit;
                wr(params, mem_alloc::OFFSET, fb_offset);
            }
            _ => {}
        }
        if is_unit {
            self.unit_table
                .set(unit_key(h_client, h), owner.get().get());
        }
        st.objs.push(o);
        Ok(AllocResult {
            handle: h,
            vram_consumed: total,
            fb_offset,
            size: if kind == Kind::Vram { explicit } else { 0 },
        })
    }

    fn free(&self, owner: OwnerTag, h_client: Handle, h_object: Handle) -> Result<(), NvStatus> {
        self.enter();
        let mut st = self.state();
        st.live(owner)?;
        let i = st.owned(owner, h_client, h_object)?;
        st.free_tree(i, &self.unit_table);
        Ok(())
    }

    fn control(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_object: Handle,
        cmd: u32,
        params: &mut [u8],
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let st = self.state();
        st.live(owner)?;
        let i = st.owned(owner, h_client, h_object)?;
        if REFUSED_SCHED_CONTROLS.contains(&cmd) {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        // The one control the fake models.
        if cmd != NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION || st.obj(i).kind != Kind::Subdevice {
            return Err(status::NOT_SUPPORTED);
        }
        if Some(params.len()) != control_params_size(cmd)
            && st.mutation != Mutation::IgnoreParamsSize
        {
            return Err(status::INVALID_PARAM_STRUCT);
        }
        if rd(params, event_set_notification::EVENT) as u32 == NV2080_NOTIFIERS_RC_ERROR
            && st.mutation != Mutation::AcceptRcErrorEvent
        {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        Ok(())
    }

    fn mem_describe(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_device: Handle,
        runs: &[PinnedRun],
        _attr: MemAttr,
    ) -> Result<Handle, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let d = st.live(owner)?;
        let di = st.owned(owner, h_client, h_device)?;
        if st.obj(di).kind != Kind::Device {
            return Err(status::INVALID_OBJECT_HANDLE);
        }
        let total: u64 = runs.iter().map(|r| u64::from(r.pages)).sum();
        if runs.is_empty() || runs.iter().any(|r| r.pages == 0) || total > 1 << 20 {
            return Err(status::INVALID_ARGUMENT);
        }
        if st.usage(owner).objects >= d.max_objects {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let h = st.handle();
        let mut o = Obj::new(h, Some(owner), h_client, h_device, Kind::SysMem);
        o.pages = total;
        o.size = total * 4096;
        st.objs.push(o);
        Ok(h)
    }

    fn mem_revoke(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_memory: Handle,
        _preempt_timeout_ms: u32,
    ) -> DestroyOutcome {
        self.enter();
        let mut st = self.state();
        // Linearizable: an object already gone, or not the owner's, is a no-op.
        let Ok(i) = st.owned(owner, h_client, h_memory) else {
            return DestroyOutcome::Clean;
        };
        if st.obj(i).kind != Kind::SysMem {
            return DestroyOutcome::Clean;
        }
        // Mappings and invalidates.
        let before = st.maps.len();
        st.maps.retain(|m| m.mem != h_memory);
        if st.maps.len() != before {
            st.tlb_seq += 1;
        }
        // One preempt of every unit; a hung one means dma_kill first.
        let hung = st.units(owner).iter().any(|&u| st.obj(u).hung);
        let outcome = if hung {
            self.kill();
            DestroyOutcome::GpuFatal
        } else {
            DestroyOutcome::Clean
        };
        // DMA mappings released with the object.
        st.free_tree(i, &self.unit_table);
        outcome
    }

    fn event_alloc(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_parent: Handle,
        notify_index: u32,
        cookie: u64,
    ) -> Result<Handle, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let d = st.live(owner)?;
        st.owned(owner, h_client, h_parent)?;
        if notify_index & 0xffff == NV2080_NOTIFIERS_RC_ERROR {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        if notify_index & 0xffff_0000 != 0 {
            return Err(status::INVALID_ARGUMENT);
        }
        if st.usage(owner).objects >= d.max_objects {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let h = st.handle();
        let mut o = Obj::new(h, Some(owner), h_client, h_parent, Kind::Event);
        o.notify_index = notify_index;
        o.cookie = cookie;
        st.objs.push(o);
        Ok(h)
    }

    fn map_va(&self, owner: OwnerTag, m: &MapVa) -> Result<u64, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        st.live(owner)?;
        let di = st.owned(owner, m.h_client, m.h_dma)?;
        let mi = st.owned(owner, m.h_client, m.h_memory)?;
        if st.obj(di).kind != Kind::VaSpace || !matches!(st.obj(mi).kind, Kind::Vram | Kind::SysMem)
        {
            return Err(status::INVALID_OBJECT_HANDLE);
        }
        if m.flags & MAP_FLAGS_REFUSED != 0 {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        let size = st.obj(mi).size;
        if m.length == 0 || m.offset.checked_add(m.length).is_none_or(|e| e > size) {
            return Err(status::INVALID_LIMIT);
        }
        let len = m
            .length
            .checked_next_multiple_of(4096)
            .ok_or(status::INVALID_LIMIT)?;
        let va = match m.fixed_va {
            Some(v) => {
                let r = FbRange { base: v, len };
                let clash = st.maps.iter().any(|x| {
                    x.dma == m.h_dma
                        && FbRange {
                            base: x.va,
                            len: x.len,
                        }
                        .overlaps(&r)
                });
                if !v.is_multiple_of(4096) || v.checked_add(len).is_none() || clash {
                    return Err(status::INVALID_ADDRESS);
                }
                v
            }
            None => {
                let v = st.next_va;
                st.next_va = st.next_va.saturating_add(len.next_multiple_of(GRANULE));
                v
            }
        };
        st.maps.push(VaMap {
            client: m.h_client,
            dma: m.h_dma,
            mem: m.h_memory,
            va,
            len,
        });
        Ok(va)
    }

    fn unmap_va(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_dma: Handle,
        h_memory: Handle,
        va: u64,
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        st.live(owner)?;
        st.owned(owner, h_client, h_dma)?;
        st.owned(owner, h_client, h_memory)?;
        let k = st
            .maps
            .iter()
            .position(|x| x.client == h_client && x.dma == h_dma && x.va == va)
            .ok_or(status::INVALID_ADDRESS)?;
        if st.maps.get(k).map(|x| x.mem) != Some(h_memory) {
            return Err(status::INVALID_OBJECT_HANDLE);
        }
        st.maps.remove(k);
        st.tlb_seq += 1;
        Ok(())
    }

    fn bar1_map(
        &self,
        owner: OwnerTag,
        bar1: Bar1Range,
        fb_offset: u64,
        _cache: CpuCache,
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let d = st.live(owner)?;
        let fb = FbRange {
            base: fb_offset,
            len: bar1.len,
        };
        let fits = |a: u64, l: u64| a.checked_add(l).is_some();
        if !fits(bar1.base, bar1.len)
            || !fits(fb_offset, bar1.len)
            || !d.bar1.contains(&bar1)
            || !d.vram.contains(&fb)
        {
            return Err(status::INVALID_OWNER);
        }
        if !bar1.base.is_multiple_of(4096)
            || !bar1.len.is_multiple_of(4096)
            || !fb_offset.is_multiple_of(4096)
        {
            return Err(status::INVALID_OFFSET);
        }
        if bar1.len == 0 {
            return Err(status::INVALID_LIMIT);
        }
        if st.bar1.iter().any(|p| p.bar1.overlaps(&bar1)) {
            return Err(status::STATE_IN_USE);
        }
        st.bar1.push(Bar1Pte {
            owner,
            bar1,
            fb: fb_offset,
        });
        Ok(())
    }

    fn bar1_unmap(&self, owner: OwnerTag, bar1: Bar1Range) {
        self.enter();
        let mut st = self.state();
        let any_owner = st.mutation == Mutation::Bar1UnmapAnyOwner;
        let before = st.bar1.len();
        st.bar1
            .retain(|p| !((any_owner || p.owner == owner) && p.bar1.overlaps(&bar1)));
        if st.bar1.len() != before {
            st.bar1_seq += 1;
        }
    }

    fn userd_page(&self, owner: OwnerTag, page: u32) -> Result<UserdPage, NvStatus> {
        // No lock and no allocation (H7-R9): the lock-free domain table only.
        let range = self
            .domain_table
            .get(owner.get().get())
            .ok_or(status::INVALID_STATE)?;
        let r = IdRange {
            first: (range >> 32) as u32,
            count: range as u32,
        };
        if !r.contains(&IdRange {
            first: page,
            count: 1,
        }) {
            return Err(status::INVALID_OWNER);
        }
        Ok(UserdPage {
            pfn: USERD_PFN_BASE + u64::from(page),
            cache: CpuCache::Uncached,
        })
    }

    fn channel_progress(&self, owner: OwnerTag, page: u32) -> Result<(u32, u32), NvStatus> {
        self.enter();
        let st = self.state();
        let d = st.live(owner)?;
        if !d.userd.contains(&IdRange {
            first: page,
            count: 1,
        }) {
            return Err(status::INVALID_OWNER);
        }
        Ok(st
            .userd_progress
            .get(page as usize)
            .copied()
            .unwrap_or_default())
    }

    fn tsg_schedule(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        s: &TsgSched,
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        st.live(owner)?;
        let i = st.unit(owner, h_client, h_tsg)?;
        if !(TIMESLICE_MIN_US..=TIMESLICE_MAX_US).contains(&s.timeslice_us)
            || s.interleave > NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH
        {
            return Err(status::INVALID_ARGUMENT);
        }
        let o = &mut st.objs[i];
        if s.enabled && o.disabled {
            return Err(status::INVALID_STATE);
        }
        o.sched = *s;
        Ok(())
    }

    fn tsg_preempt(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        timeout_ms: u32,
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        st.live(owner)?;
        let i = st.unit(owner, h_client, h_tsg)?;
        if timeout_ms > PREEMPT_MAX_TIMEOUT_MS {
            return Err(status::INVALID_ARGUMENT);
        }
        let o = &mut st.objs[i];
        if o.hung {
            o.disabled = true;
            o.sched.enabled = false;
            return Err(status::TIMEOUT);
        }
        Ok(())
    }

    fn tsg_recover(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        write_notifier: bool,
    ) -> Result<(), NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        st.live(owner)?;
        let i = st.unit(owner, h_client, h_tsg)?;
        if st.recover_fails {
            return Err(status::TIMEOUT);
        }
        let unit = st.obj(i).handle;
        {
            let o = &mut st.objs[i];
            o.disabled = true;
            o.sched.enabled = false;
            o.hung = false;
            o.fault_pending = false;
        }
        // Channels of the unit: the TSG's children, or the channel itself.
        let chans: Vec<usize> = (0..st.objs.len())
            .filter(|&k| {
                st.obj(k).kind == Kind::Channel
                    && (st.obj(k).handle == unit || st.obj(k).parent == unit)
            })
            .collect();
        for k in chans {
            let (client, ch, n) = {
                let c = st.obj(k);
                (c.client, c.handle, c.error_notifier)
            };
            if !write_notifier || n == 0 {
                continue;
            }
            // H7-R7: only a VRAM notifier of the domain; never a described one.
            match st.find(n).map(|x| st.obj(x).kind) {
                Some(Kind::Vram) => st.notifier_writes.push((client, ch)),
                Some(Kind::SysMem) if st.mutation == Mutation::WriteDescribedNotifier => {
                    st.notifier_writes.push((client, ch));
                    st.described_writes.push(owner);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn tsg_owner(&self, h_client: Handle, h_tsg: Handle) -> Option<OwnerTag> {
        // Lock-free (atomic callers): the unit table only.
        self.unit_table
            .get(unit_key(h_client, h_tsg))
            .and_then(NonZeroU64::new)
            .map(OwnerTag::new)
    }

    fn scrub(&self, fb: FbRange, _timeout_ms: u32) -> Result<u64, NvStatus> {
        self.enter();
        self.gpu()?;
        let mut st = self.state();
        let a = st.arenas.ok_or(status::INVALID_STATE)?;
        if fb.len == 0 || fb.base.checked_add(fb.len).is_none() || !a.vram.contains(&fb) {
            return Err(status::INVALID_LIMIT);
        }
        let busy = st.domains.iter().any(|d| {
            d.vram.overlaps(&fb)
                && st
                    .objs
                    .iter()
                    .any(|o| o.owner == Some(d.owner) && o.kind == Kind::Client)
        });
        if busy {
            return Err(status::STATE_IN_USE);
        }
        if st.scrub_hangs {
            return Err(status::TIMEOUT);
        }
        let doomed: Vec<u64> = st
            .fb_data
            .range(fb.base..fb.end())
            .map(|(k, _)| *k)
            .collect();
        for k in doomed {
            st.fb_data.remove(&k);
        }
        Ok(fb.len / 64)
    }

    fn dma_kill(&self) {
        // Any context: atomics only, no lock. gpu_fatal(GpuLost) is queued by `settle`.
        self.kill();
    }
}

impl HostRmInject for FakeHostRm<'_> {
    fn inject_unattributed_fault(&self) {
        let mut st = self.state();
        let owners: Vec<OwnerTag> = st.domains.iter().map(|d| d.owner).collect();
        for o in owners {
            st.pending
                .push_back(Delivery::Fatal(o, FatalReason::Unattributed));
        }
    }

    fn set_scrub_hangs(&self, on: bool) {
        self.state().scrub_hangs = on;
    }

    fn set_recover_fails(&self, on: bool) {
        self.state().recover_fails = on;
    }
}

impl HostRmTrigger for FakeHostRm<'_> {
    fn settle(&self) -> u32 {
        self.deliver()
    }

    fn channel_fault(&self, h_channel: Handle, rc_type: u32, fault_va: u64, access: u32) -> bool {
        let mut st = self.state();
        let Some(i) = st
            .find(h_channel)
            .filter(|&i| st.obj(i).kind == Kind::Channel)
        else {
            return false;
        };
        let Some(owner) = st.obj(i).owner else {
            return true; // host channel: bare-metal path, no sink
        };
        // Attribution by hardware identity (the object), never USERD contents.
        let (client, parent, page, engine) = {
            let c = st.obj(i);
            (c.client, c.parent, c.userd_page.unwrap_or(0), c.engine)
        };
        let unit_h = match st.find(parent) {
            Some(p) if st.obj(p).kind == Kind::Tsg => parent,
            _ => h_channel,
        };
        let Some(ui) = st.find(unit_h) else {
            return false;
        };
        let u = &mut st.objs[ui];
        u.disabled = true;
        u.sched.enabled = false;
        if u.fault_pending {
            return true; // coalesced until recovery
        }
        u.fault_pending = true;
        st.pending.push_back(Delivery::Fault(
            owner,
            ChannelFault {
                h_client: client,
                h_channel,
                h_tsg: unit_h,
                userd_page: page,
                rc_type,
                engine_type: engine,
                status: status::INVALID_ADDRESS,
                fault_va,
                access,
            },
        ));
        true
    }

    fn notify(&self, h_event: Handle, info32: u32) -> bool {
        let mut st = self.state();
        let Some(i) = st.find(h_event).filter(|&i| st.obj(i).kind == Kind::Event) else {
            return false;
        };
        let e = st.obj(i);
        let Some(owner) = e.owner else {
            return false;
        };
        let n = Notification {
            cookie: e.cookie,
            notify_index: e.notify_index,
            info32,
            info16: 0,
            status: status::OK,
        };
        st.pending.push_back(Delivery::Notify(owner, n));
        true
    }

    fn hang(&self, h_tsg: Handle, on: bool) -> bool {
        let mut st = self.state();
        match st.find(h_tsg) {
            Some(i) => {
                st.objs[i].hung = on;
                true
            }
            None => false,
        }
    }

    fn userd_write(&self, page: u32, get: u32, put: u32) -> bool {
        let mut st = self.state();
        let ok = st.userd_progress.get(page as usize).is_some();
        if let Some(x) = st.userd_progress.get_mut(page as usize) {
            *x = (get, put);
        }
        if let Some(x) = st.userd_dirty.get_mut(page as usize) {
            *x = true;
        }
        ok
    }

    fn fb_write(&self, fb: u64, v: u8) -> bool {
        self.state().fb_data.insert(fb, v);
        true
    }

    fn host_object(&self) -> Option<(Handle, Handle)> {
        let mut st = self.state();
        let c = st.handle();
        st.objs.push(Obj::new(c, None, c, 0, Kind::Client));
        let d = st.handle();
        st.objs.push(Obj::new(d, None, c, c, Kind::Device));
        Some((c, d))
    }
}

impl HostRmObserve for FakeHostRm<'_> {
    fn observable(&self, _what: Observable) -> bool {
        true
    }

    fn now_ns(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn bus_master(&self) -> bool {
        self.bus_master.load(Ordering::SeqCst)
    }

    fn dma_mapped_pages(&self, owner: OwnerTag) -> u64 {
        self.state().usage(owner).described_pages
    }

    fn described_frame_writes(&self, owner: OwnerTag) -> u64 {
        self.state()
            .described_writes
            .iter()
            .filter(|o| **o == owner)
            .count() as u64
    }

    fn gpu_mappings(&self, h_client: Handle, h_memory: Handle) -> usize {
        self.state()
            .maps
            .iter()
            .filter(|m| m.client == h_client && m.mem == h_memory)
            .count()
    }

    fn tlb_seq(&self) -> u64 {
        self.state().tlb_seq
    }

    fn bar1_seq(&self) -> u64 {
        self.state().bar1_seq
    }

    fn bar1_translate(&self, bar1_off: u64) -> Option<u64> {
        let st = self.state();
        st.bar1
            .iter()
            .find(|p| bar1_off >= p.bar1.base && bar1_off < p.bar1.end())
            .map(|p| p.fb + (bar1_off - p.bar1.base))
    }

    fn fb_read(&self, fb: u64) -> u8 {
        self.state().fb_data.get(&fb).copied().unwrap_or(0)
    }

    fn for_each_tagged_fb(&self, owner: OwnerTag, f: &mut dyn FnMut(FbRange)) {
        let ranges: Vec<FbRange> = self
            .state()
            .objs
            .iter()
            .filter(|o| o.owner == Some(owner))
            .flat_map(|o| o.fb.iter().copied())
            .collect();
        for r in ranges {
            f(r);
        }
    }

    fn unit_state(&self, h_client: Handle, h_tsg: Handle) -> Option<UnitState> {
        let st = self.state();
        let i = st
            .find(h_tsg)
            .filter(|&i| st.obj(i).client == h_client && st.is_unit(i))?;
        let o = st.obj(i);
        Some(UnitState {
            sched: o.sched,
            disabled: o.disabled,
        })
    }

    fn userd_is_zero(&self, page: u32) -> bool {
        let st = self.state();
        !st.userd_dirty.get(page as usize).copied().unwrap_or(true)
            && st.userd_progress.get(page as usize) == Some(&(0, 0))
    }

    fn notifier_writes(&self, h_client: Handle, h_channel: Handle) -> u32 {
        self.state()
            .notifier_writes
            .iter()
            .filter(|w| **w == (h_client, h_channel))
            .count() as u32
    }
}

#[cfg(test)]
mod fake_tests {
    use super::*;
    use core::sync::atomic::AtomicU32;

    #[derive(Default)]
    struct Count(AtomicU32);
    impl HostRmSink for Count {
        fn notify(&self, _: OwnerTag, _: &Notification) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn channel_fault(&self, _: OwnerTag, _: &ChannelFault) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn gpu_fatal(&self, _: OwnerTag, _: FatalReason) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn one() -> OwnerTag {
        OwnerTag::new(NonZeroU64::MIN)
    }

    fn domain(rm: &FakeHostRm<'_>) -> DomainDesc {
        let a = rm
            .reserve_arenas(&ArenaRequest {
                vram_bytes: 256 << 20,
                vram_keep: 0,
                bar1_bytes: 16 << 20,
                userd_pages: 16,
                chids: 16,
            })
            .unwrap();
        DomainDesc {
            owner: one(),
            uuid: [0; 16],
            vram: a.vram,
            bar1: a.bar1,
            userd: a.userd,
            chids: a.chids,
            max_clients: 2,
            max_objects: 16,
            compute_preempt: ComputePreempt::Wfi,
        }
    }

    #[test]
    fn params_must_be_size_exact() {
        let sink = Count::default();
        let rm = FakeHostRm::new(&sink);
        let d = domain(&rm);
        rm.domain_create(&d).unwrap();
        let c = rm.client_alloc(one()).unwrap();
        let ext = AllocExt::default();
        for len in [0, nv0080_alloc::SIZE - 1, nv0080_alloc::SIZE + 1] {
            let mut p = std::vec![0u8; len];
            assert_eq!(
                rm.alloc(one(), c, c, NV01_DEVICE_0, &mut p, &ext),
                Err(status::INVALID_PARAM_STRUCT)
            );
        }
        let mut p = [0u8; nv0080_alloc::SIZE];
        let dev = rm
            .alloc(one(), c, c, NV01_DEVICE_0, &mut p, &ext)
            .unwrap()
            .handle;
        let mut p = [0u8; nv2080_alloc::SIZE];
        let sub = rm
            .alloc(one(), c, dev, NV20_SUBDEVICE_0, &mut p, &ext)
            .unwrap()
            .handle;
        let mut short = [0u8; 8];
        assert_eq!(
            rm.control(
                one(),
                c,
                sub,
                NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION,
                &mut short
            ),
            Err(status::INVALID_PARAM_STRUCT)
        );
        rm.domain_destroy(one(), 10);
    }

    #[test]
    fn detach_needs_no_domain_and_frees_everything() {
        let sink = Count::default();
        let rm = FakeHostRm::new(&sink);
        let d = domain(&rm);
        rm.domain_create(&d).unwrap();
        rm.client_alloc(one()).unwrap();
        assert_eq!(rm.detach(), Err(status::STATE_IN_USE));
        assert_eq!(rm.domain_destroy(one(), 10), DestroyOutcome::Clean);
        assert_eq!(rm.tagged_objects(), 0);
        assert_eq!(rm.detach(), Ok(()));
    }

    #[test]
    fn dma_kill_queues_gpu_lost_without_a_lock() {
        let sink = Count::default();
        let rm = FakeHostRm::new(&sink);
        let d = domain(&rm);
        rm.domain_create(&d).unwrap();
        let held = rm.state();
        rm.dma_kill(); // must not block on the held state lock
        drop(held);
        assert!(!rm.bus_master());
        assert_eq!(sink.0.load(Ordering::SeqCst), 0);
        rm.dma_kill();
        assert_eq!(rm.settle(), 1);
        assert_eq!(rm.settle(), 0);
        assert_eq!(rm.client_alloc(one()), Err(status::GPU_IS_LOST));
    }

    #[test]
    fn lock_free_lookups_work_while_the_state_lock_is_held() {
        let sink = Count::default();
        let rm = FakeHostRm::new(&sink);
        let d = domain(&rm);
        rm.domain_create(&d).unwrap();
        let c = rm.client_alloc(one()).unwrap();
        let mut p = [0u8; nv0080_alloc::SIZE];
        let dev = rm
            .alloc(one(), c, c, NV01_DEVICE_0, &mut p, &AllocExt::default())
            .unwrap()
            .handle;
        let mut p = [0u8; tsg_alloc::SIZE];
        let ext = AllocExt {
            vram_budget: u64::MAX,
            userd_page: None,
        };
        let g = rm
            .alloc(one(), c, dev, KEPLER_CHANNEL_GROUP_A, &mut p, &ext)
            .unwrap()
            .handle;
        let held = rm.state();
        assert_eq!(rm.tsg_owner(c, g), Some(one()));
        assert_eq!(rm.tsg_owner(c, dev), None);
        assert!(rm.userd_page(one(), d.userd.first).is_ok());
        drop(held);
        rm.domain_destroy(one(), 10);
        assert_eq!(rm.tsg_owner(c, g), None);
        assert_eq!(
            rm.userd_page(one(), d.userd.first),
            Err(status::INVALID_STATE)
        );
    }
}
