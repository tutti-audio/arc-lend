# arc-lend

[![crates.io](https://img.shields.io/crates/v/arc-lend.svg)](https://crates.io/crates/arc-lend)
[![docs.rs](https://img.shields.io/docsrs/arc-lend)](https://docs.rs/arc-lend)
[![CI](https://github.com/tutti-audio/arc-lend/actions/workflows/ci.yml/badge.svg)](https://github.com/tutti-audio/arc-lend/actions/workflows/ci.yml)

Sharing an [`Arc`] with threads that must never free.

A [`Publisher`] holds an `Arc` that one thread can replace while others
read it through [`Reader`]s. In that respect it is similar to [`ArcSwap`],
or to `RwLock<Arc<T>>` without the lock. The difference is in who lets go
of the old value: here it is always the writer, never a reader. It is
meant for threads that run against a deadline, such as an audio callback, a
game's fixed tick or a control loop.

arc-lend was built for [tutti](https://github.com/tutti-audio/tutti), a
real-time audio engine for Rust, but does not depend on it.

## Why it exists

Picture an audio callback. It has about a millisecond to fill each buffer,
and while it runs, the user keeps turning knobs, so the filter settings it
reads are replaced every so often. The settings are too big for an atomic,
so they live behind an `Arc` that the writer swaps out.

That works until the moment a swap lands while the callback is still
reading the old settings. Then the callback holds the last reference, and
when it lets go, the old settings are freed right there, inside the
millisecond.

We wanted reads that are **wait-free**, **allocation-free** and
**free-free** (a reader never runs a destructor), whatever the timing, and a
writer that **never waits on a reader**.

## The idea: lend, don't share

With an `Arc`, every reader is a co-owner, and whichever owner is last
cleans up. Here a single owner, the cell itself, *lends* the value to
readers instead. A reader marks what it has borrowed while it reads, and
clears the mark when it is done. Before freeing an old value, the writer
checks the marks. Anything still on loan is kept and freed on a later pass.

So a read is wait-free, allocation-free and free-free, and all the cleanup
happens on the writer's thread. The price is paid on the writer's side too:
each reading thread registers once, ahead of time, and the writer's work
grows with the number of registered readers.

## Using it

1. Wrap the value in a [`Publisher`], which the writing side keeps.
2. Before each reading thread starts, register a [`Reader`] for it with
   [`reader`]. This is the one step that may allocate, so it belongs off
   the deadline.
3. On the reading thread, call [`lend`] once per iteration. The [`Loan`]
   it returns derefs to the value, and dropping it never frees. A reader
   can do nothing else: it holds no way to publish or reclaim.
4. On the writing thread, [`publish`] each new version. Old versions are
   freed there, once no reader still has them.

```rust
use arc_lend::Publisher;

struct Settings { gains: Vec<f32> }

// 1. The cell, and the writer's handle to it.
let publisher = Publisher::new(Settings { gains: vec![1.0; 4] });

// 2. Register the reader on the writer's side, then move it to its thread.
let mut reader = publisher.reader();
let reader_thread = std::thread::spawn(move || {
    for _iteration in 0..1000 {
        // 3. One lend per iteration: wait-free, allocation-free, free-free.
        let settings = reader.lend();
        let total: f32 = settings.gains.iter().sum();
    }
});

// 4. The writer publishes new versions, and frees old ones here.
for n in 1..100 {
    publisher.publish(Settings { gains: vec![0.5; 4 + n % 3] });
}
reader_thread.join().unwrap();

// With nothing new to publish, the writer can still free what readers let go.
publisher.reclaim();
```

The writer can also read the value back with [`current`], and [`seq`]
counts the versions published, so a reader can tell from [`Loan::seq`]
whether what it holds is new. Several control-side owners can share one
cell by cloning the `Publisher`; to derive the next version from the last,
use [`update`], which retries rather than overwrite a version another owner
published in between.

A value that rarely changes can be read with [`lend_cached`] instead:
while the value is unchanged, it skips the work a lend does to announce
itself, at the price of keeping the last value alive between reads, as any
cache does. With many cells, a [`Collector`] reclaims them all on one tick.

## Is it the right fit?

Probably not, if none of your threads has a deadline. [`ArcSwap`] is then
the more general tool: any thread can read without registering first, a
reader can keep what it reads as its own `Arc`, and it offers more ways to
update. arc-lend gives those up so that its reads can be free-free, and
earns its keep when a stray free on the reading thread would actually hurt.

It also asks a little of you: a loan should last one iteration, not be kept
around, and a reader paused at an unlucky moment can make the writer hold on
to old versions for longer. And whichever handle drops last frees the cell,
so a reader dropped after every `Publisher` frees it on its own thread;
keep a `Publisher` for as long as readers exist, or have a [`Collector`]
[`adopt`] the cell, which then frees it on its tick. The [guide] goes
through these.

## Further reading

- [Guide][guide]: how to use it well, and what to watch for.
- [Benchmarks][benchmarks]: what it costs, measured against arc-swap,
  basedrop, left-right and others.
- [Design notes][design]: how it works, and why we believe it is safe.

## Supported Rust

arc-lend builds on the Rust version named by `rust-version` in its
`Cargo.toml`. Raising it is a minor release.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/tutti-audio/arc-lend/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/tutti-audio/arc-lend/blob/main/LICENSE-MIT) at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in arc-lend by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

[`Arc`]: https://doc.rust-lang.org/std/sync/struct.Arc.html
[`ArcSwap`]: https://docs.rs/arc-swap
[`Publisher`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html
[`Reader`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Reader.html
[`Loan`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Loan.html
[`reader`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html#method.reader
[`publish`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html#method.publish
[`current`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html#method.current
[`seq`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html#method.seq
[`Loan::seq`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Loan.html#method.seq
[`lend`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Reader.html#method.lend
[`lend_cached`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Reader.html#method.lend_cached
[`update`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Publisher.html#method.update
[`Collector`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Collector.html
[`adopt`]: https://docs.rs/arc-lend/latest/arc_lend/struct.Collector.html#method.adopt
[guide]: https://docs.rs/arc-lend/latest/arc_lend/docs/guide/index.html
[benchmarks]: https://github.com/tutti-audio/arc-lend/blob/main/BENCHMARKS.md
[design]: https://docs.rs/arc-lend/latest/arc_lend/docs/design/index.html
