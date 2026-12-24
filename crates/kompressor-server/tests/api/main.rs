//! The HTTP API and its maintenance endpoints, against a server on a real port.
//!
//! One binary with a module per subject: a file of its own for each would add a
//! link step apiece.

mod auth;
mod compress;
mod dashboards;
mod maintenance_backup;
mod maintenance_database;
mod maintenance_s3;
mod maintenance_status;
mod refs;
mod routes;
mod service;
mod stats;

mod support;
