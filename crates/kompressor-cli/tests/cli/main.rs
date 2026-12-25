//! The built `kompressor` binary, run as a user runs it.
//!
//! One binary with a module per subject: a file of its own for each would add a
//! link step apiece.

mod backup;
mod compress;
mod help;
mod serve;
mod setup;
mod stats;

mod support;
