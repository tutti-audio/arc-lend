//! `publish_if_seq` and `update`: publishing from the last value without losing
//! another publisher's.

use super::*;

#[test]
fn publish_if_publishes_on_the_number_it_read() {
    let cell = Publisher::new(1u32);
    let (value, seq) = cell.current_with_seq();
    assert_eq!(cell.publish_if_seq(seq, *value + 1), Ok(seq + 1));
    assert_eq!(*cell.current(), 2);
}

#[test]
fn publish_if_refuses_after_another_publish_and_changes_nothing() {
    let cell = Publisher::new(1u32);
    let mut reader = cell.reader();
    let seq = cell.seq();
    cell.publish(10);
    let refused = cell.publish_if_seq(seq, 2).expect_err("someone published");
    assert_eq!(*refused, 2, "the value comes back");
    assert_eq!((*cell.current(), cell.seq()), (10, seq + 1));
    assert_eq!(*reader.lend(), 10);
    assert_eq!(cell.retired_len(), 0);
}

#[test]
fn clones_that_update_lose_nothing() {
    const PUBLISHERS: u32 = 4;
    const EACH: u32 = 2_000;
    let cell = Publisher::new(0u32);
    let mut reader = cell.reader();
    std::thread::scope(|s| {
        for _ in 0..PUBLISHERS {
            let cell = cell.clone();
            s.spawn(move || {
                for _ in 0..EACH {
                    cell.update(|n| n + 1);
                }
            });
        }
    });
    assert_eq!(*reader.lend(), PUBLISHERS * EACH);
    assert_eq!(cell.seq(), u64::from(PUBLISHERS * EACH));
}

#[test]
fn a_panicking_update_publishes_nothing() {
    let cell = Publisher::new(1u32);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cell.update(|_| panic!("no"));
    }));
    assert!(result.is_err());
    assert_eq!((*cell.current(), cell.seq()), (1, 0));
    assert!(!cell.cell.control.is_poisoned(), "f ran outside the lock");
}

#[test]
fn update_may_read_the_cell_from_f() {
    let cell = Publisher::new(1u32);
    cell.update(|n| n + *cell.current() + u32::try_from(cell.seq()).unwrap());
    assert_eq!(*cell.current(), 2);
}

#[test]
fn update_lets_the_publish_free_the_value_it_was_built_from() {
    let (sites, make) = sites();
    let cell = Publisher::from_arc(make(0));
    cell.update(|old| DropSite {
        id: old.id + 1,
        sites: old.sites.clone(),
    });
    assert_eq!(freed(&sites), [0], "freed by the publish, not kept");
    assert_eq!(cell.retired_len(), 0);
}

/// A refused value comes back as the same `Arc`, so it can be tried again
/// without a new allocation.
#[test]
fn publish_if_seq_hands_back_the_same_arc() {
    let cell = Publisher::new(1u32);
    let seq = cell.seq();
    cell.publish(2);
    let value = Arc::new(3u32);
    let ptr = Arc::as_ptr(&value);
    let back = cell.publish_if_seq(seq, value).unwrap_err();
    assert_eq!(Arc::as_ptr(&back), ptr);
    assert_eq!(cell.publish_if_seq(cell.seq(), back), Ok(2));
}

/// A loan's number works as the token: publish only if nothing newer than
/// what that reader saw has been published.
#[test]
fn publish_if_seq_takes_a_loans_number() {
    let cell = Publisher::new(1u32);
    let mut reader = cell.reader();
    let seen = reader.lend().seq();
    assert_eq!(cell.publish_if_seq(seen, 2), Ok(1));
    assert!(cell.publish_if_seq(seen, 3).is_err());
    assert!(
        cell.publish_if_seq(u64::MAX, 4).is_err(),
        "a number not reached yet"
    );
    assert_eq!(*cell.current(), 2);
}
