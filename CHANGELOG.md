# Changelog

Every release of arc-lend, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html): below 1.0, a minor
release may break the API.

## [Unreleased]

## [0.2.4] - 2026-11-30

### Added

- `Publisher::update`, `Publisher::publish_if_seq` and
  `Publisher::current_with_seq`: building the next value from the current one
  without losing a publish another clone of the `Publisher` made in between.
  `publish_if_seq` publishes only if the value is still the given number;
  `update` runs a closure outside the lock and retries until it wins.
- `Collector::adopt`: the collector holds the cell strongly and frees it on
  the tick after every other handle is gone, so a reader that drops last no
  longer frees the cell on its own thread. A cell has one adopter at most.
  `Collector` now frees what it holds one cell at a time when it drops, like
  every other free.
- `Reader::lend_cached`: a lend whose value stays announced after the loan
  drops, so the next cached lend of an unchanged value is two loads and a
  compare, with no claim and no fence (about 0.35 ns against 4.1 ns for a
  lend, uncontended). Like any cache, an idle reader keeps its last value
  alive; `Reader::release` lets go of it.

### Changed

- Dropping a `Reader` clears its slot, so a value it still announces (a
  cached lend's, or a `mem::forget`ed loan's) is released with the reader,
  not when the slot is next registered.

## [0.2.3] - 2026-11-30

### Added

- `Collector`: holds many cells weakly and reclaims them all on one `tick`,
  so a cell that has gone quiet is not left holding old values because
  nobody called `reclaim` on it.
- `Publisher::reclaim_kept` and `Kept`: a reclaim that also reports why each
  value it could not free is kept (on loan, on a loan already alive at the
  previous scan, or by a reader paused mid-lend).
- `examples/reclaimer.rs`: a background thread that ticks a `Collector`.

### Fixed

- Two old values whose destructors both panicked, freed by the same `publish`
  or `reclaim`, aborted the process: the second panic ran while unwinding
  from the first. Each is now dropped on its own, and the first panic reaches
  the caller after the rest are freed, as the docs promise. The cell's own
  drop, by its last handle, frees its current and old values the same way.

## [0.2.2] - 2026-11-29

### Changed

- The README, which is also the crate's front page, is back in its motivation
  style (why it exists, lend don't share, using it, is it the right fit), with
  its example on the `Publisher` API. No code changed.

## [0.2.1] - 2026-11-17

### Added

- `Loan::seq` and `Publisher::seq`: the publish number. The value given to
  `Publisher::new` or `Publisher::from_arc` is number 0, and each publish makes
  the next. A loan reports the number of the lent value or of an earlier one,
  never a later one, so a reader that remembers the last number it saw and
  compares it on each lend gets a false "changed" at most and never misses a
  change: once the last publish happens-before a lend (a join, or a flag read
  with `Acquire`), that lend reports the final number with the final value. The number is read in `lend` with one more `Acquire` load,
  from the line the pointer is on, after the claim's fence; the claim,
  announce and scan protocol is unchanged (`docs::design`, §5.2). On a target
  without 64-bit atomics the number is kept in a `usize` and wraps at 2^`usize::BITS`, so the guarantees hold
  there between wraps.

## [0.2.0] - 2026-11-17

The writer's side and the reader's side are now two types. In 0.1 a cell was
shared as `Arc<ArcLend<T>>`, so any holder could publish, reclaim, read the
current value and register readers, and a `Reader` handed the reading thread
that `Arc` back (`Reader::cell`) and registered another reader when cloned.
Nothing in the types kept the thread with the deadline from taking the cell's
lock, allocating or freeing. Now `Publisher<T>` holds every writer-side
operation and a `Reader<T>` holds `lend` alone.

The names follow the roles. `Publisher` is the writer's handle (`publish`,
`reclaim`); `Reader` and `Loan` keep their names. The cell itself is no longer
a public type, so there is nothing to wrap in an `Arc`.

### Added

- `Publisher<T>`: the writer's handle. `Publisher::new(value)` and
  `Publisher::from_arc(arc)` create the cell; `publish`, `reclaim`, `current`,
  `retired_len` and `reader` are its methods, with the behaviour they had on
  `ArcLend`. It is `Send + Sync` exactly when `T: Send + Sync`. It is `Clone`:
  a clone is another handle on the same cell, for a value with several
  control-side owners (they serialize on the cell's lock, as publishers
  already did). It implements `Default` (for `T: Default`) and `Debug`.

### Changed (breaking)

- `ArcLend<T>` is gone, replaced by `Publisher<T>`. The cell is no longer
  shared through `Arc<ArcLend<T>>`; share the `Publisher` by cloning it.
  `Arc::new(ArcLend::new(v))` becomes `Publisher::new(v)`, and
  `Arc::new(ArcLend::from_arc(a))` becomes `Publisher::from_arc(a)`.
- `Publisher::reader(&self)` replaces `ArcLend::reader(self: &Arc<Self>)`.
- A `Reader<T>` can only `lend`. It holds a share of the cell to keep its slot
  alive, and no handle through which to publish, reclaim, read the current
  value or register.
- `Debug` for the cell prints `Publisher(..)` where it printed `ArcLend(..)`.

### Removed

- `Reader::cell`. Keep a `Publisher` (or a clone of it) on the control side
  beside the structure that holds the `Reader`, and call `publish`,
  `current` or `reader` on that. A structure that took
  `Reader::cell()` to hand its cell to a controls handle builds the
  `Publisher` first and registers its reader from it.
- `impl Clone for Reader`. Registering is a writer-side act: it takes the
  lock and may allocate, which a method named `clone` hid on whichever thread
  called it. Call `Publisher::reader` for each additional reader. A type that
  must clone its readers (a node forked on the control thread) keeps a
  `Publisher` clone privately and registers through it in its own `Clone`.

The protocol is unchanged: the slot layout, the fence pair, the freeing rules
and the loom model are the 0.1 ones, and a reader never frees a published value.
The one free that can still land on a reading thread is the cell's own, when
the last handle to it is a `Reader`; keep a `Publisher` for as long as readers
exist.

Handle order, when migrating: keep a `Publisher` alive for as long as any
reader on a deadline thread, or drop those readers off that thread first. A
reader that outlives every `Publisher` frees the cell where it drops.

## [0.1.0] - 2026-11-14

The first release, moved out of the
[tutti](https://github.com/tutti-audio/tutti) repository with its history.

[Unreleased]: https://github.com/tutti-audio/arc-lend/compare/v0.2.4...HEAD
[0.2.4]: https://github.com/tutti-audio/arc-lend/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/tutti-audio/arc-lend/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/tutti-audio/arc-lend/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/tutti-audio/arc-lend/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/tutti-audio/arc-lend/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/tutti-audio/arc-lend/releases/tag/v0.1.0
