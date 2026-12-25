//! The widget toolkit lives in the shared `waygui` crate
//! (`../../../waypaint/crates/waygui`, sibling checkout) so waypad,
//! hhd and waypaint use one implementation instead of vendored
//! copies. This module re-exports it under the historical path.

pub use waygui::*;
