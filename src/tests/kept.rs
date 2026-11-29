//! What `Kept` says about why old values stay, and what a `Collector` does
//! with quiet cells.

use super::*;
use crate::Collector;

fn counts(kept: crate::Kept) -> (usize, usize, usize) {
    (
        kept.on_loan(),
        kept.on_loan_since_last_scan(),
        kept.mid_lend(),
    )
}

#[test]
fn a_loan_alive_at_two_scans_is_counted_since_the_last_scan() {
    let cell = Publisher::new(0u32);
    let mut reader = cell.reader();
    let loan = reader.lend();
    cell.publish(1); // scan 1 sees the loan on value 0
    assert_eq!(counts(cell.reclaim_kept()), (1, 1, 0)); // scan 2 still does
    drop(loan);
    assert!(cell.reclaim_kept().is_empty());
}

#[test]
fn a_fresh_loan_per_publish_is_not_counted_since_the_last_scan() {
    let cell = Publisher::new(0u32);
    let mut reader = cell.reader();
    for i in 1..10 {
        let loan = reader.lend();
        cell.publish(i);
        drop(loan);
        let next = reader.lend(); // on the new value; the old one is now free
        assert!(cell.reclaim_kept().is_empty());
        drop(next);
    }
}

#[test]
fn a_reader_preempted_mid_lend_is_counted_mid_lend() {
    let cell = Publisher::new(0u32);
    let mut reader = cell.reader();
    cell.publish(1);
    claim_only(&mut reader);
    cell.publish(2);
    assert_eq!(counts(cell.reclaim_kept()), (0, 0, 1)); // 0 went at publish(1)
    finish(&reader);
    assert!(cell.reclaim_kept().is_empty());
}

#[test]
fn reclaim_counts_what_reclaim_kept_reports() {
    let cell = Publisher::new(0u32);
    let (mut a, mut b) = (cell.reader(), cell.reader());
    let held = a.lend();
    cell.publish(1);
    claim_only(&mut b);
    cell.publish(2);
    let kept = cell.reclaim_kept();
    assert_eq!(kept.total(), cell.retired_len());
    assert_eq!(cell.reclaim(), kept.total());
    drop(held);
    finish(&b);
    assert_eq!(cell.reclaim(), 0);
}

#[test]
fn the_collector_frees_a_quiet_cell_and_forgets_a_dead_one() {
    let mut collector = Collector::new();
    let cell = Publisher::new(0u32);
    assert!(collector.add(&cell));
    let mut reader = cell.reader();
    let loan = reader.lend();
    cell.publish(1);
    drop(loan);
    assert_eq!(cell.retired_len(), 1);
    assert!(collector.tick().is_empty());
    assert_eq!(cell.retired_len(), 0);
    drop((cell, reader));
    let _ = collector.tick();
    assert!(collector.is_empty());
}

#[test]
fn the_collector_adds_a_cell_once() {
    let mut collector = Collector::new();
    let cell = Publisher::new(0u32);
    assert!(collector.add(&cell));
    assert!(!collector.add(&cell));
    assert!(!collector.add(&cell.clone()), "a clone is the same cell");
    assert!(collector.add(&Publisher::new(0u32)));
    assert_eq!(collector.len(), 2);
}

#[test]
fn the_collector_keeps_reclaiming_after_the_last_publisher_drops() {
    let (sites, make) = sites();
    let mut collector = Collector::new();
    let cell = Publisher::from_arc(make(0));
    collector.add(&cell);
    let mut reader = cell.reader();
    let loan = reader.lend();
    cell.publish(make(1));
    drop(loan);
    drop(cell);
    assert!(collector.tick().is_empty());
    assert_eq!(freed(&sites), [0], "freed by the tick, not the reader");
    assert_eq!(collector.len(), 1, "the reader keeps the cell alive");
    drop(reader);
}

/// A cell whose old values panic when dropped neither stops the tick nor
/// keeps the cells after it from being reclaimed.
#[test]
fn a_panicking_cell_does_not_hold_up_the_others() {
    struct Bomb(bool);
    impl Drop for Bomb {
        fn drop(&mut self) {
            if self.0 {
                panic!("bomb");
            }
        }
    }

    let mut collector = Collector::new();
    let bombs = Publisher::new(Bomb(true));
    let quiet = Publisher::new(0u32);
    collector.add(&bombs); // ticked first
    collector.add(&quiet);

    // One old value waiting in each cell, kept by a loan that then drops.
    let (mut a, mut b) = (bombs.reader(), quiet.reader());
    let (la, lb) = (a.lend(), b.lend());
    bombs.publish(Bomb(false));
    quiet.publish(1);
    drop((la, lb));
    assert_eq!((bombs.retired_len(), quiet.retired_len()), (1, 1));

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.tick()));
    assert!(result.is_err(), "the bomb's panic reaches the caller");
    assert_eq!(
        bombs.retired_len(),
        0,
        "the bomb left the list before it ran"
    );
    assert_eq!(
        quiet.retired_len(),
        0,
        "the cell after it was still reclaimed"
    );
    assert_eq!(collector.len(), 2, "and neither cell was forgotten");
}
