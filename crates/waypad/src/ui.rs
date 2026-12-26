//! The widget toolkit lives in the shared `waygui` crate
//! (`../../../waygui`, sibling repo) so waypad,
//! hhd and waypaint use one implementation instead of vendored
//! copies. This module re-exports it under the historical path.

pub use waygui::*;
