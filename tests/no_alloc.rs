//! Gate: a reader's code path (lend, drop a loan, drop the reader) neither
//! allocates nor frees.

// Under `--cfg loom` the cell's atomics are loom's, which panic outside a
// `loom::model`.
#![cfg(not(loom))]

use assert_no_alloc::AllocDisabler;

#[global_allocator]
static A: AllocDisabler = AllocDisabler;

/// The whole reader side of the cell (lends through many registered
/// readers, dropping a loan of a value that has since been retired, and
/// dropping the readers themselves) neither allocates nor frees.
///
/// Registration is the control side and happens outside the gate. This is a
/// claim about the *code path*, which is deterministic and so can be pinned
/// by a gate: neither `Loan::drop` nor `Reader::drop` has a branch that runs
/// a destructor of a published value. The race-shaped half of the property
/// (a publisher reclaiming concurrently) is the loom model's job,
/// `tests/loom.rs`, not this test's.
#[test]
fn the_reader_side_neither_allocates_nor_frees() {
    use arc_lend::Publisher;
    use std::sync::Arc;

    let cell = Publisher::new(vec![1u32; 64]);
    // Readers across six blocks of the slot list, so lends through slots of
    // later blocks run too.
    let mut readers: Vec<_> = (0..40).map(|_| cell.reader()).collect();
    let mut sum = 0;
    let mut seqs = 0;
    assert_no_alloc::assert_no_alloc(|| {
        for reader in &mut readers {
            let loan = reader.lend();
            sum += loan[0];
            seqs += loan.seq();
        }
    });
    assert_eq!(sum, 40);
    assert_eq!(seqs, 0, "the first value is number 0");

    // Every reader parks a loan of the first value, which is then retired.
    // `publish` allocates the new value and may grow the retirement list;
    // that is the control side.
    let mut held: Vec<_> = readers.iter_mut().map(|r| r.lend()).collect();
    cell.publish(Arc::new(vec![2u32; 64]));
    assert_eq!(cell.retired_len(), 1);
    assert!(held.iter().all(|r| r[0] == 1));

    let mut fresh = cell.reader();
    let mut fresh_value = 0;
    let mut fresh_seq = 0;
    assert_no_alloc::assert_no_alloc(|| {
        // A fresh lend sees the new value, and dropping every loan of the
        // retired one, then every reader, frees nothing.
        let loan = fresh.lend();
        fresh_value = loan[0];
        fresh_seq = loan.seq();
        drop(loan);
        while let Some(loan) = held.pop() {
            drop(loan);
        }
    });
    assert_eq!(fresh_value, 2);
    assert_eq!(fresh_seq, 1, "one publish");
    // The emptied `Vec`'s buffer is the test's, not the cell's: freed here.
    drop(held);
    // A cached lend, on both paths: the full protocol, then the fast one.
    let mut cached = cell.reader();
    assert_no_alloc::assert_no_alloc(|| {
        let first = cached.lend_cached().len();
        let again = cached.lend_cached().len();
        assert_eq!(first, again);
    });
    drop(cached);
    assert_no_alloc::assert_no_alloc(|| {
        // Dropping a reader drops its share of the cell, which is not the
        // last (`cell` is), so this is one store and a decrement each.
        while let Some(reader) = readers.pop() {
            drop(reader);
        }
    });
    // The retired value is still in the list: only the publisher frees it.
    assert_eq!(cell.retired_len(), 1);
    assert_eq!(cell.reclaim(), 0);
}
