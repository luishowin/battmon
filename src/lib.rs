//! Core battery reading for Battmon.
//!
//! The library never links GTK, so the sampler daemon (`battmond`) stays small
//! and can be built with `--no-default-features`.

pub mod apps;
pub mod estimate;
pub mod format;
pub mod model;
pub mod profile;
pub mod report;
pub mod store;
pub mod sysfs;
