//! Unified Pure-Rust AGY Computer Use runtime (`agy-computer-use.exe`):
//! MCP stdio server, `DesktopController`, Named Pipe daemon, Extension Relay Hub,
//! Chrome Native Messaging Host, and `agy-desktop` CLI subcommands.

pub mod cli;
pub mod controller;
pub mod mcp_stdio;
pub mod pipe_daemon;
pub mod updater;

pub use controller::{DesktopController, LazyHostBridge};
pub use mcp_stdio::{run_mcp_stdio_server, serve_mcp_streams};
pub use pipe_daemon::{
    handle_native_line, is_valid_pipe_name, pipe_request, run_native_stdio_helper,
    run_pipe_client_stdio, run_pipe_daemon,
};
