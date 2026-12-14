//! agy-turbo: Native Rust MCP & SessionStart engine for Antigravity 2.0 (Windows NT API + AVX2).

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(not(windows))]
compile_error!("agy-turbo targets Windows x64 (uses native NT API & WinHTTP).");

mod edits;
mod fs_ops;
mod index;
mod mcp;
mod nt;
mod update;

use std::env;

fn print_help() {
    println!("agy-turbo {} — native Rust MCP & SessionStart engine", env!("CARGO_PKG_VERSION"));
    println!("Usage: agy-turbo <command> [options]");
    println!("Commands:");
    println!("  mcp                 Run persistent JSON-RPC 2.0 MCP stdio server");
    println!("  snapshot            Run SessionStart workspace snapshot hook");
    println!("  update [--check]    Check or install latest SHA256-verified GitHub Release");
    println!("  --version, -V       Print version");
    println!("  --help, -h          Print this help message");
}

fn main() {
    nt::suppress_error_dialogs();
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("mcp") => mcp::run_mcp_server(),
        Some("snapshot") => index::run_snapshot_hook(),
        Some("update") => update::run_update_cli(&args[2..]),
        Some("update-check-bg") => update::run_update_check_bg(),
        Some("--version" | "-V" | "version") => println!("agy-turbo {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h" | "help") => print_help(),
        _ => {
            eprintln!("agy-turbo {} — native Rust MCP & SessionStart engine", env!("CARGO_PKG_VERSION"));
            eprintln!("Usage: agy-turbo <mcp | snapshot | update [--check] | --version | --help>");
            std::process::exit(2);
        }
    }
}
