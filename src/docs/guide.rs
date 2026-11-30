//! How to use [`Publisher`](crate::Publisher) and [`Reader`](crate::Reader) well, and what to watch for.
//!
//! # Using it well
//!
//! ## Keep the publisher apart from the readers
//!
//! The two sides are two types. A [`Publisher`](crate::Publisher) is the
//! writer's handle: it publishes, reclaims, reads the current value back and
//! registers readers. A [`Reader`](crate::Reader) lends and does nothing else,
//! and holds no way back to the publisher. So the structure the control side
//! owns keeps the `Publisher`, and the structure that runs on the deadline
//! keeps the `Reader`; the types stop the second from reaching what the
//! first can.
//!
//! ```
//! use arc_lend::{Publisher, Reader};
//!
//! struct VoiceControls {
//!     window: Publisher<(f64, f64)>, // the control side's handle
//! }
//! struct Voice {
//!     window: Reader<(f64, f64)>, // the deadline's handle: it can only lend
//! }
//!
//! let controls = VoiceControls { window: Publisher::new((0.0, 4.0)) };
//! let mut voice = Voice { window: controls.window.reader() };
//! controls.window.publish((1.0, 4.0));
//! assert_eq!(*controls.window.current(), (1.0, 4.0));
//! assert_eq!(*voice.window.lend(), (1.0, 4.0));
//! ```
//!
//! ## Lend once per iteration, and pass `&T` down
//!
//! Take one [`Loan`](crate::Loan) at the top of the reader's loop, and pass
//! `&T` to everything below it. The loan drops at the end of the iteration,
//! before the loop waits for its next turn.
//!
//! ```
//! use arc_lend::Publisher;
//!
//! struct Coeffs { taps: Vec<f32> }
//!
//! fn filter(c: &Coeffs, input: &[f32], out: &mut [f32]) {
//!     for (o, i) in out.iter_mut().zip(input) {
//!         *o = i * c.taps[0];
//!     }
//! }
//!
//! let publisher = Publisher::new(Coeffs { taps: vec![0.5] });
//! let mut reader = publisher.reader(); // ahead of the loop
//! let (input, mut out) = ([1.0f32; 64], [0.0f32; 64]);
//! for _iteration in 0..3 {
//!     let coeffs = reader.lend(); // once, at the top
//!     filter(&coeffs, &input, &mut out); // `&Coeffs` below, never a loan
//! } // dropped before the next iteration
//! assert_eq!(out[0], 0.5);
//! ```
//!
//! Lending once per element also works, but each lend costs more than an
//! atomic load, so it adds up.
//!
//! ## One reader per level of nesting
//!
//! A reader has one live loan at a time. Code that reads the same cell at two
//! levels of one iteration, say a voice inside an instrument that both read
//! one table, holds a reader per level. Nested lends then cost what flat ones
//! do.
//!
//! ```
//! use arc_lend::Publisher;
//!
//! let table = Publisher::new(vec![1.0f32, 2.0]);
//! let (mut outer, mut inner) = (table.reader(), table.reader());
//! let a = outer.lend();
//! let b = inner.lend(); // a second reader
//! assert_eq!(a[0] + b[1], 3.0);
//! ```
//!
//! ## A copy of a structure registers its own readers
//!
//! A `Reader` is not `Clone`: it owns one slot, and registering another is a
//! writer-side act (it locks and may allocate). A structure that is copied
//! keeps a [`Publisher`](crate::Publisher) on its control side (a clone of it
//! is another handle on the same cell) and asks it for the copy's reader with
//! [`reader`](crate::Publisher::reader). To point a copy at a *different*
//! cell, ask that cell's publisher instead.
//!
//! ## Build the next value whole, on the writer's thread
//!
//! Build the next value completely, then publish it. Readers see either the
//! old value or the new one, never a mix, and the allocations happen on the
//! writer. If a reader needs to know that something changed, put a
//! generation number in the value and compare it with the one it last saw.
//!
//! ## Derive the next value from the current one
//!
//! The writer reads back what it published with
//! [`current`](crate::Publisher::current), rather than keeping a copy beside
//! the cell. The `Arc` it returns frees wherever it is dropped last, so it is
//! for the writer only.
//!
//! ```
//! use arc_lend::Publisher;
//!
//! let gains = Publisher::new(vec![1.0f32, 1.0]);
//! // Halve every gain.
//! let next: Vec<f32> = gains.current().iter().map(|g| g * 0.5).collect();
//! gains.publish(next);
//! assert_eq!(*gains.current(), [0.5, 0.5]);
//! ```
//!
//! With one `Publisher` that is all it takes. With several clones of it, a
//! publish another clone makes between the `current` and the `publish` is
//! overwritten. [`update`](crate::Publisher::update) builds the next value
//! and retries if anyone got in first:
//!
//! ```
//! use arc_lend::Publisher;
//!
//! let gains = Publisher::new(vec![1.0f32, 1.0]);
//! gains.update(|g| g.iter().map(|g| g * 0.5).collect());
//! assert_eq!(*gains.current(), [0.5, 0.5]);
//! ```
//!
//! ## Reclaim on a tick you already have
//!
//! An old value a reader was still using when it was replaced is freed by a
//! later publish. A writer with nothing new to publish can call
//! [`reclaim`](crate::Publisher::reclaim) instead. When nothing is waiting it
//! is only a lock and a length check, so it is fine to call it on every tick
//! of a loop the writer already runs, for every cell.
//!
//! ```
//! use arc_lend::Publisher;
//!
//! let publisher = Publisher::new(vec![0u8; 1 << 20]);
//! let mut reader = publisher.reader();
//! let held = reader.lend();
//! publisher.publish(vec![1u8; 16]); // the big value is still on loan
//! drop(held);
//! assert_eq!(publisher.retired_len(), 1); // returned, but not yet freed
//!
//! // Later, on the writer's tick:
//! assert_eq!(publisher.reclaim(), 0); // the big one is freed here
//! ```
//!
//! With many cells, add each to a [`Collector`](crate::Collector) and call
//! its [`tick`](crate::Collector::tick) instead: one call for all of them,
//! so a cell that has gone quiet is not the one you forget. It holds cells
//! weakly, and forgets each once its last handle drops. With no writer-side
//! tick at all, `examples/reclaimer.rs` runs one on a thread of its own.
//!
//! A collector can also take the one free that can land on a reader, the
//! cell's own when a reader is its last handle: add the cell with
//! [`adopt`](crate::Collector::adopt) instead, and the collector holds it
//! strongly and frees it on the tick after every other handle is gone. Then
//! publishers and readers may drop in any order, as long as the collector
//! outlives the readers, keeps ticking, and is itself dropped where freeing
//! is fine. A cell has one adopter at most.
//!
//! ## Decide your own policy for a backlog
//!
//! The cell never asserts, logs or panics when old values pile up. If you
//! want to know, poll [`retired_len`](crate::Publisher::retired_len), or the
//! count [`reclaim`](crate::Publisher::reclaim) returns, and decide: a debug
//! assertion, a metric, a log line. Loans keep at most one value per reader
//! waiting, so a count well above the number of readers means a reader was
//! paused mid-read (see below), or a loan is being kept too long.
//! [`reclaim_kept`](crate::Publisher::reclaim_kept) tells the two apart
//! ([`Kept`](crate::Kept)).
//!
//! ```
//! # use arc_lend::Publisher;
//! # let publisher = Publisher::new(0u32);
//! # publisher.publish(1);
//! const LAGGING: usize = 1024; // your threshold, not the crate's
//! let waiting = publisher.reclaim();
//! debug_assert!(waiting < LAGGING, "{waiting} old values still waiting");
//! ```
//!
//! ## A value that may be absent
//!
//! Use `Publisher<Option<Arc<U>>>`, or `Publisher<Option<U>>` if `U` is small.
//! Readers still only borrow: the inner `Arc` belongs to the published value,
//! which only the writer frees.
//!
//! ## Many cells, one thread
//!
//! A thread reading ten cells holds ten readers, one per cell. Prefer that to
//! one cell holding a large aggregate when the parts change independently:
//! each publish then copies and retires only the part that changed.
//!
//! # What to watch for
//!
//! ## Keep a loan for one iteration
//!
//! A [`Loan`](crate::Loan) keeps its value alive. Held for one iteration, it
//! delays one free by one publish at most. Kept longer, or passed to
//! `mem::forget`, it keeps that one value alive until it drops (a forgotten
//! one, until its reader next lends or drops). That is at most one value per
//! reader, however many times the writer publishes. The types keep a loan on
//! its thread and inside its reader's lifetime, but they cannot keep it
//! inside one iteration: that part is up to you.
//!
//! ## A value that rarely changes: lend it cached
//!
//! [`lend_cached`](crate::Reader::lend_cached) is a lend whose value stays
//! announced after the loan drops. While the value has not changed, the next
//! cached lend is two loads and a compare, with no claim and no fence; when
//! it has, it is a full lend. Like any cache, it keeps the last value alive
//! between lends: an idle reader pins it until it lends again or drops, and
//! [`release`](crate::Reader::release) lets go of it sooner. To the writer
//! that value looks like a loan held all along, in
//! [`retired_len`](crate::Publisher::retired_len) and
//! [`Kept`](crate::Kept).
//!
//! ```
//! use arc_lend::Publisher;
//!
//! let limit = Publisher::new(100u32);
//! let mut reader = limit.reader();
//! for _iteration in 0..3 {
//!     let limit = *reader.lend_cached(); // the first lend is a full one
//!     assert_eq!(limit, 100);
//! }
//! reader.release(); // going idle: let the writer free it once replaced
//! ```
//!
//! ## A paused reader makes the writer hold on to old values
//!
//! A lend takes a few instructions. If the reader's thread is paused in the
//! middle of one, the writer cannot tell which value it is about to borrow,
//! and since it never waits, it keeps every value it replaces until the
//! reader moves on. The first publish or reclaim after that frees all of
//! them but the one the reader holds.
//!
//! So the backlog is bounded by how often you publish while a reader is
//! paused, not by a fixed count. A writer that publishes at a bounded rate
//! bounds it in time. This is the price of a writer that never waits on a
//! reader; [`design`](super::design), §6, explains why.
//!
//! ## The cell never gives slots back
//!
//! Each registered reader takes one slot, a cache line of memory. A dropped
//! reader's slot is reused by the next registration, but the cell never
//! shrinks: one that once had a thousand readers at once keeps room for
//! 1024, and every publish looks at all of them.
//!
//! ## Destructors run on the writer
//!
//! Old values are dropped inside [`publish`](crate::Publisher::publish) and
//! [`reclaim`](crate::Publisher::reclaim), after the cell's lock is released. A
//! slow destructor slows the writer. The other place a value can be freed is
//! the cell's own drop (see [`Publisher`](crate::Publisher), "Dropping the
//! cell").
//!
//! ## A panicking destructor: the cell surfaces it, you decide
//!
//! If an old value's destructor panics, the call that freed it
//! ([`publish`](crate::Publisher::publish),
//! [`reclaim`](crate::Publisher::reclaim) or
//! [`Collector::tick`](crate::Collector::tick)) still frees the others,
//! then panics with the first panic. The new value is already published, and
//! the cell stays usable. The cell's own drop, by its last handle, does the
//! same with what it holds. That happens however many values are freed at
//! once, and how many that is depends on reader timing, so the cell does not
//! choose between stopping and carrying on for you. Your panic strategy and
//! panic hook do:
//!
//! - **To carry on:** leave `panic = "unwind"`, and catch the panic where
//!   the writer's loop can recover, with the readers still on the last
//!   published value.
//! - **To stop:** build with `panic = "abort"`, or install a panic hook that
//!   stops what must stop. Then the first panic does.
//!
//! Either way, a writer that dies leaves readers on its last value without
//! telling them. If that matters, have it publish on a heartbeat and let
//! readers watch [`Loan::seq`](crate::Loan::seq): a number that stops moving
//! means nothing is publishing.
//!
//! ## What a reader cannot do
//!
//! - **Keep the value.** A loan cannot be turned into an `Arc`. A reader that
//!   needs to store a value past its iteration wants an owning cell, such as
//!   `arc-swap`, or `basedrop` with a collector.
//! - **Send a loan to another thread.** `Loan` is not `Send`. The `Reader`
//!   is, so register it on one thread and move it to the one that reads.
//! - **Share a reader.** `Reader` is not `Sync`, and has one live loan at a
//!   time. Reading one cell at two levels takes two readers.
//! - **Register, publish or reclaim.** These are `Publisher` methods, which a
//!   reader does not hold: they take the cell's lock and may allocate, and
//!   publishing also frees.
