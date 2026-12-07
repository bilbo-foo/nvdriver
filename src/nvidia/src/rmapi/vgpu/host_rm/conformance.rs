//! Conformance suite for [`HostRm`] (RFC #754 §10).
//!
//! Written once, `no_std`, with no allocation, so it can run:
//! - (a) against [`super::fake::FakeHostRm`] in `cargo test` (CI);
//! - (b) against the real implementation from a test-only kernel module build
//!   (`--cfg nv_rs_host_rm_conformance`), before arming. Upstream then implements
//!   [`HostRmInject`] (the RFC's three hooks) for the real RM, and the suite's harness
//!   implements [`HostRmTrigger`] with real GPU work and [`HostRmObserve`] with what it
//!   can see.
//!
//! Every check returns `Err(Failure)` naming the RFC test and the broken rule. The module
//! denies `unwrap`, `expect`, `panic!`, slice indexing and unchecked arithmetic, so no
//! check can panic. Checks that need an observation the implementation lacks
//! ([`HostRmObserve::observable`]) are skipped and counted in [`Report::skipped`].
//! Every `HostRm` call goes through [`Watched`], which counts calls in progress, so a
//! sink callback made from inside a `HostRm` call is caught (H7-FLT-5).
//!
//! Evidence: a pass against the fake proves the suite and the adapter only. The isolation
//! claims rest on suite (b) passing on silicon.
//!
//! Not covered here: PRIV-3 (`NvP64` fields: needs a header-generated table), PRIV-4
//! (rights masks), OWN-1 beyond VRAM accounting, OWN-3 (dup), FLT-2 (host channels),
//! FLT-4, SCHED-2 (`gpu_nice`), SCHED-4, LEAK-1, LIFE-2 (fuzz), DESC-2/3, EV-1, USERD-5,
//! CTX-1/2, and `unmap_va` with `DEFER_TLB_INVALIDATION` (PLACE-4: the trait has no flags
//! argument for it). REV-1 and SINK-1 have threaded variants in the std test harness.

#![deny(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)]

use super::consts::*;
use super::*;
use crate::rmapi::status;
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

/// Everything the suite needs from an implementation.
pub trait Testable: HostRm + HostRmInject + HostRmTrigger + HostRmObserve {}
impl<T: HostRm + HostRmInject + HostRmTrigger + HostRmObserve + ?Sized> Testable for T {}

/// A broken rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The RFC test (`H7-...`).
    pub test: &'static str,
    /// What went wrong.
    pub what: &'static str,
}

/// Result of one check.
pub type Check = Result<(), Failure>;

/// What a passing run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Assertions that ran.
    pub checks: u32,
    /// Observation-gated blocks skipped because the implementation cannot observe them.
    pub skipped: u32,
}

fn fail(test: &'static str, what: &'static str) -> Failure {
    Failure { test, what }
}

trait OrFail<T> {
    fn or_fail(self, test: &'static str, what: &'static str) -> Result<T, Failure>;
}
impl<T, E> OrFail<T> for Result<T, E> {
    fn or_fail(self, test: &'static str, what: &'static str) -> Result<T, Failure> {
        self.map_err(|_| fail(test, what))
    }
}
impl<T> OrFail<T> for Option<T> {
    fn or_fail(self, test: &'static str, what: &'static str) -> Result<T, Failure> {
        self.ok_or(fail(test, what))
    }
}

// -------------------------------------------------------------------- recorder

/// What the sink received for one owner. Atomics only (R-LOCK-4).
pub struct Recorder {
    notifies: AtomicU32,
    faults: AtomicU32,
    fatals: AtomicU32,
    last_cookie: AtomicU64,
    last_info32: AtomicU32,
    /// `h_client, h_channel, h_tsg, userd_page, rc_type, engine_type, status, access`.
    last_fault: [AtomicU32; 8],
    last_fault_va: AtomicU64,
    last_fatal: AtomicU32,
    /// Set once the owner's `domain_destroy` returned: any later callback is a bug.
    closed: AtomicBool,
    after_close: AtomicU32,
}

impl Recorder {
    /// A recorder with nothing received.
    pub const fn new() -> Self {
        Self {
            notifies: AtomicU32::new(0),
            faults: AtomicU32::new(0),
            fatals: AtomicU32::new(0),
            last_cookie: AtomicU64::new(0),
            last_info32: AtomicU32::new(0),
            last_fault: [const { AtomicU32::new(0) }; 8],
            last_fault_va: AtomicU64::new(0),
            last_fatal: AtomicU32::new(0),
            closed: AtomicBool::new(false),
            after_close: AtomicU32::new(0),
        }
    }

    /// Back to a fresh state for a new domain of this owner.
    pub fn reset(&self) {
        for a in [
            &self.notifies,
            &self.faults,
            &self.fatals,
            &self.last_info32,
            &self.last_fatal,
            &self.after_close,
        ] {
            a.store(0, SeqCst);
        }
        for a in &self.last_fault {
            a.store(0, SeqCst);
        }
        self.last_cookie.store(0, SeqCst);
        self.last_fault_va.store(0, SeqCst);
        self.closed.store(false, SeqCst);
    }

    /// Mark the owner's domain destroyed: later callbacks count in [`Self::after_close`].
    pub fn close(&self) {
        self.closed.store(true, SeqCst);
    }

    /// `notify` callbacks received.
    pub fn notifies(&self) -> u32 {
        self.notifies.load(SeqCst)
    }
    /// `channel_fault` callbacks received.
    pub fn faults(&self) -> u32 {
        self.faults.load(SeqCst)
    }
    /// `gpu_fatal` callbacks received.
    pub fn fatals(&self) -> u32 {
        self.fatals.load(SeqCst)
    }
    /// Cookie of the last notification.
    pub fn last_cookie(&self) -> u64 {
        self.last_cookie.load(SeqCst)
    }
    /// `info32` of the last notification.
    pub fn last_info32(&self) -> u32 {
        self.last_info32.load(SeqCst)
    }
    /// Reason of the last `gpu_fatal`, as `FatalReason as u32`.
    pub fn last_fatal(&self) -> u32 {
        self.last_fatal.load(SeqCst)
    }
    /// Callbacks received after [`Self::close`].
    pub fn after_close(&self) -> u32 {
        self.after_close.load(SeqCst)
    }
    /// The last fault, as received.
    pub fn last_fault(&self) -> ChannelFault {
        let f = |k: usize| self.last_fault.get(k).map_or(0, |a| a.load(SeqCst));
        ChannelFault {
            h_client: f(0),
            h_channel: f(1),
            h_tsg: f(2),
            userd_page: f(3),
            rc_type: f(4),
            engine_type: f(5),
            status: NvStatus(f(6)),
            fault_va: self.last_fault_va.load(SeqCst),
            access: f(7),
        }
    }
}

impl Default for Recorder {
    fn default() -> Self {
        Self::new()
    }
}

/// Owner slots the suite uses (slot `k` is owner `k + 1`).
pub const SLOTS: u32 = 6;
const SLOTS_USIZE: usize = SLOTS as usize;

/// The suite's sink: one [`Recorder`] per slot, plus the re-entrancy and stray counters.
/// Attach the implementation with this sink, then build an [`Env`] over both.
pub struct RecorderSet {
    slots: [Recorder; SLOTS_USIZE],
    in_call: AtomicU32,
    reentered: AtomicU32,
    stray: AtomicU32,
}

impl RecorderSet {
    /// A set with nothing received.
    pub const fn new() -> Self {
        Self {
            slots: [const { Recorder::new() }; SLOTS_USIZE],
            in_call: AtomicU32::new(0),
            reentered: AtomicU32::new(0),
            stray: AtomicU32::new(0),
        }
    }

    /// The recorder of a slot.
    pub fn slot(&self, slot: u32) -> Option<&Recorder> {
        self.slots.get(usize::try_from(slot).ok()?)
    }

    /// Callbacks that ran while a [`Watched`] `HostRm` call was in progress (H7-FLT-5).
    pub fn reentered(&self) -> u32 {
        self.reentered.load(SeqCst)
    }

    /// Callbacks for an owner the suite never created.
    pub fn stray(&self) -> u32 {
        self.stray.load(SeqCst)
    }

    fn enter(&self, owner: OwnerTag) -> Option<&Recorder> {
        if self.in_call.load(SeqCst) != 0 {
            self.reentered.fetch_add(1, SeqCst);
        }
        let r = owner
            .get()
            .get()
            .checked_sub(1)
            .and_then(|k| u32::try_from(k).ok())
            .and_then(|k| self.slot(k));
        match r {
            None => {
                self.stray.fetch_add(1, SeqCst);
            }
            Some(r) if r.closed.load(SeqCst) => {
                r.after_close.fetch_add(1, SeqCst);
            }
            Some(_) => {}
        }
        r
    }
}

impl Default for RecorderSet {
    fn default() -> Self {
        Self::new()
    }
}

impl HostRmSink for RecorderSet {
    fn notify(&self, owner: OwnerTag, n: &Notification) {
        let Some(r) = self.enter(owner) else { return };
        r.last_cookie.store(n.cookie, SeqCst);
        r.last_info32.store(n.info32, SeqCst);
        r.notifies.fetch_add(1, SeqCst);
    }

    fn channel_fault(&self, owner: OwnerTag, f: &ChannelFault) {
        let Some(r) = self.enter(owner) else { return };
        let v = [
            f.h_client,
            f.h_channel,
            f.h_tsg,
            f.userd_page,
            f.rc_type,
            f.engine_type,
            f.status.0,
            f.access,
        ];
        for (a, x) in r.last_fault.iter().zip(v) {
            a.store(x, SeqCst);
        }
        r.last_fault_va.store(f.fault_va, SeqCst);
        r.faults.fetch_add(1, SeqCst);
    }

    fn gpu_fatal(&self, owner: OwnerTag, reason: FatalReason) {
        let Some(r) = self.enter(owner) else { return };
        r.last_fatal.store(reason as u32, SeqCst);
        r.fatals.fetch_add(1, SeqCst);
    }
}

// -------------------------------------------------------------------- watched calls

/// A [`HostRm`] that counts its calls in progress in a [`RecorderSet`], so a sink
/// callback from inside any call is seen (H7-FLT-5). Single-threaded use.
pub struct Watched<'a, R: ?Sized> {
    rm: &'a R,
    in_call: &'a AtomicU32,
}

struct InCall<'a>(&'a AtomicU32);
impl Drop for InCall<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl<'a, R: HostRm + ?Sized> Watched<'a, R> {
    /// Watch `rm`'s calls with `sink`'s counter.
    pub fn new(rm: &'a R, sink: &'a RecorderSet) -> Self {
        Self {
            rm,
            in_call: &sink.in_call,
        }
    }
    fn go(&self) -> InCall<'a> {
        self.in_call.fetch_add(1, SeqCst);
        InCall(self.in_call)
    }
}

impl<R: HostRm + ?Sized> HostRm for Watched<'_, R> {
    fn caps(&self) -> HostCaps {
        let _g = self.go();
        self.rm.caps()
    }
    fn class_list(&self, out: &mut [u32]) -> Result<usize, NvStatus> {
        let _g = self.go();
        self.rm.class_list(out)
    }
    fn engine_list(&self, out: &mut [u32]) -> Result<usize, NvStatus> {
        let _g = self.go();
        self.rm.engine_list(out)
    }
    fn reserve_arenas(&self, req: &ArenaRequest) -> Result<Arenas, NvStatus> {
        let _g = self.go();
        self.rm.reserve_arenas(req)
    }
    fn domain_create(&self, d: &DomainDesc) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.domain_create(d)
    }
    fn domain_destroy(&self, owner: OwnerTag, preempt_timeout_ms: u32) -> DestroyOutcome {
        let _g = self.go();
        self.rm.domain_destroy(owner, preempt_timeout_ms)
    }
    fn domain_usage(&self, owner: OwnerTag) -> Result<DomainUsage, NvStatus> {
        let _g = self.go();
        self.rm.domain_usage(owner)
    }
    fn client_alloc(&self, owner: OwnerTag) -> Result<Handle, NvStatus> {
        let _g = self.go();
        self.rm.client_alloc(owner)
    }
    fn client_free(&self, owner: OwnerTag, h_client: Handle) {
        let _g = self.go();
        self.rm.client_free(owner, h_client)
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
        let _g = self.go();
        self.rm.alloc(owner, h_client, h_parent, class, params, ext)
    }
    fn free(&self, owner: OwnerTag, h_client: Handle, h_object: Handle) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.free(owner, h_client, h_object)
    }
    fn control(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_object: Handle,
        cmd: u32,
        params: &mut [u8],
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.control(owner, h_client, h_object, cmd, params)
    }
    fn mem_describe(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_device: Handle,
        runs: &[PinnedRun],
        attr: MemAttr,
    ) -> Result<Handle, NvStatus> {
        let _g = self.go();
        self.rm.mem_describe(owner, h_client, h_device, runs, attr)
    }
    fn mem_revoke(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_memory: Handle,
        preempt_timeout_ms: u32,
    ) -> DestroyOutcome {
        let _g = self.go();
        self.rm
            .mem_revoke(owner, h_client, h_memory, preempt_timeout_ms)
    }
    fn event_alloc(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_parent: Handle,
        notify_index: u32,
        cookie: u64,
    ) -> Result<Handle, NvStatus> {
        let _g = self.go();
        self.rm
            .event_alloc(owner, h_client, h_parent, notify_index, cookie)
    }
    fn map_va(&self, owner: OwnerTag, m: &MapVa) -> Result<u64, NvStatus> {
        let _g = self.go();
        self.rm.map_va(owner, m)
    }
    fn unmap_va(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_dma: Handle,
        h_memory: Handle,
        va: u64,
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.unmap_va(owner, h_client, h_dma, h_memory, va)
    }
    fn bar1_map(
        &self,
        owner: OwnerTag,
        bar1: Bar1Range,
        fb_offset: u64,
        cache: CpuCache,
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.bar1_map(owner, bar1, fb_offset, cache)
    }
    fn bar1_unmap(&self, owner: OwnerTag, bar1: Bar1Range) {
        let _g = self.go();
        self.rm.bar1_unmap(owner, bar1)
    }
    fn userd_page(&self, owner: OwnerTag, page: u32) -> Result<UserdPage, NvStatus> {
        let _g = self.go();
        self.rm.userd_page(owner, page)
    }
    fn channel_progress(&self, owner: OwnerTag, page: u32) -> Result<(u32, u32), NvStatus> {
        let _g = self.go();
        self.rm.channel_progress(owner, page)
    }
    fn tsg_schedule(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        s: &TsgSched,
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.tsg_schedule(owner, h_client, h_tsg, s)
    }
    fn tsg_preempt(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        timeout_ms: u32,
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.tsg_preempt(owner, h_client, h_tsg, timeout_ms)
    }
    fn tsg_recover(
        &self,
        owner: OwnerTag,
        h_client: Handle,
        h_tsg: Handle,
        write_notifier: bool,
    ) -> Result<(), NvStatus> {
        let _g = self.go();
        self.rm.tsg_recover(owner, h_client, h_tsg, write_notifier)
    }
    fn tsg_owner(&self, h_client: Handle, h_tsg: Handle) -> Option<OwnerTag> {
        let _g = self.go();
        self.rm.tsg_owner(h_client, h_tsg)
    }
    fn scrub(&self, fb: FbRange, timeout_ms: u32) -> Result<u64, NvStatus> {
        let _g = self.go();
        self.rm.scrub(fb, timeout_ms)
    }
    fn dma_kill(&self) {
        let _g = self.go();
        self.rm.dma_kill()
    }
}

// -------------------------------------------------------------------- environment

/// VRAM per domain.
pub const DOMAIN_VRAM: u64 = 256 << 20;
/// BAR1 per domain.
pub const DOMAIN_BAR1: u64 = 16 << 20;
/// USERD pages per domain.
pub const DOMAIN_USERD: u32 = 16;
/// Channel IDs per domain.
pub const DOMAIN_CHIDS: u32 = 32;
/// VRAM budget of the suite's ordinary allocations.
const BUDGET: u64 = 64 << 20;
/// Preempt bound the suite passes to teardown calls.
const PREEMPT_MS: u32 = 100;
/// Slack the suite allows on top of a stated time bound.
const SLACK_MS: u32 = 10;
/// Most classes the suite reads from `class_list` (kept off a large stack frame).
const CLASS_LIST_MAX: usize = 160;
const NS_PER_MS: u64 = 1_000_000;

/// The owner tag of a slot (`slot + 1`).
pub fn owner(slot: u32) -> OwnerTag {
    OwnerTag::new(NonZeroU64::MIN.saturating_add(u64::from(slot)))
}

fn nth(base: u64, k: u32, step: u64) -> Option<u64> {
    base.checked_add(u64::from(k).checked_mul(step)?)
}

fn nth32(first: u32, k: u32, step: u32) -> Option<u32> {
    first.checked_add(k.checked_mul(step)?)
}

/// The suite's view of one attached implementation.
pub struct Env<'a, R: Testable + ?Sized> {
    /// `HostRm` calls, counted for H7-FLT-5.
    pub rm: Watched<'a, R>,
    /// Test hooks.
    pub hooks: &'a R,
    /// The sink `hooks` was attached with.
    pub sink: &'a RecorderSet,
    /// The arenas reserved for the suite.
    pub arenas: Arenas,
    /// `caps()` at setup.
    pub caps: HostCaps,
    /// The GPFIFO channel class picked from `class_list()`.
    pub channel_class: u32,
    checks: Cell<u32>,
    skipped: Cell<u32>,
}

impl<'a, R: Testable + ?Sized> Env<'a, R> {
    /// Read the capabilities, pick the channel class and reserve arenas for [`SLOTS`]
    /// domains (once per attachment). `rm` must report to `sink`.
    pub fn new(rm: &'a R, sink: &'a RecorderSet) -> Result<Self, Failure> {
        const T: &str = "setup";
        let w = Watched::new(rm, sink);
        let caps = w.caps();
        let channel_class = pick_channel_class(&w)?;
        let req = ArenaRequest {
            vram_bytes: nth(0, SLOTS, DOMAIN_VRAM).or_fail(T, "arena size")?,
            vram_keep: 0,
            bar1_bytes: nth(0, SLOTS, DOMAIN_BAR1).or_fail(T, "arena size")?,
            userd_pages: SLOTS.checked_mul(DOMAIN_USERD).or_fail(T, "arena size")?,
            chids: SLOTS.checked_mul(DOMAIN_CHIDS).or_fail(T, "arena size")?,
        };
        let arenas = w
            .reserve_arenas(&req)
            .or_fail("H7-LIFE-1", "reserve_arenas failed")?;
        Ok(Self {
            rm: w,
            hooks: rm,
            sink,
            arenas,
            caps,
            channel_class,
            checks: Cell::new(0),
            skipped: Cell::new(0),
        })
    }

    /// What has run so far.
    pub fn report(&self) -> Report {
        Report {
            checks: self.checks.get(),
            skipped: self.skipped.get(),
        }
    }

    fn ensure(&self, c: bool, test: &'static str, what: &'static str) -> Check {
        self.checks.set(self.checks.get().saturating_add(1));
        if c {
            Ok(())
        } else {
            Err(fail(test, what))
        }
    }

    /// Whether `what` is observable; counts a skip when not.
    fn can(&self, what: Observable) -> bool {
        let ok = self.hooks.observable(what);
        if !ok {
            self.skipped.set(self.skipped.get().saturating_add(1));
        }
        ok
    }

    fn now(&self) -> Option<u64> {
        self.can(Observable::Clock).then(|| self.hooks.now_ns())
    }

    /// Elapsed since `start` is within `ms` plus slack (true when there is no clock).
    fn within(&self, start: Option<u64>, ms: u32) -> bool {
        let Some(t0) = start else { return true };
        let bound = u64::from(ms)
            .saturating_add(u64::from(SLACK_MS))
            .saturating_mul(NS_PER_MS);
        self.hooks.now_ns().saturating_sub(t0) <= bound
    }

    /// The descriptor of a slot's domain (owner `slot + 1`).
    pub fn desc(&self, slot: u32) -> Result<DomainDesc, Failure> {
        const T: &str = "setup";
        let a = &self.arenas;
        Ok(DomainDesc {
            owner: owner(slot),
            uuid: [u8::try_from(slot).unwrap_or(u8::MAX); 16],
            vram: FbRange {
                base: nth(a.vram.base, slot, DOMAIN_VRAM).or_fail(T, "vram range")?,
                len: DOMAIN_VRAM,
            },
            bar1: Bar1Range {
                base: nth(a.bar1.base, slot, DOMAIN_BAR1).or_fail(T, "bar1 range")?,
                len: DOMAIN_BAR1,
            },
            userd: IdRange {
                first: nth32(a.userd.first, slot, DOMAIN_USERD).or_fail(T, "userd range")?,
                count: DOMAIN_USERD,
            },
            chids: IdRange {
                first: nth32(a.chids.first, slot, DOMAIN_CHIDS).or_fail(T, "chid range")?,
                count: DOMAIN_CHIDS,
            },
            max_clients: 4,
            max_objects: 256,
            compute_preempt: ComputePreempt::Wfi,
        })
    }

    fn rec(&self, slot: u32) -> Result<&'a Recorder, Failure> {
        self.sink
            .slot(slot)
            .or_fail("setup", "no recorder for slot")
    }

    /// Create a slot's domain; returns its recorder, reset.
    pub fn create(&self, slot: u32) -> Result<&'a Recorder, Failure> {
        self.create_as(slot, slot)
    }

    /// Create a domain on `ranges`' ranges for the owner of slot `who`.
    pub fn create_as(&self, ranges: u32, who: u32) -> Result<&'a Recorder, Failure> {
        let rec = self.rec(who)?;
        rec.reset();
        let d = DomainDesc {
            owner: owner(who),
            ..self.desc(ranges)?
        };
        self.rm
            .domain_create(&d)
            .or_fail("setup", "domain_create failed")?;
        Ok(rec)
    }

    /// Destroy a slot's domain and expect `want`.
    pub fn destroy_expect(&self, slot: u32, want: DestroyOutcome, test: &'static str) -> Check {
        let got = self.rm.domain_destroy(owner(slot), PREEMPT_MS);
        self.rec(slot)?.close();
        self.ensure(got == want, test, "domain_destroy outcome")
    }

    /// Destroy a slot's domain and expect `Clean`.
    pub fn destroy(&self, slot: u32, test: &'static str) -> Check {
        self.destroy_expect(slot, DestroyOutcome::Clean, test)
    }

    fn settle(&self) {
        self.hooks.settle();
    }
}

#[inline(never)]
fn pick_channel_class<R: HostRm + ?Sized>(rm: &R) -> Result<u32, Failure> {
    const T: &str = "setup";
    let mut list = [0u32; CLASS_LIST_MAX];
    let n = rm.class_list(&mut list).or_fail(T, "class_list")?;
    let list = list.get(..n).or_fail(T, "class_list count")?;
    for need in [
        NV01_DEVICE_0,
        NV20_SUBDEVICE_0,
        NV01_MEMORY_LOCAL_USER,
        FERMI_VASPACE_A,
        KEPLER_CHANNEL_GROUP_A,
    ] {
        if !list.contains(&need) {
            return Err(fail(T, "class_list lacks a class the suite needs"));
        }
    }
    list.iter()
        .copied()
        .find(|&c| is_channel_class(c))
        .or_fail(T, "class_list has no GPFIFO channel class")
}

// -------------------------------------------------------------------- object helpers

/// A client with a device, a subdevice and a VA space.
#[derive(Clone, Copy, Debug)]
pub struct Tree {
    /// The client.
    pub client: Handle,
    /// `NV01_DEVICE_0`.
    pub device: Handle,
    /// `NV20_SUBDEVICE_0`.
    pub subdevice: Handle,
    /// `FERMI_VASPACE_A`.
    pub vas: Handle,
    /// `vram_consumed` of the three objects.
    pub vram: u64,
}

fn ext() -> AllocExt {
    AllocExt {
        vram_budget: BUDGET,
        userd_page: None,
    }
}

/// Allocate a [`Tree`] for `o`.
pub fn tree<R: HostRm + ?Sized>(rm: &R, o: OwnerTag) -> Result<Tree, Failure> {
    const T: &str = "setup";
    let client = rm.client_alloc(o).or_fail(T, "client_alloc")?;
    let d = rm
        .alloc(
            o,
            client,
            client,
            NV01_DEVICE_0,
            &mut [0u8; nv0080_alloc::SIZE],
            &ext(),
        )
        .or_fail(T, "device")?;
    let s = rm
        .alloc(
            o,
            client,
            d.handle,
            NV20_SUBDEVICE_0,
            &mut [0u8; nv2080_alloc::SIZE],
            &ext(),
        )
        .or_fail(T, "subdevice")?;
    let v = rm
        .alloc(
            o,
            client,
            d.handle,
            FERMI_VASPACE_A,
            &mut [0u8; vaspace_alloc::SIZE],
            &ext(),
        )
        .or_fail(T, "vaspace")?;
    Ok(Tree {
        client,
        device: d.handle,
        subdevice: s.handle,
        vas: v.handle,
        vram: d
            .vram_consumed
            .saturating_add(s.vram_consumed)
            .saturating_add(v.vram_consumed),
    })
}

fn tsg<R: HostRm + ?Sized>(rm: &R, o: OwnerTag, t: &Tree) -> Result<AllocResult, NvStatus> {
    let mut p = [0u8; tsg_alloc::SIZE];
    wr(
        &mut p,
        tsg_alloc::ENGINE_TYPE,
        NV2080_ENGINE_TYPE_GRAPHICS.into(),
    );
    rm.alloc(
        o,
        t.client,
        t.device,
        KEPLER_CHANNEL_GROUP_A,
        &mut p,
        &ext(),
    )
}

/// A GPFIFO channel of `class` under `parent` on USERD page `page`, with error notifier
/// `notifier` (0 = none) and extra NVOS04 `flags`. Returns the result and the flags RM
/// wrote back.
#[inline(never)]
fn channel_with<R: HostRm + ?Sized>(
    rm: &R,
    class: u32,
    o: OwnerTag,
    t: &Tree,
    parent: Handle,
    page: Option<u32>,
    notifier: Handle,
    flags: u32,
) -> (Result<AllocResult, NvStatus>, u32) {
    let mut p = [0u8; channel_alloc::SIZE];
    wr(
        &mut p,
        channel_alloc::ENGINE_TYPE,
        NV2080_ENGINE_TYPE_GRAPHICS.into(),
    );
    wr(&mut p, channel_alloc::H_OBJECT_ERROR, notifier.into());
    wr(&mut p, channel_alloc::FLAGS, flags.into());
    let e = AllocExt {
        vram_budget: BUDGET,
        userd_page: page,
    };
    let r = rm.alloc(o, t.client, parent, class, &mut p, &e);
    (r, rd(&p, channel_alloc::FLAGS) as u32)
}

fn channel<R: Testable + ?Sized>(
    env: &Env<'_, R>,
    o: OwnerTag,
    t: &Tree,
    parent: Handle,
    page: u32,
    notifier: Handle,
) -> Result<Handle, NvStatus> {
    channel_with(
        &env.rm,
        env.channel_class,
        o,
        t,
        parent,
        Some(page),
        notifier,
        0,
    )
    .0
    .map(|r| r.handle)
}

fn vram_with<R: HostRm + ?Sized>(
    rm: &R,
    o: OwnerTag,
    t: &Tree,
    bytes: u64,
    budget: u64,
) -> Result<AllocResult, NvStatus> {
    let mut p = [0u8; mem_alloc::SIZE];
    wr(&mut p, mem_alloc::SIZE_FIELD, bytes);
    let e = AllocExt {
        vram_budget: budget,
        userd_page: None,
    };
    rm.alloc(o, t.client, t.device, NV01_MEMORY_LOCAL_USER, &mut p, &e)
}

fn vram<R: HostRm + ?Sized>(
    rm: &R,
    o: OwnerTag,
    t: &Tree,
    bytes: u64,
) -> Result<AllocResult, NvStatus> {
    vram_with(rm, o, t, bytes, BUDGET)
}

const ATTR: MemAttr = MemAttr {
    cpu_cache: CpuCache::Cached,
    gpu_read_only: false,
};

fn describe<R: HostRm + ?Sized>(
    rm: &R,
    o: OwnerTag,
    t: &Tree,
    first_pfn: u64,
    pages: u32,
) -> Result<Handle, NvStatus> {
    rm.mem_describe(
        o,
        t.client,
        t.device,
        &[PinnedRun { first_pfn, pages }],
        ATTR,
    )
}

fn set_notification<R: HostRm + ?Sized>(
    rm: &R,
    o: OwnerTag,
    t: &Tree,
    event: u32,
) -> Result<(), NvStatus> {
    let mut p = [0u8; event_set_notification::SIZE];
    wr(&mut p, event_set_notification::EVENT, event.into());
    rm.control(
        o,
        t.client,
        t.subdevice,
        NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION,
        &mut p,
    )
}

fn map(t: &Tree, h_memory: Handle, length: u64) -> MapVa {
    MapVa {
        h_client: t.client,
        h_dma: t.vas,
        h_memory,
        length,
        ..MapVa::default()
    }
}

fn sched(enabled: bool) -> TsgSched {
    TsgSched {
        enabled,
        timeslice_us: 2000,
        interleave: NVA06C_CTRL_INTERLEAVE_LEVEL_MEDIUM,
        preempt: false,
    }
}

fn usage<R: HostRm + ?Sized>(rm: &R, o: OwnerTag) -> Result<DomainUsage, Failure> {
    rm.domain_usage(o).or_fail("setup", "domain_usage")
}

// -------------------------------------------------------------------- the checks

/// §5.2 discovery and H7-R10 bounds.
pub fn discovery<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-R10/§5.2";
    let rm = &env.rm;
    env.ensure(env.caps.max_wait_ms > 0, T, "max_wait_ms is 0")?;
    let need = u32::try_from(channel_alloc::SIZE).unwrap_or(u32::MAX);
    env.ensure(
        env.caps.max_params_size >= need,
        T,
        "max_params_size below the channel params",
    )?;
    let mut big = [0u32; 64];
    let n = rm.engine_list(&mut big).or_fail(T, "engine_list")?;
    env.ensure(n > 0, T, "no engines")?;
    if let Some(short) = big.get_mut(..n.saturating_sub(1)) {
        short.fill(0xa5a5_a5a5);
        let r = rm.engine_list(short);
        env.ensure(
            r == Err(status::BUFFER_TOO_SMALL) && short.iter().all(|&x| x == 0xa5a5_a5a5),
            T,
            "engine_list: too small, or wrote into a short buffer",
        )?;
    }
    let mut few = [0xa5a5_a5a5u32; 2];
    env.ensure(
        rm.class_list(&mut few) == Err(status::BUFFER_TOO_SMALL) && few == [0xa5a5_a5a5; 2],
        T,
        "class_list: too small, or wrote into a short buffer",
    )
}

/// H7-LIFE-1 (in-trait part) and H7-LIFE-3, with `domain_create`'s error precedence.
pub fn life<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-LIFE-1/3";
    let rm = &env.rm;
    env.ensure(
        rm.reserve_arenas(&ArenaRequest::default()) == Err(status::INVALID_STATE),
        T,
        "second reserve_arenas",
    )?;
    env.create(0)?;
    let d0 = env.desc(0)?;
    env.ensure(
        rm.domain_create(&d0) == Err(status::INSERT_DUPLICATE_NAME),
        T,
        "live descriptor again: duplicate owner must win over overlap",
    )?;
    let dup_disjoint = DomainDesc {
        owner: owner(0),
        ..env.desc(1)?
    };
    env.ensure(
        rm.domain_create(&dup_disjoint) == Err(status::INSERT_DUPLICATE_NAME),
        T,
        "duplicate owner with free ranges",
    )?;
    let overlapping = DomainDesc {
        vram: d0.vram,
        ..env.desc(1)?
    };
    env.ensure(
        rm.domain_create(&overlapping) == Err(status::INVALID_LIMIT),
        T,
        "overlapping VRAM",
    )?;
    let outside = DomainDesc {
        vram: FbRange {
            base: env.arenas.vram.end(),
            len: DOMAIN_VRAM,
        },
        ..env.desc(1)?
    };
    env.ensure(
        rm.domain_create(&outside) == Err(status::INVALID_LIMIT),
        T,
        "VRAM outside the arena",
    )?;
    let empty = DomainDesc {
        bar1: Bar1Range {
            base: env.desc(1)?.bar1.base,
            len: 0,
        },
        ..env.desc(1)?
    };
    env.ensure(
        rm.domain_create(&empty) == Err(status::INVALID_LIMIT),
        T,
        "empty BAR1 range",
    )?;
    env.ensure(
        rm.domain_usage(owner(1)) == Err(status::INVALID_STATE),
        T,
        "refused create left a domain",
    )?;
    let o = owner(0);
    let t = tree(rm, o)?;
    env.destroy(0, T)?;
    env.ensure(
        rm.client_alloc(o) == Err(status::INVALID_STATE)
            && rm.free(o, t.client, t.device) == Err(status::INVALID_STATE)
            && rm.domain_usage(o) == Err(status::INVALID_STATE),
        T,
        "domain or objects survived destroy",
    )?;
    env.ensure(
        rm.domain_destroy(o, PREEMPT_MS) == DestroyOutcome::Clean,
        T,
        "destroy of an unknown owner",
    )?;
    // H7-LIFE-3: re-create with identical ranges; it works again.
    env.create(0)?;
    let t2 = tree(rm, o)?;
    env.ensure(usage(rm, o)?.clients == 1, T, "re-created domain")?;
    rm.client_free(o, t2.client);
    env.ensure(usage(rm, o)?.objects == 0, T, "client_free left objects")?;
    env.destroy(0, T)
}

/// One foreign handle pair against every handle-taking method (H7-OWN-2 / E-1).
fn foreign_case<R: Testable + ?Sized>(
    env: &Env<'_, R>,
    a: OwnerTag,
    ta: &Tree,
    own_mem: Handle,
    client: Handle,
    obj: Handle,
) -> Check {
    const T: &str = "H7-OWN-2";
    const BAD: NvStatus = status::INVALID_OBJECT_HANDLE;
    let rm = &env.rm;
    let mut ctl = [0xa5u8; event_set_notification::SIZE];
    let r_ctl = rm.control(
        a,
        client,
        obj,
        NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION,
        &mut ctl,
    );
    let mut sub = [0xa5u8; nv2080_alloc::SIZE];
    let r_alloc = rm.alloc(a, client, obj, NV20_SUBDEVICE_0, &mut sub, &ext());
    env.ensure(
        r_ctl == Err(BAD)
            && r_alloc.err() == Some(BAD)
            && ctl.iter().chain(sub.iter()).all(|&b| b == 0xa5),
        T,
        "control/alloc: foreign handle not answered as not-found, or params touched",
    )?;
    let s = sched(false);
    env.ensure(
        rm.free(a, client, obj) == Err(BAD)
            && rm.tsg_schedule(a, client, obj, &s) == Err(BAD)
            && rm.tsg_preempt(a, client, obj, 10) == Err(BAD)
            && rm.tsg_recover(a, client, obj, false) == Err(BAD)
            && rm.event_alloc(a, client, obj, 5, 1) == Err(BAD)
            && rm.mem_describe(
                a,
                client,
                obj,
                &[PinnedRun {
                    first_pfn: 1,
                    pages: 1,
                }],
                ATTR,
            ) == Err(BAD),
        T,
        "free/tsg_*/event_alloc/mem_describe: foreign handle not answered as not-found",
    )?;
    let dma_side = MapVa {
        h_client: client,
        h_dma: obj,
        h_memory: own_mem,
        length: 4096,
        ..MapVa::default()
    };
    let mem_side = MapVa {
        h_client: client,
        h_dma: ta.vas,
        h_memory: obj,
        length: 4096,
        ..MapVa::default()
    };
    env.ensure(
        rm.map_va(a, &dma_side) == Err(BAD)
            && rm.map_va(a, &mem_side) == Err(BAD)
            && rm.unmap_va(a, client, obj, own_mem, 0) == Err(BAD)
            && rm.unmap_va(a, client, ta.vas, obj, 0) == Err(BAD),
        T,
        "map_va/unmap_va: foreign handle not answered as not-found",
    )
}

/// H7-OWN-2 / H7-OWN-4: other domains', the host's and never-allocated handles answer
/// identically with no effect; infallible calls naming another domain's objects leave it
/// intact; ranges outside (or straddling out of) the domain answer `INVALID_OWNER`.
pub fn ownership<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-OWN-2";
    let rm = &env.rm;
    env.create(0)?;
    env.create(1)?;
    let (a, b) = (owner(0), owner(1));
    let (da, db) = (env.desc(0)?, env.desc(1)?);
    let ta = tree(rm, a)?;
    let tb = tree(rm, b)?;
    let mem_a = vram(rm, a, &ta, 64 << 10).or_fail(T, "vram a")?.handle;
    // B's state that A must not be able to touch.
    let gb = tsg(rm, b, &tb).or_fail(T, "tsg b")?.handle;
    let mem_b = describe(rm, b, &tb, 0x9000, 2).or_fail(T, "describe b")?;
    rm.map_va(b, &map(&tb, mem_b, 4096)).or_fail(T, "map b")?;
    let wb = Bar1Range {
        base: db.bar1.base,
        len: 0x10000,
    };
    rm.bar1_map(b, wb, db.vram.base, CpuCache::WriteCombined)
        .or_fail(T, "bar1 b")?;
    let ub = usage(rm, b)?;
    let ua = usage(rm, a)?;
    let never: Handle = 0x7fff_fff1;
    foreign_case(env, a, &ta, mem_a, tb.client, tb.device)?;
    foreign_case(env, a, &ta, mem_a, tb.client, gb)?;
    foreign_case(env, a, &ta, mem_a, never, never)?;
    foreign_case(env, a, &ta, mem_a, ta.client, never)?;
    foreign_case(env, a, &ta, mem_a, ta.client, tb.device)?;
    foreign_case(env, a, &ta, mem_a, ta.client, gb)?;
    match env.hooks.host_object() {
        Some((hc, ho)) => {
            foreign_case(env, a, &ta, mem_a, hc, ho)?;
            foreign_case(env, a, &ta, mem_a, ta.client, ho)?;
        }
        None => env.skipped.set(env.skipped.get().saturating_add(1)),
    }
    env.ensure(
        rm.tsg_owner(tb.client, gb) == Some(b),
        T,
        "tsg_owner of B's unit",
    )?;
    env.ensure(
        rm.tsg_owner(ta.client, gb).is_none() && rm.tsg_owner(tb.client, tb.device).is_none(),
        T,
        "tsg_owner across clients, or of a non-unit",
    )?;
    // Infallible calls naming B's objects from A.
    env.ensure(
        rm.mem_revoke(a, tb.client, mem_b, PREEMPT_MS) == DestroyOutcome::Clean,
        T,
        "mem_revoke across owners",
    )?;
    rm.client_free(a, tb.client);
    rm.bar1_unmap(a, wb);
    env.ensure(
        usage(rm, b)? == ub && usage(rm, a)? == ua,
        T,
        "a refused or cross-owner call changed a domain",
    )?;
    // H7-OWN-4: ranges outside the domain, including straddles.
    const T4: &str = "H7-OWN-4";
    let in_a = Bar1Range {
        base: da.bar1.base,
        len: 0x2000,
    };
    let fb_end = da.vram.end().checked_sub(0x1000).or_fail(T4, "range")?;
    let bar1_end = Bar1Range {
        base: da.bar1.end().checked_sub(0x1000).or_fail(T4, "range")?,
        len: 0x2000,
    };
    let bar1_seq = env.can(Observable::Bar1).then(|| env.hooks.bar1_seq());
    for (w, fb, what) in [
        (wb, da.vram.base, "BAR1 of another domain"),
        (in_a, db.vram.base, "FB of another domain"),
        (in_a, fb_end, "FB range straddling the domain's end"),
        (
            bar1_end,
            da.vram.base,
            "BAR1 window straddling into the next domain",
        ),
    ] {
        env.ensure(
            rm.bar1_map(a, w, fb, CpuCache::WriteCombined) == Err(status::INVALID_OWNER),
            T4,
            what,
        )?;
    }
    if let Some(s) = bar1_seq {
        env.ensure(
            env.hooks.bar1_translate(in_a.base).is_none()
                && env.hooks.bar1_translate(bar1_end.base).is_none()
                && env.hooks.bar1_seq() == s,
            T4,
            "refused bar1_map had an effect",
        )?;
        env.ensure(
            env.hooks.bar1_translate(wb.base) == Some(db.vram.base),
            T,
            "B's BAR1 window lost",
        )?;
    }
    env.ensure(
        rm.userd_page(a, db.userd.first) == Err(status::INVALID_OWNER),
        T4,
        "userd_page of another domain",
    )?;
    env.ensure(
        rm.channel_progress(a, db.userd.first) == Err(status::INVALID_OWNER),
        T4,
        "channel_progress of another domain",
    )?;
    env.ensure(
        channel(env, a, &ta, ta.device, db.userd.first, 0) == Err(status::INVALID_OWNER),
        T4,
        "channel on another domain's USERD page",
    )?;
    if env.can(Observable::GpuMappings) {
        env.ensure(
            env.hooks.gpu_mappings(tb.client, mem_b) == 1,
            T,
            "B's mapping lost",
        )?;
    }
    env.ensure(usage(rm, a)? == ua, T4, "refused call changed the domain")?;
    env.destroy(0, T)?;
    env.destroy(1, T)
}

/// H7-PRIV-1/2/5/6: privilege forcing.
pub fn privilege<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T1: &str = "H7-PRIV-1";
    let rm = &env.rm;
    env.create(0)?;
    let o = owner(0);
    let t = tree(rm, o)?;
    let d = env.desc(0)?;
    let deny = status::INSUFFICIENT_PERMISSIONS;
    for f in [nv0080_alloc::H_TARGET_CLIENT, nv0080_alloc::H_TARGET_DEVICE] {
        let mut p = [0u8; nv0080_alloc::SIZE];
        wr(&mut p, f, 1);
        env.ensure(
            rm.alloc(o, t.client, t.client, NV01_DEVICE_0, &mut p, &ext())
                .err()
                == Some(deny),
            T1,
            "hTargetClient/hTargetDevice",
        )?;
    }
    let mut p = [0u8; tsg_alloc::SIZE];
    wr(&mut p, tsg_alloc::B_IS_CALLING_CONTEXT_VGPU_PLUGIN, 1);
    env.ensure(
        rm.alloc(
            o,
            t.client,
            t.device,
            KEPLER_CHANNEL_GROUP_A,
            &mut p,
            &ext(),
        )
        .err()
            == Some(deny),
        T1,
        "bIsCallingContextVgpuPlugin",
    )?;
    let (r, _) = channel_with(
        rm,
        env.channel_class,
        o,
        &t,
        t.device,
        Some(d.userd.first),
        0,
        field_mask(NVOS04_FLAGS_PRIVILEGED_CHANNEL),
    );
    env.ensure(r.err() == Some(deny), T1, "PRIVILEGED_CHANNEL")?;
    // PRIV-2: refused whatever the params (checked before the parameter size).
    for class in REFUSED_ALLOC_CLASSES {
        env.ensure(
            rm.alloc(o, t.client, t.device, class, &mut [], &ext())
                .err()
                == Some(deny),
            "H7-PRIV-2",
            "class only reachable through mem_describe/event_alloc",
        )?;
    }
    env.ensure(
        rm.alloc(o, t.client, t.client, NV01_ROOT, &mut [], &ext())
            .err()
            == Some(status::INVALID_CLASS),
        "H7-PRIV-2",
        "NV01_ROOT through alloc",
    )?;
    // PRIV-5: every refused control, with its exact size and with none, on a TSG and on
    // a channel.
    const T5: &str = "H7-PRIV-5";
    let g = tsg(rm, o, &t).or_fail(T5, "tsg")?.handle;
    let c = channel(env, o, &t, g, d.userd.first, 0).or_fail(T5, "channel")?;
    for obj in [g, c] {
        for cmd in REFUSED_SCHED_CONTROLS {
            let mut p = [0u8; 8];
            let n = control_params_size(cmd).unwrap_or(0).min(p.len());
            let exact = p.get_mut(..n).or_fail(T5, "size")?;
            env.ensure(
                rm.control(o, t.client, obj, cmd, exact) == Err(deny)
                    && rm.control(o, t.client, obj, cmd, &mut []) == Err(deny),
                T5,
                "scheduling control on a tagged object",
            )?;
        }
    }
    env.ensure(
        set_notification(rm, o, &t, NV2080_NOTIFIERS_RC_ERROR) == Err(deny),
        T5,
        "EVENT_SET_NOTIFICATION for RC_ERROR",
    )?;
    env.ensure(
        set_notification(rm, o, &t, 5).is_ok(),
        T5,
        "EVENT_SET_NOTIFICATION for an ordinary index",
    )?;
    env.ensure(
        rm.event_alloc(o, t.client, t.subdevice, NV2080_NOTIFIERS_RC_ERROR, 1) == Err(deny),
        T5,
        "event_alloc for RC_ERROR",
    )?;
    // PRIV-6: deny-physical CE forced and written back.
    let (r, flags) = channel_with(
        rm,
        env.channel_class,
        o,
        &t,
        g,
        d.userd.first.checked_add(1),
        0,
        0,
    );
    r.or_fail("H7-PRIV-6", "channel")?;
    env.ensure(
        flags & field_mask(NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE) != 0,
        "H7-PRIV-6",
        "deny-physical CE not forced",
    )?;
    env.destroy(0, T1)
}

/// H7-R10: parameter buffers must be exactly the structure's size; a refused size has no
/// effect.
pub fn params<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-R10";
    let rm = &env.rm;
    env.create(0)?;
    let o = owner(0);
    let t = tree(rm, o)?;
    let d = env.desc(0)?;
    let g = tsg(rm, o, &t).or_fail(T, "tsg")?.handle;
    let before = usage(rm, o)?;
    let mut buf = [0u8; channel_alloc::SIZE.saturating_add(1)];
    for (class, parent, size) in [
        (NV01_DEVICE_0, t.client, nv0080_alloc::SIZE),
        (NV20_SUBDEVICE_0, t.device, nv2080_alloc::SIZE),
        (FERMI_VASPACE_A, t.device, vaspace_alloc::SIZE),
        (KEPLER_CHANNEL_GROUP_A, t.device, tsg_alloc::SIZE),
        (NV01_MEMORY_LOCAL_USER, t.device, mem_alloc::SIZE),
        (env.channel_class, g, channel_alloc::SIZE),
    ] {
        let page = is_channel_class(class).then_some(d.userd.first);
        let e = AllocExt {
            vram_budget: BUDGET,
            userd_page: page,
        };
        for len in [0, size.saturating_sub(1), size.saturating_add(1)] {
            buf.fill(0);
            // A valid size field, so only the length is wrong.
            wr(
                &mut buf,
                mem_alloc::SIZE_FIELD,
                if class == NV01_MEMORY_LOCAL_USER {
                    4096
                } else {
                    0
                },
            );
            let p = buf.get_mut(..len).or_fail(T, "len")?;
            env.ensure(
                rm.alloc(o, t.client, parent, class, p, &e).err()
                    == Some(status::INVALID_PARAM_STRUCT),
                T,
                "alloc accepted a parameter buffer of the wrong size",
            )?;
        }
    }
    for len in [0usize, 8, event_set_notification::SIZE.saturating_add(1)] {
        let p = buf.get_mut(..len).or_fail(T, "len")?;
        p.fill(0);
        env.ensure(
            rm.control(
                o,
                t.client,
                t.subdevice,
                NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION,
                p,
            ) == Err(status::INVALID_PARAM_STRUCT),
            T,
            "control accepted a parameter buffer of the wrong size",
        )?;
    }
    env.ensure(usage(rm, o)? == before, T, "a refused size had an effect")?;
    env.destroy(0, T)
}

/// H7-PLACE-1/2/3/4: placement inside the domain range, exact accounting, no fallback,
/// refused map flags.
pub fn placement<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T1: &str = "H7-PLACE-1";
    const T3: &str = "H7-PLACE-3";
    let rm = &env.rm;
    env.create(2)?;
    let o = owner(2);
    let d = env.desc(2)?;
    let t = tree(rm, o)?;
    let mut live_sum = t.vram;
    let mut live = [0 as Handle; 4];
    for (slot, size) in live
        .iter_mut()
        .zip([1u64 << 20, 3 << 20, 64 << 10, 5 << 20])
    {
        let r = vram(rm, o, &t, size).or_fail(T1, "vram")?;
        *slot = r.handle;
        env.ensure(
            d.vram.contains(&FbRange {
                base: r.fb_offset,
                len: r.size,
            }) && r.size >= size,
            T1,
            "explicit VRAM outside the domain",
        )?;
        live_sum = live_sum.saturating_add(r.vram_consumed);
    }
    // Implicit VRAM too: a TSG and a channel.
    let g = tsg(rm, o, &t).or_fail(T1, "tsg")?;
    live_sum = live_sum.saturating_add(g.vram_consumed);
    let (c, _) = channel_with(
        rm,
        env.channel_class,
        o,
        &t,
        g.handle,
        Some(d.userd.first),
        0,
        0,
    );
    live_sum = live_sum.saturating_add(c.or_fail(T1, "channel")?.vram_consumed);
    let freed = vram(rm, o, &t, 2 << 20).or_fail(T1, "vram to free")?;
    rm.free(o, t.client, freed.handle).or_fail(T1, "free")?;
    let u = usage(rm, o)?;
    env.ensure(
        u.vram_consumed == live_sum,
        T3,
        "domain_usage != sum of vram_consumed of live objects",
    )?;
    if env.can(Observable::TaggedFb) {
        let (mut sum, mut outside) = (0u64, false);
        env.hooks.for_each_tagged_fb(o, &mut |r| {
            outside |= !d.vram.contains(&r);
            sum = sum.saturating_add(r.len);
        });
        env.ensure(!outside, T1, "implicit or explicit FB outside the domain")?;
        env.ensure(
            sum == u.vram_consumed,
            T3,
            "domain_usage != FB the objects hold",
        )?;
    }
    // PLACE-2: budget and range exhaustion leave nothing behind, with no fallback.
    const T2: &str = "H7-PLACE-2";
    env.ensure(
        vram_with(rm, o, &t, 2 << 20, 1 << 20).err() == Some(status::NO_MEMORY),
        T2,
        "budget not enforced",
    )?;
    env.ensure(
        vram_with(rm, o, &t, DOMAIN_VRAM, u64::MAX).err() == Some(status::NO_MEMORY),
        T2,
        "range exhaustion fell back",
    )?;
    env.ensure(
        vram_with(rm, o, &t, u64::MAX, u64::MAX).err() == Some(status::NO_MEMORY),
        T2,
        "size overflow",
    )?;
    env.ensure(usage(rm, o)? == u, T2, "failed alloc left something behind")?;
    // PLACE-4: each refused NVOS46 field, alone; nothing gets mapped.
    const T4: &str = "H7-PLACE-4";
    let first = live.first().copied().unwrap_or(0);
    let maps_before = env
        .can(Observable::GpuMappings)
        .then(|| env.hooks.gpu_mappings(t.client, first));
    for f in MAP_FLAGS_REFUSED_FIELDS {
        let m = MapVa {
            flags: field_mask(f),
            ..map(&t, first, 4096)
        };
        env.ensure(
            rm.map_va(o, &m) == Err(status::INSUFFICIENT_PERMISSIONS),
            T4,
            "refused NVOS46 flag accepted",
        )?;
    }
    if let Some(n) = maps_before {
        env.ensure(
            env.hooks.gpu_mappings(t.client, first) == n,
            T4,
            "refused map left a mapping",
        )?;
    }
    env.destroy(2, T1)?;
    // PLACE-3: everything returns after destroy; the whole range is allocatable again.
    env.create(2)?;
    env.ensure(
        usage(rm, o)?.vram_consumed == 0,
        T3,
        "usage after re-create",
    )?;
    let t = tree(rm, o)?;
    let room = DOMAIN_VRAM
        .checked_sub(t.vram)
        .or_fail(T3, "tree larger than the domain")?;
    let all = vram_with(rm, o, &t, room, u64::MAX)
        .or_fail(T3, "the whole domain is not allocatable after re-create")?;
    env.ensure(
        all.vram_consumed == room && usage(rm, o)?.vram_consumed == DOMAIN_VRAM,
        T3,
        "full-domain accounting",
    )?;
    env.destroy(2, T3)
}

/// H7-USERD-1..4 (H11).
pub fn userd<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-USERD";
    let rm = &env.rm;
    env.create(3)?;
    let o = owner(3);
    let d = env.desc(3)?;
    let t = tree(rm, o)?;
    let p0 = d.userd.first;
    let g = tsg(rm, o, &t).or_fail(T, "tsg")?.handle;
    // USERD-2: the four statuses.
    let (r, _) = channel_with(rm, env.channel_class, o, &t, g, None, 0, 0);
    env.ensure(
        r.err() == Some(status::INVALID_ARGUMENT),
        T,
        "channel without userd_page",
    )?;
    let e = AllocExt {
        vram_budget: BUDGET,
        userd_page: Some(p0),
    };
    env.ensure(
        rm.alloc(
            o,
            t.client,
            t.device,
            FERMI_VASPACE_A,
            &mut [0u8; vaspace_alloc::SIZE],
            &e,
        )
        .err()
            == Some(status::INVALID_ARGUMENT),
        T,
        "userd_page on a non-channel class",
    )?;
    channel(env, o, &t, g, p0, 0).or_fail(T, "channel")?;
    env.ensure(
        channel(env, o, &t, g, p0, 0) == Err(status::STATE_IN_USE),
        T,
        "USERD page shared by two channels",
    )?;
    env.ensure(
        channel(env, o, &t, g, d.userd.end(), 0) == Err(status::INVALID_OWNER),
        T,
        "USERD page past the domain",
    )?;
    // USERD-1: progress reads the page.
    env.ensure(env.hooks.userd_write(p0, 7, 9), T, "userd_write")?;
    env.ensure(
        rm.channel_progress(o, p0) == Ok((7, 9)),
        T,
        "channel_progress",
    )?;
    env.ensure(rm.userd_page(o, p0).is_ok(), T, "userd_page")?;
    let last = d.userd.end().checked_sub(1).or_fail(T, "range")?;
    env.ensure(
        rm.userd_page(o, last).is_ok(),
        T,
        "userd_page of the last page",
    )?;
    // USERD-4: the next domain, of another owner, gets a zeroed page.
    env.destroy(3, T)?;
    env.create_as(3, 5)?;
    let o5 = owner(5);
    let t = tree(rm, o5)?;
    let g = tsg(rm, o5, &t).or_fail(T, "tsg 2")?.handle;
    channel(env, o5, &t, g, p0, 0).or_fail(T, "channel 2")?;
    if env.can(Observable::UserdContents) {
        env.ensure(
            env.hooks.userd_is_zero(p0),
            T,
            "USERD page not zeroed for the next domain",
        )?;
    }
    env.ensure(
        rm.channel_progress(o5, p0) == Ok((0, 0)),
        T,
        "stale progress for the next domain",
    )?;
    env.destroy(5, T)
}

/// H7-BAR1-1/2/3.
pub fn bar1<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-BAR1";
    let rm = &env.rm;
    env.create(4)?;
    let o = owner(4);
    let d = env.desc(4)?;
    let base = d.bar1.base.checked_add(0x10000).or_fail(T, "range")?;
    let w = Bar1Range { base, len: 0x20000 };
    let fb = d.vram.base.checked_add(0x100000).or_fail(T, "range")?;
    env.ensure(
        rm.bar1_map(o, w, d.vram.end(), CpuCache::WriteCombined) == Err(status::INVALID_OWNER),
        T,
        "FB outside the domain",
    )?;
    env.ensure(
        rm.bar1_map(o, w, fb.saturating_add(0x800), CpuCache::WriteCombined)
            == Err(status::INVALID_OFFSET),
        T,
        "unaligned FB offset",
    )?;
    env.ensure(
        rm.bar1_map(o, Bar1Range { base, len: 0 }, fb, CpuCache::WriteCombined)
            == Err(status::INVALID_LIMIT),
        T,
        "empty window",
    )?;
    rm.bar1_map(o, w, fb, CpuCache::WriteCombined)
        .or_fail(T, "bar1_map")?;
    let partial = Bar1Range {
        base: base.saturating_add(0x10000),
        len: 0x20000,
    };
    env.ensure(
        rm.bar1_map(o, w, fb, CpuCache::WriteCombined) == Err(status::STATE_IN_USE)
            && rm.bar1_map(o, partial, fb, CpuCache::WriteCombined) == Err(status::STATE_IN_USE),
        T,
        "map over a mapped page",
    )?;
    env.ensure(usage(rm, o)?.bar1_mapped == w.len, T, "bar1_mapped")?;
    if env.can(Observable::Bar1) {
        for x in [0u64, 0x1000, 0x1ffff] {
            env.ensure(
                env.hooks.bar1_translate(base.saturating_add(x)) == Some(fb.saturating_add(x)),
                "H7-BAR1-3",
                "offset identity",
            )?;
        }
        let seq = env.hooks.bar1_seq();
        rm.bar1_unmap(o, w);
        env.ensure(
            env.hooks.bar1_seq() > seq,
            "H7-BAR1-2",
            "no invalidate before bar1_unmap returned",
        )?;
        env.ensure(
            env.hooks.bar1_translate(base).is_none(),
            "H7-BAR1-2",
            "stale BAR1 translation",
        )?;
    } else {
        rm.bar1_unmap(o, w);
    }
    env.ensure(usage(rm, o)?.bar1_mapped == 0, T, "bar1_mapped after unmap")?;
    env.destroy(4, T)
}

/// `map_va`/`unmap_va` (H7-R1, S-8): errors, the TLB invalidate, the time bound.
pub fn gpu_va<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-R1 map_va/unmap_va";
    let rm = &env.rm;
    env.create(4)?;
    let o = owner(4);
    let t = tree(rm, o)?;
    let m1 = vram(rm, o, &t, 64 << 10).or_fail(T, "vram")?;
    let m2 = vram(rm, o, &t, 64 << 10).or_fail(T, "vram 2")?;
    env.ensure(
        rm.map_va(o, &map(&t, m1.handle, 0)) == Err(status::INVALID_LIMIT),
        T,
        "zero length",
    )?;
    let past = MapVa {
        offset: m1.size,
        ..map(&t, m1.handle, 4096)
    };
    env.ensure(
        rm.map_va(o, &past) == Err(status::INVALID_LIMIT),
        T,
        "past the object",
    )?;
    let odd = MapVa {
        fixed_va: Some(0x1_0000_0800),
        ..map(&t, m1.handle, 4096)
    };
    env.ensure(
        rm.map_va(o, &odd) == Err(status::INVALID_ADDRESS),
        T,
        "unaligned fixed VA",
    )?;
    let t0 = env.now();
    let va = rm
        .map_va(o, &map(&t, m1.handle, 4096))
        .or_fail(T, "map_va")?;
    env.ensure(
        env.within(t0, env.caps.max_wait_ms),
        T,
        "map_va over max_wait_ms",
    )?;
    let fixed = MapVa {
        fixed_va: Some(va),
        ..map(&t, m2.handle, 4096)
    };
    env.ensure(
        rm.map_va(o, &fixed) == Err(status::INVALID_ADDRESS),
        T,
        "fixed VA over a live mapping",
    )?;
    env.ensure(
        rm.unmap_va(o, t.client, t.vas, m2.handle, va) == Err(status::INVALID_OBJECT_HANDLE),
        T,
        "unmap_va with the wrong memory object",
    )?;
    env.ensure(
        rm.unmap_va(o, t.client, t.vas, m1.handle, va.saturating_add(0x10_0000))
            == Err(status::INVALID_ADDRESS),
        T,
        "unmap_va where nothing is mapped",
    )?;
    let seq = env.can(Observable::GpuMappings).then(|| {
        (
            env.hooks.tlb_seq(),
            env.hooks.gpu_mappings(t.client, m1.handle),
        )
    });
    let t0 = env.now();
    rm.unmap_va(o, t.client, t.vas, m1.handle, va)
        .or_fail(T, "unmap_va")?;
    env.ensure(
        env.within(t0, env.caps.max_wait_ms),
        T,
        "unmap_va over max_wait_ms",
    )?;
    if let Some((s, n)) = seq {
        env.ensure(
            n == 1 && env.hooks.tlb_seq() > s && env.hooks.gpu_mappings(t.client, m1.handle) == 0,
            T,
            "unmap_va returned before the TLB invalidate, or left the mapping",
        )?;
    }
    env.ensure(
        rm.unmap_va(o, t.client, t.vas, m1.handle, va) == Err(status::INVALID_ADDRESS),
        T,
        "second unmap_va",
    )?;
    env.destroy(4, T)
}

/// H7-DESC-1 and the single-threaded part of H7-REV-1.
pub fn describe_and_revoke<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-DESC-1";
    const TR: &str = "H7-REV-1";
    let rm = &env.rm;
    env.create(5)?;
    let o = owner(5);
    let t = tree(rm, o)?;
    let runs = [
        PinnedRun {
            first_pfn: 0x1000,
            pages: 4,
        },
        PinnedRun {
            first_pfn: 0x2000,
            pages: 1,
        },
    ];
    let bad = status::INVALID_ARGUMENT;
    env.ensure(
        rm.mem_describe(o, t.client, t.vas, &runs, ATTR) == Err(status::INVALID_OBJECT_HANDLE),
        T,
        "describe under a non-device parent",
    )?;
    env.ensure(
        rm.mem_describe(o, t.client, t.device, &[], ATTR) == Err(bad),
        T,
        "no runs",
    )?;
    env.ensure(describe(rm, o, &t, 1, 0) == Err(bad), T, "empty run")?;
    let huge = [
        PinnedRun {
            first_pfn: 0,
            pages: 1 << 19,
        },
        PinnedRun {
            first_pfn: 1 << 19,
            pages: (1 << 19) + 1,
        },
    ];
    env.ensure(
        rm.mem_describe(o, t.client, t.device, &huge, ATTR) == Err(bad),
        T,
        "over 2^20 pages",
    )?;
    let can_dma = env.can(Observable::DmaMappings);
    let can_map = env.can(Observable::GpuMappings);
    // free.
    let m = rm
        .mem_describe(o, t.client, t.device, &runs, ATTR)
        .or_fail(T, "describe")?;
    rm.map_va(o, &map(&t, m, 4096)).or_fail(T, "map_va")?;
    env.ensure(usage(rm, o)?.described_pages == 5, T, "described_pages")?;
    if can_dma {
        env.ensure(env.hooks.dma_mapped_pages(o) == 5, T, "DMA-mapped pages")?;
    }
    let seq = can_map.then(|| env.hooks.tlb_seq());
    rm.free(o, t.client, m).or_fail(T, "free")?;
    if let Some(s) = seq {
        env.ensure(
            env.hooks.gpu_mappings(t.client, m) == 0 && env.hooks.tlb_seq() > s,
            T,
            "free left a mapping or skipped the invalidate",
        )?;
    }
    if can_dma {
        env.ensure(
            env.hooks.dma_mapped_pages(o) == 0,
            T,
            "free left DMA mappings",
        )?;
    }
    // client_free.
    let t2 = tree(rm, o)?;
    let m = describe(rm, o, &t2, 0x3000, 3).or_fail(T, "describe 2")?;
    rm.map_va(o, &map(&t2, m, 4096)).or_fail(T, "map_va 2")?;
    rm.client_free(o, t2.client);
    if can_dma {
        env.ensure(
            env.hooks.dma_mapped_pages(o) == 0,
            T,
            "client_free left DMA mappings",
        )?;
    }
    if can_map {
        env.ensure(
            env.hooks.gpu_mappings(t2.client, m) == 0,
            T,
            "client_free left a mapping",
        )?;
    }
    // mem_revoke: mappings, DMA mappings and the object go; later uses fail; idempotent.
    let m = rm
        .mem_describe(o, t.client, t.device, &runs, ATTR)
        .or_fail(TR, "describe 3")?;
    let mv = map(&t, m, 4096);
    rm.map_va(o, &mv).or_fail(TR, "map_va 3")?;
    env.ensure(
        rm.mem_revoke(o, t.client, m, PREEMPT_MS) == DestroyOutcome::Clean,
        TR,
        "mem_revoke outcome",
    )?;
    if can_map {
        env.ensure(
            env.hooks.gpu_mappings(t.client, m) == 0,
            TR,
            "mem_revoke left a mapping",
        )?;
    }
    if can_dma {
        env.ensure(
            env.hooks.dma_mapped_pages(o) == 0,
            TR,
            "mem_revoke left DMA mappings",
        )?;
    }
    env.ensure(
        rm.map_va(o, &mv) == Err(status::INVALID_OBJECT_HANDLE),
        TR,
        "map_va after mem_revoke",
    )?;
    env.ensure(
        rm.mem_revoke(o, t.client, m, PREEMPT_MS) == DestroyOutcome::Clean
            && rm.free(o, t.client, m) == Err(status::INVALID_OBJECT_HANDLE),
        TR,
        "second revoke / free after revoke",
    )?;
    // mem_revoke of a non-describe object is a no-op.
    let v = vram(rm, o, &t, 64 << 10).or_fail(TR, "vram")?.handle;
    env.ensure(
        rm.mem_revoke(o, t.client, v, PREEMPT_MS) == DestroyOutcome::Clean,
        TR,
        "revoke of VRAM",
    )?;
    env.ensure(
        rm.map_va(o, &map(&t, v, 4096)).is_ok(),
        TR,
        "revoke of VRAM freed it",
    )?;
    // domain_destroy releases described pages too.
    describe(rm, o, &t, 0x4000, 2).or_fail(T, "describe 4")?;
    env.destroy(5, T)?;
    if can_dma {
        env.ensure(
            env.hooks.dma_mapped_pages(o) == 0,
            T,
            "destroy left DMA mappings",
        )?;
        env.ensure(
            env.hooks.described_frame_writes(o) == 0,
            T,
            "RM wrote described frames",
        )?;
    }
    Ok(())
}

/// A TSG with one channel on `page`, error notifier `notifier`.
fn unit<R: Testable + ?Sized>(
    env: &Env<'_, R>,
    o: OwnerTag,
    t: &Tree,
    page: u32,
    notifier: Handle,
    test: &'static str,
) -> Result<(Handle, Handle), Failure> {
    let g = tsg(&env.rm, o, t).or_fail(test, "tsg")?.handle;
    let c = channel(env, o, t, g, page, notifier).or_fail(test, "channel")?;
    Ok((g, c))
}

fn page(d: &DomainDesc, k: u32) -> Result<u32, Failure> {
    d.userd.first.checked_add(k).or_fail("setup", "page")
}

/// H7-EV-2/3, H7-FLT-1/3/5, H7-REC-1, H7-REV-2.
pub fn events_and_faults<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    let rm = &env.rm;
    let hk = env.hooks;
    let ra = env.create(0)?;
    let rb = env.create(1)?;
    let (a, b) = (owner(0), owner(1));
    let d = env.desc(0)?;
    let ta = tree(rm, a)?;
    let tb = tree(rm, b)?;
    // EV-3: A's event reaches A only, with its cookie and payload.
    const E3: &str = "H7-EV-3";
    env.ensure(
        rm.event_alloc(a, ta.client, ta.subdevice, 0x0001_0005, 1) == Err(status::INVALID_ARGUMENT),
        E3,
        "notify_index with bits 31:16 set",
    )?;
    let ev = rm
        .event_alloc(a, ta.client, ta.subdevice, 5, 0xc00c1e)
        .or_fail(E3, "event_alloc")?;
    env.ensure(hk.notify(ev, 42), E3, "inject")?;
    env.settle();
    env.ensure(
        ra.notifies() == 1
            && ra.last_cookie() == 0xc00c1e
            && ra.last_info32() == 42
            && rb.notifies() == 0,
        E3,
        "notification crossed owners or lost its payload",
    )?;
    // FLT-1: exactly one fault to A, coalesced until recovery; every field right.
    const F1: &str = "H7-FLT-1";
    let notifier = vram(rm, a, &ta, 64 << 10).or_fail(F1, "notifier")?.handle;
    let (g1, c1) = unit(env, a, &ta, page(&d, 0)?, notifier, F1)?;
    env.ensure(
        hk.channel_fault(c1, 31, 0xdead_0000, 1) && hk.channel_fault(c1, 31, 0xdead_1000, 1),
        F1,
        "inject",
    )?;
    env.settle();
    let want = ChannelFault {
        h_client: ta.client,
        h_channel: c1,
        h_tsg: g1,
        userd_page: page(&d, 0)?,
        rc_type: 31,
        engine_type: NV2080_ENGINE_TYPE_GRAPHICS,
        status: ra.last_fault().status,
        fault_va: 0xdead_0000,
        access: 1,
    };
    env.ensure(
        ra.faults() == 1 && rb.faults() == 0,
        F1,
        "fault count, coalescing or owner",
    )?;
    env.ensure(
        ra.last_fault() == want && want.status != status::OK,
        F1,
        "fault fields",
    )?;
    if env.can(Observable::UnitState) {
        env.ensure(
            hk.unit_state(ta.client, g1).is_some_and(|s| s.disabled),
            F1,
            "faulted unit not disabled",
        )?;
    }
    env.ensure(
        rm.tsg_schedule(a, ta.client, g1, &sched(true)) == Err(status::INVALID_STATE),
        F1,
        "faulted unit re-enabled",
    )?;
    // REC-1: write_notifier = false never writes; true writes a VRAM notifier exactly
    // once and a described one never; a failure is reported.
    const R1: &str = "H7-REC-1";
    let notes = env.can(Observable::NotifierWrites);
    rm.tsg_recover(a, ta.client, g1, false)
        .or_fail(R1, "recover")?;
    if notes {
        env.ensure(
            hk.notifier_writes(ta.client, c1) == 0,
            R1,
            "notifier written without write_notifier",
        )?;
    }
    if env.can(Observable::UnitState) {
        env.ensure(
            hk.unit_state(ta.client, g1).is_some_and(|s| s.disabled),
            R1,
            "recovered unit runs again",
        )?;
    }
    let (g2, c2) = unit(env, a, &ta, page(&d, 1)?, notifier, R1)?;
    hk.channel_fault(c2, 31, 0, 0);
    env.settle();
    rm.tsg_recover(a, ta.client, g2, true)
        .or_fail(R1, "recover 2")?;
    if notes {
        env.ensure(
            hk.notifier_writes(ta.client, c2) == 1,
            R1,
            "VRAM notifier not written exactly once",
        )?;
    }
    let sys = describe(rm, a, &ta, 0x3000, 1).or_fail(R1, "describe")?;
    let (g3, c3) = unit(env, a, &ta, page(&d, 2)?, sys, R1)?;
    hk.channel_fault(c3, 31, 0, 0);
    env.settle();
    rm.tsg_recover(a, ta.client, g3, true)
        .or_fail(R1, "recover 3")?;
    if notes {
        env.ensure(
            hk.notifier_writes(ta.client, c3) == 0,
            R1,
            "described notifier written",
        )?;
    }
    if env.can(Observable::DmaMappings) {
        env.ensure(
            hk.described_frame_writes(a) == 0,
            R1,
            "RM wrote into described memory",
        )?;
    }
    let (g4, _) = unit(env, a, &ta, page(&d, 3)?, 0, R1)?;
    hk.set_recover_fails(true);
    let failed = rm.tsg_recover(a, ta.client, g4, false).is_err();
    hk.set_recover_fails(false);
    env.ensure(failed, R1, "recovery failure not reported")?;
    // REV-2: a channel without an explicit TSG is a unit of its own.
    const V2: &str = "H7-REV-2";
    let solo = channel(env, a, &ta, ta.device, page(&d, 4)?, 0).or_fail(V2, "channel")?;
    rm.tsg_schedule(a, ta.client, solo, &sched(true))
        .or_fail(V2, "schedule")?;
    env.ensure(rm.tsg_owner(ta.client, solo) == Some(a), V2, "tsg_owner")?;
    rm.tsg_preempt(a, ta.client, solo, 10)
        .or_fail(V2, "preempt")?;
    hk.channel_fault(solo, 31, 0, 0);
    env.settle();
    env.ensure(
        ra.last_fault().h_tsg == solo && ra.last_fault().h_channel == solo,
        V2,
        "h_tsg of a channel without TSG",
    )?;
    rm.tsg_recover(a, ta.client, solo, false)
        .or_fail(V2, "recover")?;
    // FLT-3: unattributed fault -> gpu_fatal once to every live sink.
    const F3: &str = "H7-FLT-3";
    hk.inject_unattributed_fault();
    hk.inject_unattributed_fault();
    env.settle();
    env.ensure(
        ra.fatals() == 1 && rb.fatals() == 1 && ra.last_fatal() == FatalReason::Unattributed as u32,
        F3,
        "gpu_fatal not exactly once per sink",
    )?;
    // FLT-5: with records queued, HostRm calls (unmap_va included) never run the sink;
    // the records arrive at the next settle.
    const F5: &str = "H7-FLT-5";
    let (_, c5) = unit(env, a, &ta, page(&d, 5)?, 0, F5)?;
    let n0 = ra.notifies();
    hk.notify(ev, 7);
    hk.channel_fault(c5, 31, 0, 0);
    let _ = rm.unmap_va(a, ta.client, ta.vas, notifier, 0);
    let _ = rm.domain_usage(a);
    let _ = rm.tsg_preempt(a, ta.client, g1, 1);
    let _ = rm.caps();
    env.ensure(
        env.sink.reentered() == 0,
        F5,
        "sink called from inside HostRm",
    )?;
    env.settle();
    env.ensure(
        ra.notifies() == n0.saturating_add(1),
        F5,
        "queued notification lost",
    )?;
    // EV-2: nothing after destroy.
    const E2: &str = "H7-EV-2";
    let ev_b = rm
        .event_alloc(b, tb.client, tb.subdevice, 5, 7)
        .or_fail(E2, "event_alloc")?;
    hk.notify(ev_b, 1);
    env.destroy(1, E2)?;
    hk.notify(ev_b, 1);
    hk.inject_unattributed_fault();
    env.settle();
    env.ensure(
        rb.after_close() == 0,
        E2,
        "callback after domain_destroy returned",
    )?;
    env.ensure(
        env.sink.reentered() == 0,
        F5,
        "sink called from inside HostRm",
    )?;
    env.destroy(0, E2)
}

/// H7-SCHED-1/3 and the recovery contract.
pub fn scheduling<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T1: &str = "H7-SCHED-1";
    let rm = &env.rm;
    env.create(2)?;
    let o = owner(2);
    let d = env.desc(2)?;
    let t = tree(rm, o)?;
    let (g, _) = unit(env, o, &t, page(&d, 0)?, 0, T1)?;
    let s = TsgSched {
        enabled: true,
        timeslice_us: 2000,
        interleave: NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH,
        preempt: true,
    };
    rm.tsg_schedule(o, t.client, g, &s)
        .or_fail(T1, "schedule")?;
    let states = env.can(Observable::UnitState);
    if states {
        env.ensure(
            env.hooks
                .unit_state(t.client, g)
                .is_some_and(|x| x.sched == s && !x.disabled),
            T1,
            "fields",
        )?;
    }
    for ts in [TIMESLICE_MIN_US, TIMESLICE_MAX_US] {
        rm.tsg_schedule(
            o,
            t.client,
            g,
            &TsgSched {
                timeslice_us: ts,
                ..s
            },
        )
        .or_fail(T1, "timeslice at a bound")?;
    }
    rm.tsg_schedule(o, t.client, g, &s)
        .or_fail(T1, "schedule")?;
    for bad in [
        TsgSched {
            timeslice_us: TIMESLICE_MIN_US.saturating_sub(1),
            ..s
        },
        TsgSched {
            timeslice_us: TIMESLICE_MAX_US.saturating_add(1),
            ..s
        },
        TsgSched {
            interleave: NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH.saturating_add(1),
            ..s
        },
    ] {
        env.ensure(
            rm.tsg_schedule(o, t.client, g, &bad) == Err(status::INVALID_ARGUMENT),
            T1,
            "out-of-range decision",
        )?;
    }
    if states {
        env.ensure(
            env.hooks
                .unit_state(t.client, g)
                .is_some_and(|x| x.sched == s),
            T1,
            "refused decision changed the unit",
        )?;
    }
    env.ensure(rm.tsg_owner(t.client, g) == Some(o), T1, "tsg_owner")?;
    // SCHED-3.
    const T3: &str = "H7-SCHED-3";
    env.ensure(
        rm.tsg_preempt(o, t.client, g, PREEMPT_MAX_TIMEOUT_MS.saturating_add(1))
            == Err(status::INVALID_ARGUMENT),
        T3,
        "timeout bound",
    )?;
    rm.tsg_preempt(o, t.client, g, 10)
        .or_fail(T3, "preempt of a healthy unit")?;
    env.ensure(env.hooks.hang(g, true), T3, "hang")?;
    let t0 = env.now();
    env.ensure(
        rm.tsg_preempt(o, t.client, g, 10) == Err(status::TIMEOUT),
        T3,
        "hung unit preempt",
    )?;
    env.ensure(env.within(t0, 10), T3, "hung preempt over its bound")?;
    if states {
        env.ensure(
            env.hooks
                .unit_state(t.client, g)
                .is_some_and(|x| x.disabled),
            T3,
            "timed-out unit not disabled",
        )?;
    }
    env.ensure(
        rm.tsg_schedule(o, t.client, g, &s) == Err(status::INVALID_STATE),
        T3,
        "timed-out unit re-enabled",
    )?;
    rm.tsg_recover(o, t.client, g, false)
        .or_fail(T3, "recover")?;
    env.ensure(
        rm.tsg_schedule(o, t.client, g, &s) == Err(status::INVALID_STATE),
        T3,
        "recovered unit re-enabled",
    )?;
    // Destroy with a hung unit recovers it.
    let (g2, _) = unit(env, o, &t, page(&d, 1)?, 0, T3)?;
    env.hooks.hang(g2, true);
    env.destroy_expect(2, DestroyOutcome::RecoveredHung, T3)
}

/// H7-SCRUB-1.
pub fn scrub<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-SCRUB-1";
    let rm = &env.rm;
    let d = env.desc(1)?;
    let last = d.vram.end().checked_sub(1).or_fail(T, "range")?;
    let fb = env.can(Observable::FbContents);
    if fb {
        env.hooks.fb_write(d.vram.base, 0xa5);
        env.hooks.fb_write(last, 0x5a);
    }
    let t0 = env.now();
    rm.scrub(d.vram, 1000).or_fail(T, "scrub")?;
    env.ensure(env.within(t0, 1000), T, "scrub over its bound")?;
    if fb {
        env.ensure(
            env.hooks.fb_read(d.vram.base) == 0 && env.hooks.fb_read(last) == 0,
            T,
            "not zero after scrub",
        )?;
    }
    let a = env.arenas.vram;
    let g = 64 << 10;
    for (r, what) in [
        (
            FbRange {
                base: a.end(),
                len: g,
            },
            "range past the arena",
        ),
        (
            FbRange {
                base: a.end().saturating_sub(g),
                len: g.saturating_mul(2),
            },
            "range straddling the arena's end",
        ),
        (
            FbRange {
                base: a.base.saturating_sub(g),
                len: g.saturating_mul(2),
            },
            "range straddling the arena's start",
        ),
        (
            FbRange {
                base: a.base,
                len: 0,
            },
            "empty range",
        ),
    ] {
        env.ensure(rm.scrub(r, 1000) == Err(status::INVALID_LIMIT), T, what)?;
    }
    env.create(1)?;
    rm.scrub(d.vram, 1000)
        .or_fail(T, "scrub of a domain without clients")?;
    let t = tree(rm, owner(1))?;
    env.ensure(
        rm.scrub(d.vram, 1000) == Err(status::STATE_IN_USE),
        T,
        "scrub under live clients",
    )?;
    rm.client_free(owner(1), t.client);
    env.destroy(1, T)?;
    env.hooks.set_scrub_hangs(true);
    let t0 = env.now();
    let r = rm.scrub(d.vram, 10);
    env.hooks.set_scrub_hangs(false);
    env.ensure(
        r == Err(status::TIMEOUT),
        T,
        "copy-engine hang not reported",
    )?;
    env.ensure(env.within(t0, 10), T, "copy-engine hang not bounded")
}

/// H7-KILL-1 (last: the GPU stays lost).
pub fn dma_kill<R: Testable + ?Sized>(env: &Env<'_, R>) -> Check {
    const T: &str = "H7-KILL-1";
    const LOST: NvStatus = status::GPU_IS_LOST;
    let rm = &env.rm;
    let rec = env.create(2)?;
    let o = owner(2);
    let d = env.desc(2)?;
    let t = tree(rm, o)?;
    let (g, _) = unit(env, o, &t, page(&d, 0)?, 0, T)?;
    let mem = vram(rm, o, &t, 64 << 10).or_fail(T, "vram")?.handle;
    let va = rm.map_va(o, &map(&t, mem, 4096)).or_fail(T, "map_va")?;
    let sys = describe(rm, o, &t, 0x5000, 2).or_fail(T, "describe")?;
    rm.map_va(o, &map(&t, sys, 4096)).or_fail(T, "map_va 2")?;
    rm.dma_kill();
    rm.dma_kill();
    if env.can(Observable::BusMaster) {
        env.ensure(!env.hooks.bus_master(), T, "bus master still on")?;
    }
    env.ensure(rec.fatals() == 0, T, "gpu_fatal from inside dma_kill")?;
    env.settle();
    env.ensure(
        rec.fatals() == 1 && rec.last_fatal() == FatalReason::GpuLost as u32,
        T,
        "gpu_fatal(GpuLost) not delivered once",
    )?;
    env.settle();
    env.ensure(rec.fatals() == 1, T, "gpu_fatal(GpuLost) delivered twice")?;
    // Every method that needs the GPU answers GPU_IS_LOST, within 10 ms.
    let t0 = env.now();
    let s = sched(false);
    let w = Bar1Range {
        base: d.bar1.base,
        len: 0x1000,
    };
    env.ensure(
        rm.reserve_arenas(&ArenaRequest::default()) == Err(LOST)
            && rm.domain_create(&env.desc(3)?) == Err(LOST)
            && rm.client_alloc(o) == Err(LOST)
            && rm
                .alloc(
                    o,
                    t.client,
                    t.device,
                    NV20_SUBDEVICE_0,
                    &mut [0u8; nv2080_alloc::SIZE],
                    &ext(),
                )
                .err()
                == Some(LOST)
            && set_notification(rm, o, &t, 5) == Err(LOST)
            && describe(rm, o, &t, 0x6000, 1) == Err(LOST)
            && rm.event_alloc(o, t.client, t.subdevice, 5, 1) == Err(LOST)
            && rm.map_va(o, &map(&t, mem, 4096)) == Err(LOST)
            && rm.unmap_va(o, t.client, t.vas, mem, va) == Err(LOST)
            && rm.bar1_map(o, w, d.vram.base, CpuCache::WriteCombined) == Err(LOST)
            && rm.tsg_schedule(o, t.client, g, &s) == Err(LOST)
            && rm.tsg_preempt(o, t.client, g, 10) == Err(LOST)
            && rm.tsg_recover(o, t.client, g, false) == Err(LOST)
            && rm.scrub(env.desc(3)?.vram, 10) == Err(LOST),
        T,
        "a GPU-touching call after dma_kill",
    )?;
    env.ensure(env.within(t0, 10), T, "GPU_IS_LOST not within 10 ms")?;
    // The others keep doing host-side bookkeeping (H7-DESC-1: any call after dma_kill).
    env.ensure(
        rm.domain_usage(o).is_ok()
            && rm.userd_page(o, d.userd.first).is_ok()
            && rm.channel_progress(o, d.userd.first).is_ok()
            && rm.tsg_owner(t.client, g) == Some(o),
        T,
        "bookkeeping call failed after dma_kill",
    )?;
    rm.free(o, t.client, sys)
        .or_fail("H7-DESC-1", "free after dma_kill")?;
    if env.can(Observable::DmaMappings) {
        env.ensure(
            env.hooks.dma_mapped_pages(o) == 0,
            "H7-DESC-1",
            "free after dma_kill left DMA mappings",
        )?;
    }
    env.destroy(2, T)?;
    if env.can(Observable::BusMaster) {
        env.ensure(!env.hooks.bus_master(), T, "bus master came back")?;
    }
    Ok(())
}

/// A check over an [`Env`].
pub type CheckFn<R> = fn(&Env<'_, R>) -> Check;

/// Every check [`run_all`] runs before [`dma_kill`], in its order. Each check leaves no
/// domain behind, so they also pass in any other order.
pub fn checks<R: Testable + ?Sized>() -> [(&'static str, CheckFn<R>); 13] {
    [
        ("discovery", discovery::<R>),
        ("life", life::<R>),
        ("ownership", ownership::<R>),
        ("privilege", privilege::<R>),
        ("params", params::<R>),
        ("placement", placement::<R>),
        ("userd", userd::<R>),
        ("bar1", bar1::<R>),
        ("gpu_va", gpu_va::<R>),
        ("describe_and_revoke", describe_and_revoke::<R>),
        ("events_and_faults", events_and_faults::<R>),
        ("scheduling", scheduling::<R>),
        ("scrub", scrub::<R>),
    ]
}

/// Suite-wide assertions after the checks; the report.
pub fn finish<R: Testable + ?Sized>(env: &Env<'_, R>) -> Result<Report, Failure> {
    env.ensure(
        env.sink.reentered() == 0,
        "H7-FLT-5",
        "sink called from inside HostRm",
    )?;
    env.ensure(
        env.sink.stray() == 0,
        "H7-EV-3",
        "callback for an owner without a domain",
    )?;
    Ok(env.report())
}

/// The whole suite, [`dma_kill`] last (the GPU stays lost). `rm` must have been
/// attached with `sink`.
pub fn run_all<R: Testable + ?Sized>(rm: &R, sink: &RecorderSet) -> Result<Report, Failure> {
    let env = Env::new(rm, sink)?;
    for (_, check) in checks::<R>() {
        check(&env)?;
    }
    dma_kill(&env)?;
    finish(&env)
}
