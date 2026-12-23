//! xdg-session-management-v1 client bindings.
//!
//! Wayland gives a toplevel no way to set its own screen position; the
//! sanctioned route is this staging protocol: the app opts in, the
//! compositor remembers the window state (position, size, workspace)
//! and restores it on the next launch. wayland-protocols 0.32 ships
//! the XML but no generated module yet, so generate from the vendored
//! copy with the same macro shape the crate uses internally.

#![allow(
    dead_code,
    non_camel_case_types,
    unused_unsafe,
    unused_variables,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    missing_docs,
    clippy::all
)]

pub mod client {
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::xdg::shell::client::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::xdg::shell::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("./protocols/xdg-session-management-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("./protocols/xdg-session-management-v1.xml");
}
