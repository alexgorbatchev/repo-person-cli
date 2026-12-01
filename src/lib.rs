//! Synchronize repositories and finish quiet changes with bounded agent assistance.
mod attempt;
pub mod cli;
mod config;
mod context;
mod display;
mod duration;
mod error;
mod files;
mod git;
mod output;
mod process;
mod registry;
mod run;
mod state;
mod sync;
#[cfg(test)]
mod testing;

pub use context::{Canceller, Context, Environment};
pub use display::FoldWriter;
pub use error::{Error, Result, describe_io, join, merge};
