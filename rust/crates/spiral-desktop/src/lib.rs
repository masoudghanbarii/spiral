//! The UI-free half of the desktop app (ADR-0002): everything between
//! `spiral_core::app`'s pure state and the world that needs no window. The
//! egui and GPUI shells pin incompatible dependency versions and cannot
//! share a crate that draws, so the worker lives here and both use it.

pub mod change;
pub mod desk;
pub mod discover;
pub mod feed;
pub mod log;
pub mod settings;
pub mod worker;
