//! A background thread that reclaims every cell on a fixed period, so no one
//! has to remember to call `reclaim` when publishing goes quiet.
//!
//! It is an example rather than part of the crate because it is a policy: a
//! thread of its own, a period, and old values freed on that thread rather
//! than the one that publishes. If you already have a writer-side tick, call
//! `Collector::tick` from it instead.
//!
//! The thread owns its `Collector` outright, and new cells reach it over a
//! channel. So no lock is held while destructors run: a destructor may add a
//! cell, publish, or drop the `Reclaimer` itself without deadlocking, and
//! `add` never waits for a tick.
//!
//! ```text
//! cargo run -p arc-lend --example reclaimer
//! ```

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use arc_lend::{Collector, Publisher};

/// A request to the reclaimer thread: add a cell to its collector.
type Add = Box<dyn FnOnce(&mut Collector) + Send>;

/// Ticks a [`Collector`] on its own thread every `every`.
///
/// Dropping it stops the thread, and waits for the tick in progress, unless
/// it is dropped by a destructor that the thread itself is running.
struct Reclaimer {
    adds: Option<mpsc::Sender<Add>>,
    thread: Option<JoinHandle<()>>,
}

/// One tick, and this reclaimer's policy for a destructor that panics: say
/// so and carry on. The panic hook has already printed the panic itself;
/// every cell was still reclaimed, and each value is freed once, so the next
/// tick starts clean. A system that must stop instead builds with
/// `panic = "abort"` (this then never runs), or aborts here.
fn tick(collector: &mut Collector) {
    let ticked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.tick()));
    if ticked.is_err() {
        eprintln!("reclaimer: a destructor panicked during a tick; carrying on");
    }
}

impl Reclaimer {
    fn spawn(every: Duration) -> std::io::Result<Self> {
        let (adds, requests) = mpsc::channel::<Add>();
        let thread = thread::Builder::new()
            .name("reclaimer".into())
            .spawn(move || {
                let mut collector = Collector::new();
                loop {
                    match requests.recv_timeout(every) {
                        Ok(add) => add(&mut collector),
                        Err(RecvTimeoutError::Timeout) => tick(&mut collector),
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                // A last pass, so a `Reclaimer` dropped right after a quiet
                // publish still frees what its loans have let go.
                tick(&mut collector);
            })?;
        Ok(Self {
            adds: Some(adds),
            thread: Some(thread),
        })
    }

    /// Adds `publisher`'s cell. Never waits: the thread picks it up next.
    fn add<T: Send + Sync + 'static>(&self, publisher: &Publisher<T>) {
        let publisher = publisher.clone();
        if let Some(adds) = &self.adds {
            // The collector holds the cell weakly; the clone that carried it
            // here drops once it is added.
            let _ = adds.send(Box::new(move |collector| {
                collector.add(&publisher);
            }));
        }
    }
}

impl Drop for Reclaimer {
    fn drop(&mut self) {
        drop(self.adds.take());
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

struct Frame {
    gains: Vec<f32>,
}

fn main() {
    let reclaimer = Reclaimer::spawn(Duration::from_millis(2)).expect("spawn the reclaimer");

    let publisher = Publisher::new(Frame {
        gains: vec![1.0; 64],
    });
    reclaimer.add(&publisher);

    let mut reader = publisher.reader();
    let reading = thread::spawn(move || {
        let mut total = 0.0;
        for _ in 0..2_000 {
            let frame = reader.lend();
            total += frame.gains.iter().sum::<f32>();
        }
        total
    });

    // A burst of publishes, then nothing: the quiet period that used to need
    // a `reclaim` call.
    for n in 0..200u16 {
        publisher.publish(Frame {
            gains: vec![f32::from(n); 64],
        });
    }
    let total = reading.join().expect("the reader thread");

    // Nobody calls `reclaim`: the reclaimer frees whatever the last loans
    // kept.
    while publisher.retired_len() > 0 {
        thread::sleep(Duration::from_millis(1));
    }
    println!("read a total of {total}; nothing left waiting");
}
