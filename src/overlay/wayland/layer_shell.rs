//! Generated client protocol bindings for `zwlr_layer_shell_v1`.
#![allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unused_imports,
    unused_variables,
    clippy::all
)]

use wayland_client;
use wayland_client::protocol::*;
use wayland_protocols::xdg::shell::client::*;

pub mod __interfaces {
    use wayland_client::protocol::__interfaces::*;
    use wayland_protocols::xdg::shell::client::__interfaces::*;
    wayland_scanner::generate_interfaces!("./protocols/wlr-layer-shell-unstable-v1.xml");
}

use self::__interfaces::*;

wayland_scanner::generate_client_code!("./protocols/wlr-layer-shell-unstable-v1.xml");
