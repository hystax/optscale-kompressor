//! The proxy in front of a mock provider.
//!
//! One binary with a module per subject: a file of its own for each would add a
//! link step apiece.

mod compress;
mod failopen;
mod headers;
mod prefix;
mod retrieve;
mod routing;

#[path = "../support/mod.rs"]
mod support;
