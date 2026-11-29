//! [`Collector`]: reclaim for many cells on one tick, so a quiet cell is not
//! left holding old values because nobody called
//! [`reclaim`](crate::Publisher::reclaim) on it.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Weak};

use crate::kept::Kept;
use crate::publisher::Publisher;
use crate::shared::Shared;

/// One cell, with its type erased, as the collector holds it.
trait Entry: Send {
    /// Reclaims the cell, or returns `None` if every handle to it is gone.
    fn reclaim(&self) -> Option<Kept>;
}

/// A weak handle: the collector keeps no cell alive. While any
/// [`Publisher`] or [`Reader`](crate::Reader) of it lives, it is reclaimed.
struct Cell<T>(Weak<Shared<T>>);

impl<T: Send + Sync> Entry for Cell<T> {
    fn reclaim(&self) -> Option<Kept> {
        let cell = self.0.upgrade()?;
        // If this is the last handle, the cell is freed here, on the
        // collector's side.
        Some(Publisher { cell }.reclaim_kept())
    }
}

/// Reclaims a set of cells together, on a writer-side tick you already have:
/// a control loop, a UI frame, a timer.
///
/// With nothing new to publish, a cell frees old values only when something
/// reclaims it. A collector turns "remember to reclaim each cell" into one
/// [`tick`](Self::tick) for all of them.
///
/// - **It keeps no cell alive.** It holds each weakly. Once a cell's last
///   [`Publisher`] and [`Reader`](crate::Reader) drop, the next tick forgets
///   it. Until then, the dead cell's own allocation (not its values) stays.
/// - **It keeps reclaiming after the last publisher drops**, while readers
///   remain, so their old values are still freed by the tick. It cannot help
///   a reader that drops last: that reader frees the cell, as the
///   [`Publisher`] docs ("Dropping the cell") say.
/// - **Old values are freed by whichever thread ticks**, not necessarily the
///   one that publishes.
///
/// ```
/// use arc_lend::{Collector, Publisher};
///
/// let mut collector = Collector::new();
/// let gains = Publisher::new(vec![1.0f32; 4]);
/// let names = Publisher::new(String::from("a"));
/// collector.add(&gains);
/// collector.add(&names);
///
/// let mut reader = gains.reader();
/// let loan = reader.lend();
/// gains.publish(vec![0.5; 4]); // the loan keeps the old gains
/// drop(loan);
/// assert_eq!(gains.retired_len(), 1);
///
/// // On the writer's tick, with nothing new to publish:
/// assert!(collector.tick().is_empty()); // freed here
/// ```
#[derive(Default)]
pub struct Collector {
    /// Each cell, by the address of its shared block: a weak handle keeps
    /// that block allocated, so no other cell can take the address while the
    /// entry is here.
    cells: Vec<(usize, Box<dyn Entry>)>,
}

impl Collector {
    /// An empty collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `publisher`'s cell, and returns whether it was new. Adding a cell
    /// that is already here (through any of its publishers) does nothing.
    ///
    /// Looks through the cells it holds, and may allocate: call it on the
    /// writer's side, like [`Publisher::reader`].
    pub fn add<T: Send + Sync + 'static>(&mut self, publisher: &Publisher<T>) -> bool {
        let key = Arc::as_ptr(&publisher.cell).addr();
        if self.cells.iter().any(|&(k, _)| k == key) {
            return false;
        }
        self.cells
            .push((key, Box::new(Cell(Arc::downgrade(&publisher.cell)))));
        true
    }

    /// How many cells it holds, counting any that have died since the last
    /// tick.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether it holds no cells.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Reclaims every cell, and forgets those whose handles are all gone.
    ///
    /// Returns what is still kept, summed over the cells. Each cell costs a
    /// [`reclaim`](Publisher::reclaim): a lock and a length check when
    /// nothing is waiting.
    ///
    /// # Panics
    ///
    /// If an old value's destructor panics. Every cell is still reclaimed
    /// first, so a cell whose values always panic does not hold up the
    /// others; then the first panic reaches the caller. Any later ones are
    /// reported only by the panic hook, and the counts this tick would have
    /// returned are lost. What to do about it is yours to choose (see
    /// [`docs::guide`](crate::docs::guide), "A panicking destructor").
    pub fn tick(&mut self) -> Kept {
        let mut kept = Kept::default();
        let mut panicked = None;
        self.cells.retain(
            |(_, cell)| match catch_unwind(AssertUnwindSafe(|| cell.reclaim())) {
                Ok(Some(k)) => {
                    kept.add(k);
                    true
                }
                Ok(None) => false,
                Err(payload) => {
                    panicked.get_or_insert(payload);
                    true
                }
            },
        );
        if let Some(payload) = panicked {
            resume_unwind(payload);
        }
        kept
    }
}

impl std::fmt::Debug for Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collector")
            .field("cells", &self.cells.len())
            .finish()
    }
}
