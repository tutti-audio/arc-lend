//! `Reader::lend_cached` and `Reader::release`: the cached fast path never
//! reads a freed value, and what an idle cached reader keeps.

use super::*;
use crate::Collector;

/// Cached readers on threads against a fast publisher: no freed value is ever
/// read, no reader thread frees, and every value is dropped exactly once.
#[test]
#[cfg_attr(miri, ignore = "threaded stress test; miri runs the small one below")]
fn cached_readers_against_a_fast_publisher() {
    cached_readers_against_a_publisher(20_000);
}

/// The same, small enough for miri, whose weak-memory emulation checks the
/// cached fast path beside the loom models.
#[test]
fn cached_readers_against_a_publisher_small() {
    cached_readers_against_a_publisher(40);
}

fn cached_readers_against_a_publisher(publishes: usize) {
    const POISON: usize = usize::MAX;
    struct Gen {
        v: Vec<usize>,
        sites: Sites,
    }
    impl Drop for Gen {
        fn drop(&mut self) {
            let g = self.v[0];
            self.v.iter_mut().for_each(|x| *x = POISON);
            self.sites
                .lock()
                .unwrap()
                .push((g, std::thread::current().id()));
        }
    }
    let sites: Sites = Arc::default();
    let make = |g| Gen {
        v: vec![g; 16],
        sites: sites.clone(),
    };
    let cell = Publisher::new(make(0));
    let done = Arc::new(StdAtomicBool::new(false));
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let done = done.clone();
            let mut reader = cell.reader();
            std::thread::spawn(move || {
                let (mut last, mut n, mut fast) = (0, 0usize, 0usize);
                while !done.load(StdOrdering::Relaxed) || n == 0 {
                    let r = if i % 2 == 0 {
                        reader.lend_cached()
                    } else {
                        reader.lend()
                    };
                    let g = r.v[0];
                    assert_ne!(g, POISON, "read a freed value");
                    assert!(r.v.iter().all(|&x| x == g), "torn");
                    assert!(g >= last, "back in time");
                    assert!(r.seq() <= g as u64, "seq newer than value");
                    if g == last {
                        fast += 1;
                    }
                    last = g;
                    n += 1;
                    // Alternate: sometimes mix a plain lend into a cached reader.
                    if i == 0 && n % 7 == 0 {
                        drop(r);
                        let p = reader.lend();
                        assert_ne!(p.v[0], POISON);
                    }
                }
                drop(reader);
                (std::thread::current().id(), n, fast)
            })
        })
        .collect();
    for g in 1..=publishes {
        cell.publish(Arc::new(make(g)));
        if g % 50 == 0 {
            std::thread::yield_now();
        }
    }
    done.store(true, StdOrdering::Relaxed);
    let res: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    eprintln!("(thread, lends, repeat-value lends): {res:?}");
    drop(cell);
    let sites = sites.lock().unwrap();
    let mut ids: Vec<_> = sites.iter().map(|&(g, _)| g).collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..=publishes).collect::<Vec<_>>());
    assert!(sites.iter().all(|(_, t)| !res.iter().any(|r| r.0 == *t)));
}

/// An idle cached reader is counted by `Kept` as a loan, for good.
#[test]
fn an_idle_cached_reader_looks_like_a_stuck_loan() {
    let cell = Publisher::new(0u32);
    let mut reader = cell.reader();
    assert_eq!(*reader.lend_cached(), 0); // loan already dropped
    cell.publish(1);
    for _ in 0..3 {
        let k = cell.reclaim_kept();
        assert_eq!((k.on_loan(), k.on_loan_since_last_scan()), (1, 1));
        assert_eq!(cell.retired_len(), 1);
    }
    // A Collector cannot free it either.
    let mut c = Collector::new();
    c.add(&cell);
    let _ = c.tick();
    assert_eq!(cell.retired_len(), 1);
    drop(reader);
    assert!(cell.reclaim_kept().is_empty());
}

/// `release` lets an idle cached reader stop announcing, without dropping
/// it: the writer frees the value, `Kept` stops counting it, and the next
/// cached lend takes the full path.
#[test]
fn release_unpins_an_idle_cached_reader() {
    let (sites, make) = sites();
    let cell = Publisher::from_arc(make(0));
    let mut reader = cell.reader();
    assert_eq!(reader.lend_cached().id, 0);
    cell.publish(make(1));
    assert_eq!(cell.reclaim_kept().on_loan(), 1);
    reader.release();
    assert!(cell.reclaim_kept().is_empty());
    assert_eq!(freed(&sites), [0]);
    assert_eq!(reader.lend_cached().id, 1);
    reader.release();
    reader.release(); // twice is fine
    drop(reader.lend()); // and after a plain lend, a no-op
    reader.release();
    assert_eq!(cell.reclaim(), 0);
}

/// An Arc published again while a cached reader announces it: the fast path
/// matches the address, which is alive.
#[test]
fn cached_on_a_republished_arc() {
    let (sites, make) = sites();
    let a = make(0);
    let cell = Publisher::from_arc(a.clone());
    let mut reader = cell.reader();
    assert_eq!(reader.lend_cached().id, 0);
    cell.publish(make(1));
    cell.publish(a.clone());
    drop(a);
    assert_eq!(reader.lend_cached().id, 0);
    assert_eq!(reader.lend_cached().seq(), 2);
    cell.publish(make(2));
    assert_eq!(reader.lend_cached().id, 2);
    drop(reader);
    assert_eq!(cell.reclaim(), 0);
    drop(cell);
    assert_eq!(freed(&sites).len(), 3);
}

/// Slot re-registration after a cached reader drops starts clean, and a new
/// cached reader on the reused slot takes the full path first.
#[test]
fn cached_slot_reuse() {
    let (sites, make) = sites();
    let cell = Publisher::from_arc(make(0));
    for i in 1..20 {
        let mut r = cell.reader();
        assert_eq!(r.lend_cached().id, i - 1);
        cell.publish(make(i));
        drop(r);
        assert_eq!(cell.reclaim(), 0);
    }
    assert_eq!(cell.slot_count(), 1);
    assert_eq!(freed(&sites).len(), 19);
}
