//! [`Reader`] and [`Loan`]: everything that runs on a reader's thread.
//! A lend and its loan never free, allocate or wait. A reader's drop frees
//! the cell only if it is the last handle to it, which it never is when a
//! [`Collector`](crate::Collector) has adopted the cell.

use std::cell::Cell;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering as StdOrdering;

use crate::shared::Shared;
use crate::slots::{FREE, Slot, Word};
use crate::sync::{Ordering, fence};

/// One thread's registration to read a [`Publisher`](crate::Publisher)'s value.
///
/// Made by [`Publisher::reader`](crate::Publisher::reader) on the writer's side, then moved to the
/// thread that reads. Borrow the value with [`lend`](Self::lend), once per
/// iteration, or with [`lend_cached`](Self::lend_cached) for a value that
/// rarely changes. Lending (and [`release`](Self::release)) is all a reader
/// can do: it holds no [`Publisher`](crate::Publisher), and has no way to
/// reach one.
///
/// - **`Send`, not `Sync`.** It lends through `&mut self`, so it has at most
///   one live [`Loan`]. Code that reads one cell at two levels of nesting
///   needs one reader per level.
/// - **Not `Clone`.** Registering is a writer-side act (it locks and may
///   allocate), so another reader comes from [`Publisher::reader`](crate::Publisher::reader).
/// - **Dropping it** gives its slot back for reuse, and drops its share of
///   the cell (see [`Publisher`](crate::Publisher), "Dropping the cell").
///
/// It is not `Clone`, and has no way to reach its cell:
///
/// ```compile_fail
/// fn cloned<X: Clone>(_: &X) {}
/// let publisher = arc_lend::Publisher::new(1u32);
/// cloned(&publisher.reader()); // `Reader` is not `Clone`
/// ```
///
/// ```compile_fail
/// let publisher = arc_lend::Publisher::new(1u32);
/// let reader = publisher.reader();
/// reader.cell().publish(2); // there is no `Reader::cell`
/// ```
///
/// It is `!Sync`:
///
/// ```compile_fail
/// fn shared<X: Sync>(_: &X) {}
/// let publisher = arc_lend::Publisher::new(1u32);
/// shared(&publisher.reader()); // `Reader` is not `Sync`
/// ```
#[must_use = "a reader dropped at once frees the slot it registered; keep it to lend"]
pub struct Reader<T> {
    /// Keeps the cell, and so this reader's slot, alive.
    cell: Arc<Shared<T>>,
    /// This reader's slot, in a block the cell owns. Blocks never move and are
    /// freed only with the cell, which `cell` keeps alive.
    slot: NonNull<Slot>,
    /// `Cell<()>` is `Send` and not `Sync`, and so (with the `Send` impl
    /// below) is the reader. `NonNull` alone would make it `!Sync` too; this
    /// says so on purpose rather than by accident of representation.
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: a `Reader` is an `Arc<Shared<T>>` (which is `Send` exactly when
// `T: Send + Sync`) and a pointer to a slot inside that cell: atomics owned
// by this reader, two of them read by the publisher. Moving the reader
// to another thread moves that ownership with it; nothing in the slot is tied
// to the thread that registered it. It stays `!Sync` (see `_not_sync`).
unsafe impl<T: Send + Sync> Send for Reader<T> {}

impl<T> Reader<T> {
    /// Creates a reader of `cell` on `slot`, which
    /// [`Slots::register`](crate::slots::Slots) just handed out.
    pub(crate) fn new(cell: Arc<Shared<T>>, slot: NonNull<Slot>) -> Self {
        Self {
            cell,
            slot,
            _not_sync: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn slot(&self) -> &Slot {
        // SAFETY: the slot is in a block owned by `self.cell`'s control block,
        // which never moves or frees a block before the cell drops, and
        // `self.cell` keeps the cell alive.
        unsafe { self.slot.as_ref() }
    }

    /// Returns the claim word for this reader's next lend.
    ///
    /// Generations wrap; a wrapped one that matches the claim the writer last
    /// saw only makes it keep more (`docs::design`, §5.1).
    #[inline]
    pub(crate) fn next_claim(&mut self) -> usize {
        // On the slot's line, not in `self`: readers kept side by side (a
        // `Vec<Reader>`) would otherwise share a line that every lend writes.
        let generation = &self.slot().generation;
        let next = generation.load(StdOrdering::Relaxed).wrapping_add(1);
        generation.store(next, StdOrdering::Relaxed);
        Word::claim(next)
    }

    /// Borrows the current value until the returned [`Loan`] drops.
    ///
    /// Wait-free, allocation-free and free-free, whatever the writer is
    /// doing, so it is safe on a thread with a deadline.
    ///
    /// Hold the loan for one iteration of your loop. A loan kept longer keeps
    /// its value alive until the next publish or reclaim after it drops. For
    /// a value that rarely changes, [`lend_cached`](Self::lend_cached) is
    /// cheaper, at the price of keeping the value announced between lends.
    ///
    /// A reader has one live loan at a time; a second lend while the first
    /// loan is alive does not compile:
    ///
    /// ```compile_fail
    /// let publisher = arc_lend::Publisher::new(1u32);
    /// let mut reader = publisher.reader();
    /// let a = reader.lend();
    /// let b = reader.lend(); // a second reader is needed for this
    /// assert_eq!(*a + *b, 2);
    /// ```
    ///
    /// A loan dropped at once reads nothing, and does not compile under
    /// `deny(unused_must_use)`:
    ///
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// let publisher = arc_lend::Publisher::new(1u32);
    /// let mut reader = publisher.reader();
    /// reader.lend(); // claimed, announced and released, and never read
    /// ```
    #[inline]
    #[must_use = "a loan dropped at once reads nothing; bind it for the iteration"]
    pub fn lend(&mut self) -> Loan<'_, T> {
        let (value, seq) = self.acquire();
        Loan {
            slot: self.slot(),
            value,
            seq,
            release: true,
            _not_send: PhantomData,
        }
    }

    /// Borrows the current value like [`lend`](Self::lend), but leaves it
    /// announced when the loan drops, so the next `lend_cached` that finds
    /// the value unchanged skips the claim and the fence: one load of the
    /// publish number and one of the pointer, against the claim, fence and
    /// stores of a lend. Wait-free, allocation-free and free-free, like
    /// `lend`; when the value has changed, it is a `lend`.
    ///
    /// The price is what a cache costs: the value stays announced after the
    /// loan drops, so the writer cannot free it, and an idle reader pins one
    /// old value until it next lends (either way) or
    /// [`release`](Self::release)s, or drops. A pinned value counts as on
    /// loan in [`Kept`](crate::Kept), as a loan held all along would. Use it
    /// for a value that rarely changes and is read often.
    ///
    /// ```
    /// use arc_lend::Publisher;
    ///
    /// let publisher = Publisher::new(1u32);
    /// let mut reader = publisher.reader();
    /// assert_eq!(*reader.lend_cached(), 1); // the full protocol, once
    /// assert_eq!(*reader.lend_cached(), 1); // unchanged: two loads
    /// publisher.publish(2);
    /// assert_eq!(publisher.retired_len(), 1); // 1 is still announced
    /// assert_eq!(*reader.lend_cached(), 2); // changed: the full protocol
    /// assert_eq!(publisher.reclaim(), 0);
    /// ```
    #[inline]
    #[must_use = "a loan dropped at once reads nothing; bind it for the iteration"]
    pub fn lend_cached(&mut self) -> Loan<'_, T> {
        // The publish number before the pointer, as in `acquire`, so the
        // number is the value's or an earlier one (`docs::design`, §5.2).
        let seq = self.cell.current.load_seq();
        let value = self.cell.current.load();
        // Only this reader writes its slot, so `Relaxed` reads its own last
        // store. If that store announced `value`, the slot has announced it
        // ever since the lend that loaded it (the full protocol), and a scan
        // frees nothing announced: it is alive, and it is current. Nothing
        // new is loaded through the slot, so no claim is needed. An address
        // cannot be reused while announced, so equal means the same value.
        if self.slot().word.load(Ordering::Relaxed) == Word::announcement(value) {
            return Loan {
                slot: self.slot(),
                value,
                seq,
                release: false,
                _not_send: PhantomData,
            };
        }
        let (value, seq) = self.acquire();
        Loan {
            slot: self.slot(),
            value,
            seq,
            release: false,
            _not_send: PhantomData,
        }
    }

    /// The lend protocol: claim, fence, load, announce. Returns the value
    /// loaded and the publish number loaded before it; the slot announces
    /// the value on return.
    #[inline]
    fn acquire(&mut self) -> (NonNull<T>, u64) {
        let claim = self.next_claim();
        let slot = self.slot();

        // Claim. `Release`: if a publisher reads this claim, everything this
        // reader did through its previous loan happens before that read, and
        // so before anything the publisher then frees (`docs::design`, §5,
        // case (b)).
        slot.word.store(claim, Ordering::Release);

        // The reader half of the fence pair. Without it, the load below may be
        // satisfied before the claim is visible, and a publisher can scan an
        // apparently free slot, free the value, and hand this reader a
        // dangling pointer.
        fence(Ordering::SeqCst);

        // The publish number, before the value, so the value is the one it
        // names or a later one (`docs::design`, §5.2). After the fence, so the
        // claim/announce protocol above is untouched: this load takes no part
        // in it.
        let seq = self.cell.current.load_seq();

        // `Acquire`, pairing with the publisher's `Release` swap.
        let value = self.cell.current.load();

        // Announce. `Relaxed`: the publisher only compares the address, and
        // the fence above already orders this reader's earlier accesses before
        // any scan that reads this store.
        slot.word
            .store(Word::announcement(value), Ordering::Relaxed);

        (value, seq)
    }
}

impl<T> Reader<T> {
    /// Stops announcing the value the last [`lend_cached`](Self::lend_cached)
    /// left announced, so the writer can free it once it is replaced: for a
    /// reader about to go idle. One store; a no-op after a plain
    /// [`lend`](Self::lend), whose loan already did it.
    ///
    /// ```
    /// use arc_lend::Publisher;
    ///
    /// let publisher = Publisher::new(1u32);
    /// let mut reader = publisher.reader();
    /// let _ = *reader.lend_cached();
    /// publisher.publish(2);
    /// assert_eq!(publisher.reclaim(), 1); // 1 is still announced
    /// reader.release();
    /// assert_eq!(publisher.reclaim(), 0);
    /// ```
    #[inline]
    pub fn release(&mut self) {
        // `&mut self`: no loan is alive. `Release`, as a loan's drop: reads
        // through the cached loans happen before a scan that sees it free.
        self.slot().word.store(FREE, Ordering::Release);
    }
}

impl<T> Drop for Reader<T> {
    fn drop(&mut self) {
        // No loan is alive (each borrows the reader mutably), so the slot
        // holds `FREE`, the announcement a cached lend left, or that of a
        // loan that was `mem::forget`ed. Clear it, so nothing stays pinned
        // until the slot is next registered: `Release`, so this reader's
        // reads through it happen before a scan that sees it free.
        self.slot().word.store(FREE, Ordering::Release);
        // `Release`: this reader's last store to the slot happens before the
        // registration that hands the slot on.
        self.slot().owned.store(false, Ordering::Release);
    }
}

impl<T> std::fmt::Debug for Reader<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

/// A borrow of a [`Publisher`](crate::Publisher)'s value, returned by [`Reader::lend`]
/// and [`Reader::lend_cached`].
///
/// Dereferences to the value. Dropping it marks the reader as done and does
/// nothing else, so it can never free the value; a loan from
/// [`Reader::lend_cached`] leaves the value announced instead, for the next
/// cached lend. There is deliberately no way to turn it into an owning
/// `Arc`.
///
/// It is not `Send`, and it borrows its reader mutably: it stays on the
/// thread that took it, cannot outlive its reader, and its reader cannot lend
/// again until it drops. Hold it for one iteration of the loop.
///
/// ```compile_fail
/// let publisher = arc_lend::Publisher::new(1u32);
/// let mut reader = publisher.reader();
/// let loan = reader.lend();
/// std::thread::scope(|s| {
///     s.spawn(move || *loan); // `Loan` is not `Send`
/// });
/// ```
#[must_use = "a loan dropped at once reads nothing; bind it for the iteration"]
pub struct Loan<'a, T> {
    /// Slot of the reader that lent, which announces `value`.
    slot: &'a Slot,
    /// Value the reader loaded, kept alive by the announcement rather than a
    /// refcount.
    value: NonNull<T>,
    /// The publish number loaded just before `value`.
    seq: u64,
    /// Whether dropping the loan clears the slot: false for a cached loan,
    /// whose announcement outlives it.
    release: bool,
    /// `*const ()` is neither `Send` nor `Sync`, which is what pins the loan
    /// to the thread that took it. (`NonNull` alone would do the same; this
    /// says so on purpose rather than by accident of representation.)
    _not_send: PhantomData<*const ()>,
}

impl<T> Loan<'_, T> {
    /// Returns the publish number this loan reports: that of the lent value,
    /// or of an earlier one.
    ///
    /// The value given to [`Publisher::new`](crate::Publisher::new) or
    /// [`Publisher::from_arc`](crate::Publisher::from_arc) is number 0, and
    /// each [`publish`](crate::Publisher::publish) makes the next number: 1,
    /// 2, and so on. The number is read with the value, wait-free, and costs
    /// one more load per lend. It is a *sequence number*, a count of publishes
    /// of the cell: unlike the slot generation a reader keeps for its own
    /// lends, it is the same for every reader.
    ///
    /// # What it promises
    ///
    /// The number is that of the lent value or of an earlier one, never a
    /// later one: if `loan.seq() == k`, the value is the one published as
    /// number `k` or a later one. So the number can say a change happened
    /// when this loan already shows it, and can never hide one:
    ///
    /// - A reader that saw `n` and now sees `m > n` knows something was
    ///   published in between.
    /// - A reader that sees `n` again may still hold a value published after
    ///   number `n`, if a publish landed between the lend's two loads. Its
    ///   next lend then reports a newer number.
    /// - A reader that compares each lend's number with the last one it saw
    ///   misses no change for good: once the last publish happens-before a
    ///   lend (a thread join, or a flag read with `Acquire`), that lend
    ///   reports the final number, with the final value.
    /// - One reader's numbers never go down from one lend to the next.
    ///
    /// These hold where the number is 64 bits, and on a target without
    /// 64-bit atomics between wraps (see "Wrapping"): a wrap makes the number
    /// go down, and so can be newer than the value or older than a
    /// previous lend's.
    ///
    /// Compare for inequality, not for order across readers: two readers
    /// that lend at the same moment may report different numbers for the
    /// same value.
    ///
    /// # Wrapping
    ///
    /// The number is a `u64` and counts publishes; it does not wrap in any
    /// run that fits in a lifetime. On a target without 64-bit atomics it is
    /// kept in a `usize`, and wraps at 2^`usize::BITS` publishes (2^32 on a
    /// 32-bit target): a reader that lends less often than once per wrap may
    /// then see the same number again.
    ///
    /// # Examples
    ///
    /// A reader that rebuilds something derived from the value only when
    /// it has changed:
    ///
    /// ```
    /// use arc_lend::Publisher;
    ///
    /// let publisher = Publisher::new(vec![1.0f32; 4]);
    /// let mut reader = publisher.reader();
    ///
    /// let mut last = None;
    /// let mut rebuilds = 0;
    /// for iteration in 0..4 {
    ///     if iteration == 2 {
    ///         publisher.publish(vec![0.5f32; 4]);
    ///     }
    ///     let gains = reader.lend();
    ///     if last != Some(gains.seq()) {
    ///         last = Some(gains.seq());
    ///         rebuilds += 1; // derive from `*gains` here
    ///     }
    /// }
    /// // Once for the first value, once after the publish.
    /// assert_eq!(rebuilds, 2);
    /// assert_eq!(last, Some(1));
    /// ```
    #[inline]
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

impl<T> Deref for Loan<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: `value` was loaded from `current` after this reader claimed
        // its slot, and the slot holds the claim or the announcement of
        // `value` until `drop`. A publisher frees a retired value only after
        // its fence finds no slot announcing it and no claim that could load
        // it, and the fence pair means it cannot miss this slot while having
        // retired the value this reader loaded (`docs::design`, §5). The
        // `Acquire` load makes the pointee's construction visible. The
        // borrow is tied to `&self`, which cannot outlive the loan.
        unsafe { self.value.as_ref() }
    }
}

impl<T> Drop for Loan<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // `Release`: every read this thread made through the loan
        // happens-before a publisher's `Acquire` of the cleared slot, and
        // therefore before the free. Nothing here can run a destructor. A
        // cached loan leaves its announcement for the next cached lend.
        if self.release {
            self.slot.word.store(FREE, Ordering::Release);
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Loan<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}
