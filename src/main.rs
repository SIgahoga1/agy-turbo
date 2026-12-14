//! agy-turbo: Native Rust MCP & SessionStart engine for Antigravity 2.0 (Windows NT API + AVX2).

#![deny(unsafe_op_in_unsafe_fn)]

mod edits;
mod fs_ops;
mod index;
mod mcp;
mod nt;

use std::env;

fn main() {
    match env::args().nth(1).as_deref() {
        Some("mcp") => mcp::run_mcp_server(),
        Some("snapshot") => index::run_snapshot_hook(),
        Some("--version" | "-V" | "version") => println!("agy-turbo {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("agy-turbo {} — native Rust MCP & SessionStart engine", env!("CARGO_PKG_VERSION"));
            eprintln!("Usage: agy-turbo <mcp | snapshot | --version>");
            std::process::exit(2);
        }
    }
}
