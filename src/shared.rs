//! The shared cell behind a [`Publisher`](crate::Publisher) and its
//! [`Reader`](crate::Reader)s: the current value, and the writer's state.

use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;

use crate::current::Current;
use crate::kept::Kept;
use crate::slots::Slots;
use crate::sync::{Mutex, MutexGuard, Ordering, fence};

/// State that only the writer's side touches, kept behind the cell's mutex.
/// Only the [`Publisher`](crate::Publisher) reaches it.
pub(crate) struct Control<T> {
    /// Swapped-out values that may still be on loan, oldest first, each with
    /// the sequence number it had while it was current.
    pub(crate) retired: Vec<(Arc<T>, u64)>,
    /// Sequence number of the current value, bumped by every publish.
    pub(crate) seq: u64,
    /// `seq` as of the last scan of the slots.
    pub(crate) scanned_at: u64,
    pub(crate) slots: Slots,
    /// Reused buffer for values about to be freed, so a publish rarely
    /// allocates one. Values are moved in under the lock and dropped after
    /// it.
    pub(crate) spare: Vec<Arc<T>>,
}

impl<T> Control<T> {
    /// Moves into `freeable` every retired value no reader can still be
    /// reading.
    ///
    /// Shared by `publish` and `reclaim`: a fence, one pass over the slots,
    /// and one over the retired list (`docs::design`, §4.5). `freeable` must
    /// have room for all of `retired`. Nothing here allocates or drops, so
    /// nothing can unwind with a value half-moved.
    pub(crate) fn scan(&mut self, freeable: &mut Vec<Arc<T>>) -> Kept {
        // The publisher half of the fence pair. Orders the swap (or, for a
        // reclaim, the last publish's swap) against every reader's claim; see
        // §5 of `docs::design`.
        fence(Ordering::SeqCst);

        let previous_scan = self.scanned_at;
        let floor = self.slots.read(previous_scan);
        self.scanned_at = self.seq;

        // One order-preserving pass over the retired list, so values are
        // freed oldest first. `extract_if` moves each one at most once;
        // `freeable` has room for the whole list. Whatever stays is counted
        // by why it stays.
        let slots = &self.slots;
        let mut kept = Kept::default();
        let unpinned = self.retired.extract_if(.., |(value, seq)| {
            if slots.is_announced(Arc::as_ptr(value).addr()) {
                kept.on_loan += 1;
                // Retired (by the publish that made `seq + 1`) no later than
                // the previous scan. A lend that claims after a scan's fence
                // loads a value no older than the one current at that scan,
                // so whichever loan announces this value now was already
                // claimed or announced at the previous scan: one loan, alive
                // across two scans.
                if *seq < previous_scan {
                    kept.on_loan_since_last_scan += 1;
                }
                false
            } else if *seq >= floor {
                kept.mid_lend += 1;
                false
            } else {
                true
            }
        });
        freeable.extend(unpinned.map(|(value, _)| value));
        kept
    }
}

/// The cell a [`Publisher`](crate::Publisher) and its readers share.
///
/// Crate-private: the publisher is the only handle to the writer's side, and
/// a [`Reader`](crate::Reader) reaches `current` and its own slot alone.
pub(crate) struct Shared<T> {
    /// Freed by hand in `drop`, before the retired values, so that a panic
    /// in its destructor does not run theirs during the unwind.
    pub(crate) current: ManuallyDrop<Current<T>>,
    /// Everything a reader never touches: old values, sequence numbers and
    /// the slot list. The mutex also serializes writers.
    pub(crate) control: Mutex<Control<T>>,
    /// Whether a [`Collector`](crate::Collector) holds this cell strongly.
    /// One may, at most: two would each see the other's handle and never
    /// free it. Only collectors touch it, on the writer's side, so it is a
    /// `std` atomic even under loom.
    pub(crate) adopted: std::sync::atomic::AtomicBool,
}

impl<T> Shared<T> {
    pub(crate) fn from_arc(value: Arc<T>) -> Self {
        Self {
            current: ManuallyDrop::new(Current::new(value)),
            control: Mutex::new(Control {
                // No capacity reserved: these are only ever touched on the
                // publisher side, where growing them is allowed.
                retired: Vec::new(),
                seq: 0,
                scanned_at: 0,
                slots: Slots::new(),
                spare: Vec::new(),
            }),
            adopted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Locks the writer's state, ignoring poisoning.
    ///
    /// A poisoned lock still guards consistent state: nothing that runs under
    /// it can panic between changing shared state and making it consistent
    /// again (the only allocations happen before the swap, and destructors
    /// run after the lock is released), so carrying on is correct.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Control<T>> {
        self.control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<T> Drop for Shared<T> {
    /// Frees the current value, then the retired ones oldest first, each on
    /// its own, as `Publisher::free` does: a field-by-field drop would run
    /// the rest while unwinding from one panic, and a second panic there
    /// aborts. The first panic is resumed once all are freed; what is left
    /// to drop after it (the slots, empty buffers) runs no `T::drop`.
    fn drop(&mut self) {
        let retired = std::mem::take(&mut self.lock().retired);
        let mut panicked = None;
        let current = AssertUnwindSafe(|| {
            // SAFETY: `current` is dropped here once, and nothing reads it
            // after: this is the cell's own drop, so no `Reader` or
            // `Publisher` is left to.
            unsafe { ManuallyDrop::drop(&mut self.current) }
        });
        if let Err(payload) = catch_unwind(current) {
            panicked.get_or_insert(payload);
        }
        for (value, _) in retired {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
                panicked.get_or_insert(payload);
            }
        }
        if let Some(payload) = panicked {
            resume_unwind(payload);
        }
    }
}
