//! The conformance suite against `FakeHostRm` (suite (a) of the RFC); negative tests
//! that switch on one fake contract violation and require the suite to fail; and the
//! threaded checks that need std: H7-REV-1 (revocation races) and H7-SINK-1 (destroy
//! while sinks fire).

extern crate std;

use super::conformance::{self, Env, RecorderSet};
use super::fake::{FakeHostRm, Mutation};
use super::*;
use crate::rmapi::status;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Barrier, Mutex, TryLockError};
use std::time::{Duration, Instant};

fn run(m: Mutation) -> Result<conformance::Report, conformance::Failure> {
    let sink = RecorderSet::new();
    let rm = FakeHostRm::new(&sink);
    rm.set_mutation(m);
    conformance::run_all(&rm, &sink)
}

#[test]
fn conformance_suite_passes_on_the_fake() {
    match run(Mutation::None) {
        Ok(r) => {
            std::println!("{r:?}");
            assert_eq!(r.skipped, 0, "the fake observes everything");
            assert!(r.checks > 200, "only {} assertions ran", r.checks);
        }
        Err(f) => panic!("{}: {}", f.test, f.what),
    }
}

/// Each mutation breaks one rule; the suite must fail on exactly that rule.
#[test]
fn suite_catches_each_fake_violation() {
    for (m, test) in [
        (Mutation::WriteDescribedNotifier, "H7-REC-1"),
        (Mutation::DeliverInsideCall, "H7-FLT-5"),
        (Mutation::IgnoreParamsSize, "H7-R10"),
        (Mutation::Bar1UnmapAnyOwner, "H7-OWN-2"),
        (Mutation::ImplicitOutsideDomain, "H7-PLACE-1"),
        (Mutation::AcceptRcErrorEvent, "H7-PRIV-5"),
    ] {
        match run(m) {
            Ok(_) => panic!("{m:?}: the suite passed"),
            Err(f) => assert_eq!(f.test, test, "{m:?} failed elsewhere: {}", f.what),
        }
    }
}

/// Every check leaves no domain behind, so they pass in any order.
#[test]
fn checks_pass_in_any_order() {
    let n = conformance::checks::<FakeHostRm<'_>>().len();
    // Forward, reverse, and every rotation of each.
    let mut orders = std::vec::Vec::new();
    for rot in 0..n {
        orders.push((0..n).map(|k| (k + rot) % n).collect::<std::vec::Vec<_>>());
        orders.push((0..n).rev().map(|k| (k + rot) % n).collect());
    }
    for order in orders {
        let sink = RecorderSet::new();
        let rm = FakeHostRm::new(&sink);
        let env = Env::new(&rm, &sink).unwrap();
        let all = conformance::checks::<FakeHostRm<'_>>();
        for &k in &order {
            let (name, check) = all[k];
            if let Err(f) = check(&env) {
                panic!("order {order:?}, {name}: {}: {}", f.test, f.what);
            }
        }
        conformance::finish(&env).unwrap();
        assert_eq!(rm.detach(), Ok(()), "every domain was destroyed");
        assert_eq!(rm.tagged_objects(), 0, "nothing tagged leaked (H7-LIFE-1)");
    }
}

#[test]
fn h7_life_1_detach_needs_no_domains() {
    let sink = RecorderSet::new();
    let rm = FakeHostRm::new(&sink);
    let env = Env::new(&rm, &sink).unwrap();
    env.create(0).unwrap();
    assert_eq!(rm.detach(), Err(status::STATE_IN_USE));
    env.destroy(0, "H7-LIFE-1").unwrap();
    assert_eq!(rm.detach(), Ok(()));
}

/// Iterations of the threaded checks (RFC: 10^5); `NV_RS_FUZZ_ITERS` overrides.
fn iters(default: u64) -> u64 {
    std::env::var("NV_RS_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// H7-REV-1: `mem_revoke` against concurrent `map_va` / `free` of the same object, from a
/// second thread. No mapping survives the revoke, no DMA mapping remains, and each revoke
/// stays within its bound (`preempt_timeout_ms` + `max_wait_ms`).
#[test]
fn h7_rev_1_revoke_races_map_and_free() {
    let sink = RecorderSet::new();
    let rm = FakeHostRm::new(&sink);
    let env = Env::new(&rm, &sink).unwrap();
    env.create(0).unwrap();
    let o = conformance::owner(0);
    let t = conformance::tree(&rm, o).unwrap();
    let n = iters(100_000);
    let preempt_ms = 100u32;
    let bound = Duration::from_millis(u64::from(preempt_ms + rm.caps().max_wait_ms));
    let attr = MemAttr {
        cpu_cache: CpuCache::Cached,
        gpu_read_only: false,
    };
    let start = Barrier::new(2);
    let done = Barrier::new(2);
    let current = core::sync::atomic::AtomicU32::new(0);
    let mut worst = Duration::ZERO;
    std::thread::scope(|s| {
        s.spawn(|| {
            for k in 0..n {
                start.wait();
                let m = current.load(Ordering::SeqCst);
                let map = MapVa {
                    h_client: t.client,
                    h_dma: t.vas,
                    h_memory: m,
                    length: 4096,
                    ..MapVa::default()
                };
                for _ in 0..3 {
                    let _ = rm.map_va(o, &map);
                }
                if k % 2 == 0 {
                    let _ = rm.free(o, t.client, m);
                }
                done.wait();
            }
        });
        for k in 0..n {
            let runs = [PinnedRun {
                first_pfn: 0x1000 + k,
                pages: 2,
            }];
            let m = rm.mem_describe(o, t.client, t.device, &runs, attr).unwrap();
            current.store(m, Ordering::SeqCst);
            start.wait();
            let t0 = Instant::now();
            assert_ne!(
                rm.mem_revoke(o, t.client, m, preempt_ms),
                DestroyOutcome::GpuFatal
            );
            worst = worst.max(t0.elapsed());
            done.wait();
            // Linearized: whatever the mapper did, nothing of the object is left.
            assert_eq!(rm.gpu_mappings(t.client, m), 0, "iteration {k}");
            assert_eq!(rm.dma_mapped_pages(o), 0, "iteration {k}");
        }
    });
    assert!(worst <= bound, "mem_revoke took {worst:?}, bound {bound:?}");
    env.destroy(0, "H7-REV-1").unwrap();
}

/// A sink that, like the adapter's, never blocks (R-LOCK-4): it only `try_lock`s the
/// slice mutex to record whether a callback ran while the mutex was held.
struct SliceSink<'a> {
    inner: &'a RecorderSet,
    slice: &'a Mutex<()>,
    while_held: AtomicU32,
}

impl SliceSink<'_> {
    fn probe(&self) {
        if let Err(TryLockError::WouldBlock) = self.slice.try_lock() {
            self.while_held.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl HostRmSink for SliceSink<'_> {
    fn notify(&self, owner: OwnerTag, n: &Notification) {
        self.probe();
        self.inner.notify(owner, n);
    }
    fn channel_fault(&self, owner: OwnerTag, f: &ChannelFault) {
        self.probe();
        self.inner.channel_fault(owner, f);
    }
    fn gpu_fatal(&self, owner: OwnerTag, reason: FatalReason) {
        self.probe();
        self.inner.gpu_fatal(owner, reason);
    }
}

/// H7-SINK-1: `domain_destroy` with the caller's slice mutex held while up to 10^4
/// notifications and faults per round are injected and delivered from another thread.
/// Each round first waits until a callback has run while the mutex is held, so the
/// overlap is real. No deadlock, and no callback after destroy returns.
#[test]
fn h7_sink_1_destroy_while_sinks_fire() {
    let rec = RecorderSet::new();
    let slice = Mutex::new(());
    let sink = SliceSink {
        inner: &rec,
        slice: &slice,
        while_held: AtomicU32::new(0),
    };
    let rm = FakeHostRm::new(&sink);
    let env = Env::new(&rm, &rec).unwrap();
    let per_round = iters(10_000).min(10_000);
    for round in 0..20u64 {
        let r = env.create(0).unwrap();
        let o = conformance::owner(0);
        let t = conformance::tree(&rm, o).unwrap();
        let ev = rm.event_alloc(o, t.client, t.subdevice, 5, round).unwrap();
        let stop = AtomicBool::new(false);
        let held_before = sink.while_held.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut n = 0u32;
                while !stop.load(Ordering::SeqCst) && u64::from(n) < per_round {
                    rm.notify(ev, n);
                    rm.inject_unattributed_fault();
                    rm.settle();
                    n += 1;
                }
            });
            let _held = slice.lock().unwrap();
            let t0 = Instant::now();
            while sink.while_held.load(Ordering::SeqCst) == held_before
                && t0.elapsed() < Duration::from_secs(5)
            {
                std::thread::yield_now();
            }
            assert!(
                sink.while_held.load(Ordering::SeqCst) > held_before,
                "round {round}: no callback ran while the slice mutex was held"
            );
            env.destroy(0, "H7-SINK-1").unwrap();
            stop.store(true, Ordering::SeqCst);
        });
        rm.settle();
        assert_eq!(
            r.after_close(),
            0,
            "round {round}: callback after domain_destroy returned"
        );
    }
    // `rec.reentered()` is not checked here: `Watched` counts calls of every thread, and
    // the firer settles while this thread is inside `domain_destroy` by design.
}
