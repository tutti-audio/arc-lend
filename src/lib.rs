#![doc = include_str!("../README.md")]
#![deny(clippy::undocumented_unsafe_blocks, clippy::missing_safety_doc)]

mod collector;
mod current;
mod kept;
mod publisher;
mod reader;
mod shared;
mod slots;
mod sync;

pub mod docs;

pub use collector::Collector;
pub use kept::Kept;
pub use publisher::Publisher;
pub use reader::{Loan, Reader};

// Under `--cfg loom` the atomics are loom's, which panic outside a
// `loom::model`, so these ordinary tests are compiled out; the loom model is
// `tests/loom.rs`.
#[cfg(all(test, not(loom)))]
mod tests;
