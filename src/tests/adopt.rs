//! `Collector::adopt`: the collector, not a reader, frees a cell whose other
//! handles are gone.

use super::*;
use crate::Collector;

#[test]
fn a_reader_dropped_last_does_not_free_an_adopted_cell() {
    let (sites, make) = sites();
    let mut collector = Collector::new();
    let cell = Publisher::from_arc(make(0));
    assert!(collector.adopt(&cell));
    let mut reader = cell.reader();
    let held = reader.lend();
    cell.publish(make(1)); // 0 is retired, kept by the loan
    drop(held);
    drop(cell);

    // The reader drops last, on its own thread.
    let reader_thread = std::thread::spawn(move || {
        drop(reader);
        std::thread::current().id()
    })
    .join()
    .unwrap();
    assert!(freed(&sites).is_empty(), "the reader freed nothing");

    let _ = collector.tick();
    assert!(collector.is_empty());
    let sites = sites.lock().unwrap();
    assert_eq!(
        sites.len(),
        2,
        "current and retired, both freed by the tick"
    );
    assert!(sites.iter().all(|&(_, t)| t == std::thread::current().id()));
    assert!(sites.iter().all(|&(_, t)| t != reader_thread));
}

#[test]
fn an_adopted_cell_is_still_reclaimed_while_in_use() {
    let mut collector = Collector::new();
    let cell = Publisher::new(0u32);
    collector.adopt(&cell);
    let mut reader = cell.reader();
    let held = reader.lend();
    cell.publish(1);
    drop(held);
    assert_eq!(cell.retired_len(), 1);
    assert!(collector.tick().is_empty());
    assert_eq!(cell.retired_len(), 0);
    assert_eq!(collector.len(), 1, "still in use: kept");
}

#[test]
fn adopting_upgrades_an_added_cell_once() {
    let mut collector = Collector::new();
    let cell = Publisher::new(0u32);
    assert!(collector.add(&cell));
    assert!(collector.adopt(&cell), "added, not adopted yet");
    assert!(!collector.adopt(&cell.clone()));
    assert!(!collector.add(&cell), "add does not downgrade it");
    assert_eq!(collector.len(), 1);
    drop(cell);
    let _ = collector.tick();
    assert!(collector.is_empty(), "it was held strongly, and freed");
}

#[test]
fn dropping_the_collector_frees_an_adopted_cell_it_alone_holds() {
    let (sites, make) = sites();
    let mut collector = Collector::new();
    let cell = Publisher::from_arc(make(0));
    collector.adopt(&cell);
    drop(cell);
    assert!(freed(&sites).is_empty());
    drop(collector);
    assert_eq!(freed(&sites), [0]);
}

#[test]
fn dropping_the_collector_hands_a_cell_in_use_back_to_its_handles() {
    let (sites, make) = sites();
    let mut collector = Collector::new();
    let cell = Publisher::from_arc(make(0));
    collector.adopt(&cell);
    let reader = cell.reader();
    drop(collector);
    drop(cell);
    assert!(freed(&sites).is_empty());
    drop(reader); // the last handle again, as without a collector
    assert_eq!(freed(&sites), [0]);
}

#[test]
fn an_adopted_cell_whose_value_panics_is_forgotten_after_the_panic() {
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("bomb");
        }
    }
    let mut collector = Collector::new();
    let bombs = Publisher::new(Bomb);
    let quiet = Publisher::new(0u32);
    collector.adopt(&bombs);
    collector.adopt(&quiet);
    drop(bombs);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.tick()));
    assert!(result.is_err());
    assert_eq!(collector.len(), 2, "the panicking entry is kept, empty");
    let _ = collector.tick();
    assert_eq!(collector.len(), 1, "and forgotten on the next tick");
    drop(quiet);
}

/// One adopter per cell: a second collector's `adopt` is refused, since two
/// strong holders would each see the other and neither would free the cell.
#[test]
fn a_second_collector_cannot_adopt_the_same_cell() {
    let (sites, make) = sites();
    let mut first = Collector::new();
    let mut second = Collector::new();
    let cell = Publisher::from_arc(make(0));
    assert!(first.adopt(&cell));
    assert!(!second.adopt(&cell), "refused");
    assert!(second.is_empty(), "and nothing added");
    drop(cell);
    let _ = second.tick();
    let _ = first.tick();
    assert_eq!(freed(&sites), [0], "the one adopter freed it");
}

/// A collector that lets go of a cell still in use hands the adoption back,
/// so another collector may take it.
#[test]
fn a_cell_let_go_while_in_use_can_be_adopted_again() {
    let mut first = Collector::new();
    let cell = Publisher::new(0u32);
    assert!(first.adopt(&cell));
    drop(first);
    let mut second = Collector::new();
    assert!(second.adopt(&cell));
    drop(cell);
    let _ = second.tick();
    assert!(second.is_empty());
}

/// A collector that `add`s a cell another one adopted: whichever ticks
/// last-but-one may free it, but never the reader that dropped last.
#[test]
fn an_adder_and_an_adopter_never_leave_the_free_to_a_reader() {
    for _ in 0..200 {
        let (sites, make) = sites();
        let mut adder = Collector::new();
        let mut adopter = Collector::new();
        let cell = Publisher::from_arc(make(0));
        adder.add(&cell);
        adopter.adopt(&cell);
        let reader = cell.reader();
        let stop = Arc::new(StdAtomicBool::new(false));
        let ticking = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(StdOrdering::Relaxed) {
                    let _ = adder.tick();
                }
                drop(adder);
            })
        };
        let reading = std::thread::spawn(move || {
            drop(reader);
            std::thread::current().id()
        });
        drop(cell);
        while !adopter.is_empty() {
            let _ = adopter.tick();
        }
        stop.store(true, StdOrdering::Relaxed);
        ticking.join().unwrap();
        let reader_id = reading.join().unwrap();
        let sites = sites.lock().unwrap();
        assert_eq!(sites.len(), 1);
        assert_ne!(sites[0].1, reader_id, "a reader freed it");
    }
}
