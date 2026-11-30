//! [`Collector`]: reclaim for many cells on one tick, so a quiet cell is not
//! left holding old values because nobody called
//! [`reclaim`](crate::Publisher::reclaim) on it.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use crate::kept::Kept;
use crate::publisher::Publisher;
use crate::shared::Shared;

/// One cell, with its type erased, as the collector holds it.
trait Entry: Send {
    /// Reclaims the cell, or returns `None` if it is gone: every handle to
    /// it dropped, or (for an adopted cell) every handle but the collector's,
    /// in which case this frees it.
    fn reclaim(&mut self) -> Option<Kept>;
    /// Whether the collector holds the cell strongly.
    fn adopted(&self) -> bool;
}

/// A weak handle: the collector keeps no cell alive. While any
/// [`Publisher`] or [`Reader`](crate::Reader) of it lives, it is reclaimed.
struct Cell<T>(Weak<Shared<T>>);

impl<T: Send + Sync> Entry for Cell<T> {
    fn reclaim(&mut self) -> Option<Kept> {
        let cell = self.0.upgrade()?;
        // If this is the last handle, the cell is freed here, on the
        // collector's side.
        Some(Publisher { cell }.reclaim_kept())
    }

    fn adopted(&self) -> bool {
        false
    }
}

/// A strong handle: the collector keeps the cell alive, so it is the one
/// that frees it, once every other handle is gone. `None` once freed.
struct Adopted<T>(Option<Arc<Shared<T>>>);

impl<T: Send + Sync> Entry for Adopted<T> {
    fn reclaim(&mut self) -> Option<Kept> {
        let cell = self.0.as_ref()?;
        // Only ours is left, so the cell is freed here, on the ticking
        // thread. The count can only rise again through a weak handle
        // another collector `add`ed: if that one upgrades just as we check,
        // its tick may be the one that frees the cell. Either way a
        // collector does, never a reader: a `Publisher` or `Reader` comes
        // only from another, and none is left. Taken out first, so a
        // destructor that panics leaves the entry empty, to be forgotten on
        // the next tick.
        if Arc::strong_count(cell) == 1 {
            drop(self.0.take());
            return None;
        }
        Some(
            Publisher {
                cell: Arc::clone(cell),
            }
            .reclaim_kept(),
        )
    }

    fn adopted(&self) -> bool {
        true
    }
}

impl<T> Drop for Adopted<T> {
    /// Lets another collector adopt a cell this one lets go of while it is
    /// still in use.
    fn drop(&mut self) {
        if let Some(cell) = &self.0 {
            cell.adopted.store(false, Ordering::Release);
        }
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
/// - **[`adopt`](Self::adopt) instead of [`add`](Self::add)** and the
///   collector holds the cell strongly, so no reader can be the last handle:
///   the tick that finds only the collector's left frees the cell, on its
///   own thread. Readers may then drop in any order, as long as the
///   collector outlives them and keeps ticking.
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

    /// Adopts `publisher`'s cell: holds it strongly, and frees it on the
    /// first tick after every other handle (each [`Publisher`] and
    /// [`Reader`](crate::Reader)) has dropped. A cell already
    /// [`add`](Self::add)ed here is adopted in its place.
    ///
    /// So a reader dropped last never frees the cell, which is otherwise the
    /// one free that can land on a reading thread ([`Publisher`], "Dropping
    /// the cell"). That holds while the collector lives and ticks:
    ///
    /// - **A cell has one adopter at most.** Returns `false`, and changes
    ///   nothing, if this or another collector has adopted it already. (Two
    ///   strong holders would each see the other's handle, and neither would
    ///   ever free it.)
    /// - **Its other handles gone, the cell stays allocated**, with its
    ///   current value, until the next tick, and for as long as nothing
    ///   ticks.
    /// - **Drop the collector after the readers, on a thread that may
    ///   free.** Its drop frees every adopted cell it alone holds, there. A
    ///   cell still in use goes back to being freed by its last handle, and
    ///   may be adopted again.
    /// - **Another collector may [`add`](Self::add) the same cell.** Then
    ///   either collector's tick may be the one that frees it: still a
    ///   collector, never a reader.
    ///
    /// ```
    /// use arc_lend::{Collector, Publisher};
    ///
    /// let mut collector = Collector::new();
    /// let publisher = Publisher::new(vec![0u8; 1 << 16]);
    /// collector.adopt(&publisher);
    /// let reader = publisher.reader();
    ///
    /// drop(publisher);
    /// drop(reader); // the last handle but the collector's: frees nothing
    /// assert_eq!(collector.len(), 1);
    /// let _ = collector.tick(); // freed here
    /// assert!(collector.is_empty());
    /// ```
    pub fn adopt<T: Send + Sync + 'static>(&mut self, publisher: &Publisher<T>) -> bool {
        let key = Arc::as_ptr(&publisher.cell).addr();
        let at = self.cells.iter().position(|(k, _)| *k == key);
        if at.is_some_and(|i| self.cells[i].1.adopted()) {
            return false;
        }
        // One adopter per cell: the first to set the flag. A second would
        // keep the cell alive for good, each seeing the other's handle.
        if publisher.cell.adopted.swap(true, Ordering::AcqRel) {
            return false;
        }
        let adopted = Box::new(Adopted(Some(Arc::clone(&publisher.cell))));
        match at {
            Some(i) => self.cells[i].1 = adopted,
            None => self.cells.push((key, adopted)),
        }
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
        self.cells.retain_mut(|(_, cell)| {
            match catch_unwind(AssertUnwindSafe(|| cell.reclaim())) {
                Ok(Some(k)) => {
                    kept.add(k);
                    true
                }
                Ok(None) => false,
                Err(payload) => {
                    panicked.get_or_insert(payload);
                    true
                }
            }
        });
        if let Some(payload) = panicked {
            resume_unwind(payload);
        }
        kept
    }
}

impl Drop for Collector {
    /// Lets go of every cell, adopted ones included, each on its own: an
    /// adopted cell this is the last handle to is freed here, and a panic in
    /// one does not run the others' destructors during the unwind (which
    /// would abort on a second panic). The first panic is resumed after.
    fn drop(&mut self) {
        let mut panicked = None;
        for (_, cell) in self.cells.drain(..) {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(cell))) {
                panicked.get_or_insert(payload);
            }
        }
        if let Some(payload) = panicked {
            resume_unwind(payload);
        }
    }
}

impl std::fmt::Debug for Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collector")
            .field("cells", &self.cells.len())
            .finish()
    }
}
