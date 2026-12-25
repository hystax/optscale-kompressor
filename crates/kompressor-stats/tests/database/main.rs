//! The statistics database through the crate's public API.
//!
//! One binary with a module per subject: a file of its own for each would add a
//! link step apiece.

mod reader;
mod retention;
mod rollups;
mod schema;
mod writer;

mod support;
