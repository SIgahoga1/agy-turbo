//! Zero-clone persistent JSON-RPC 2.0 Stdio MCP server with streaming responses,
//! MCP 2025-03-26 protocol negotiation, static tool annotations, and strict argument validation.

use crate::edits::{execute_apply_edits, resolve_path, ApplyEditsArgs};
use crate::fs_ops::{
    cas_clone_dir, default_threads, fast_scan_dir, fmt_bytes, turbo_delete,
    validate_safe_delete_target,
};
use crate::index::{
    execute_explore, execute_quick_outline, execute_read_slices, ExploreArgs, QuickOutlineArgs,
    ReadSlicesArgs,
};
use crate::nt::{fast_file_stat, FILE_ATTR_DIR, FILE_ATTR_READONLY, FILE_ATTR_REPARSE};
use serde::Deserialize;
use serde_json::Value;
use std::io::{self, BufRead, BufWriter, Write};
use std::time::Instant;

/// Pre-serialized compact MCP `tools` array with static annotations & defaults (zero AST allocs per `tools/list`).
const TOOLS_LIST_JSON: &str = concat!(
    r#"[{"name":"apply_edits","description":"Atomic multi-file/multi-hunk edits in pure Rust (<1 ms). Supports create/overwrite, BOM/CRLF preservation, 1-based line bounds, bestEffort, dryRun, diff, and parallel compact verify.","annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false},"inputSchema":{"type":"object","required":["edits"],"properties":{"cwd":{"type":"string"},"bestEffort":{"type":"boolean","default":false},"dryRun":{"type":"boolean","default":false},"diff":{"type":"boolean","default":false},"verify":{"type":"string"},"verifyCmds":{"type":"array","items":{"type":"string"}},"compactVerify":{"type":"boolean","default":true},"verifyTimeoutSec":{"type":"integer","default":60},"maxVerifyChars":{"type":"integer","default":4000},"edits":{"type":"array","items":{"type":"object","required":["path"],"properties":{"path":{"type":"string"},"create":{"type":"string"},"overwrite":{"type":"boolean","default":false},"hunks":{"type":"array","items":{"type":"object","required":["target","replacement"],"properties":{"target":{"type":"string"},"replacement":{"type":"string"},"startLine":{"type":"integer"},"endLine":{"type":"integer"},"replaceAll":{"type":"boolean","default":false}}}}}}}}}},"#,
    r#"{"name":"quick_outline","description":"Parallel RAM-cached Rust symbol/section outline for up to 40 files (Rust/TS/JS/Py/Go/C/PS1/MD/JSON/YAML/TOML/CSS) before ranged read_file.","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","required":["paths"],"properties":{"cwd":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}},"maxChars":{"type":"integer","default":8500}}}},"#,
    r#"{"name":"read_slices","description":"Batch RAM-cached symbol outlines and tiny targeted line slices ('path:start-end,s2-e2') in one sub-millisecond Rust call.","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"cwd":{"type":"string"},"outlines":{"type":"array","items":{"type":"string"}},"lineRanges":{"type":"array","items":{"type":"string"}},"maxChars":{"type":"integer","default":8500}}}},"#,
    r#"{"name":"fast_fs","description":"Native Windows NT API filesystem ops with zero process spawn: scan (NtQueryDirectoryFileEx), rm (POSIX delete with safety guard), clone (zero-write NTFS hardlink), stat.","annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false},"inputSchema":{"type":"object","required":["action","path"],"properties":{"action":{"type":"string","enum":["scan","rm","clone","stat"]},"path":{"type":"string"},"cwd":{"type":"string"},"dst":{"type":"string"},"threads":{"type":"integer"}}}},"#,
    r#"{"name":"explore","description":"Compound 1-call codebase explorer (replaces 3-4 calls): native NT walk + parallel multi-pattern search ('a|b', escape '\\|') + contextLines/pathFilter + RAM-cached outlines.","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"cwd":{"type":"string"},"path":{"type":"string"},"query":{"type":"string"},"ignoreCase":{"type":"boolean","default":true},"exts":{"type":"array","items":{"type":"string"}},"pathFilter":{"type":"string"},"contextLines":{"type":"integer","default":0},"maxDepth":{"type":"integer","default":5},"maxFiles":{"type":"integer","default":30},"withOutlines":{"type":"boolean","default":true},"maxChars":{"type":"integer","default":8500}}}}]"#
);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FastFsArgs {
    action: String,
    path: String,
    cwd: Option<String>,
    dst: Option<String>,
    threads: Option<usize>,
}

fn execute_fast_fs(args: FastFsArgs) -> Result<String, String> {
    let (t0, threads, target) = (
        Instant::now(),
        args.threads.unwrap_or_else(default_threads).clamp(1, 16),
        resolve_path(args.cwd.as_deref(), &args.path),
    );
    let ms = || t0.elapsed().as_secs_f64() * 1000.0;
    match args.action.as_str() {
        "scan" => {
            let st = fast_scan_dir(&target, threads).map_err(|e| format!("scan {}: {e}", target.display()))?;
            Ok(format!("fast_fs scan {}\nFiles: {} | Folders: {} | Size: {} (on disk: {}) | Errors: {} | Elapsed: {:.2} ms",
                target.display(), st.files, st.dirs, fmt_bytes(st.bytes), fmt_bytes(st.alloc_bytes), st.errors, ms()))
        }
        "rm" => {
            let safe = validate_safe_delete_target(&target)?;
            let display = safe.display.clone();
            let st = turbo_delete(safe, threads).map_err(|e| format!("rm {display}: {e}"))?;
            Ok(format!("fast_fs rm {display} (POSIX delete)\nDeleted files: {} | dirs: {} | Errors: {} | Elapsed: {:.2} ms",
                st.files_deleted, st.dirs_deleted, st.errors, ms()))
        }
        "clone" => {
            let dst = resolve_path(args.cwd.as_deref(), args.dst.as_deref().ok_or_else(|| "clone action requires `dst`".to_string())?);
            let st = cas_clone_dir(&target, &dst, threads).map_err(|e| format!("clone {} -> {}: {e}", target.display(), dst.display()))?;
            Ok(format!("fast_fs clone {} -> {}\nHardlinked: {} ({} zero-write) | Copied: {} ({}) | Dirs: {} | Errors: {} | Elapsed: {:.2} ms",
                target.display(), dst.display(), st.files_hardlinked, fmt_bytes(st.bytes_saved_zero_write),
                st.files_copied, fmt_bytes(st.bytes_copied), st.dirs_created, st.errors, ms()))
        }
        "stat" => {
            let (attrs, size, _) = fast_file_stat(&target).ok_or_else(|| format!("stat {}: not found or unreadable", target.display()))?;
            let kind = match (attrs & FILE_ATTR_DIR != 0, attrs & FILE_ATTR_REPARSE != 0) {
                (true, true) => "reparse_dir", (true, false) => "dir",
                (false, true) => "reparse_file", (false, false) => "file",
            };
            Ok(format!("fast_fs stat {}: kind={kind} size={} ({size} B) readonly={} elapsed={:.2} ms",
                target.display(), fmt_bytes(size), (attrs & FILE_ATTR_READONLY) != 0, ms()))
        }
        other => Err(format!("unknown fast_fs action '{other}' (use scan|rm|clone|stat)")),
    }
}

pub fn dispatch_tool(name: &str, args: Value) -> Result<String, String> {
    let args = if args.is_null() { Value::Object(Default::default()) } else { args };
    match name {
        "apply_edits" => execute_apply_edits(serde_json::from_value::<ApplyEditsArgs>(args).map_err(|e| format!("invalid apply_edits args: {e}"))?),
        "quick_outline" => execute_quick_outline(serde_json::from_value::<QuickOutlineArgs>(args).map_err(|e| format!("invalid quick_outline args: {e}"))?),
        "read_slices" => execute_read_slices(serde_json::from_value::<ReadSlicesArgs>(args).map_err(|e| format!("invalid read_slices args: {e}"))?),
        "fast_fs" => execute_fast_fs(serde_json::from_value::<FastFsArgs>(args).map_err(|e| format!("invalid fast_fs args: {e}"))?),
        "explore" => execute_explore(serde_json::from_value::<ExploreArgs>(args).map_err(|e| format!("invalid explore args: {e}"))?),
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn negotiate_protocol(params: Option<&Value>) -> &'static str {
    let req_ver = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or("2024-11-05");
    if req_ver >= "2025-03-26" { "2025-03-26" } else { "2024-11-05" }
}

pub fn run_mcp_server() {
    let (stdin, stdout) = (io::stdin(), io::stdout());
    let (mut reader, mut out) = (stdin.lock(), BufWriter::with_capacity(16_384, stdout.lock()));
    let mut line = String::with_capacity(4096);

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let mut req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("Parse error: {e}");
                let ok = write!(out, r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32700,"message":"#)
                    .and_then(|_| serde_json::to_writer(&mut out, &msg).map_err(io::Error::other))
                    .and_then(|_| writeln!(out, "}}}}"));
                if ok.is_err() || out.flush().is_err() { break; }
                continue;
            }
        };

        let Some(obj) = req.as_object_mut() else { continue; };
        let Some(id) = obj.remove("id") else { continue; };
        let method = obj.remove("method").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();

        let write_ok = match method.as_str() {
            "tools/list" => writeln!(out, r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":{TOOLS_LIST_JSON}}}}}"#),
            "ping" => writeln!(out, r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#),
            "initialize" => {
                let proto = negotiate_protocol(obj.get("params"));
                writeln!(
                    out,
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"{proto}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"agy-turbo","version":"{}"}}}}}}"#,
                    env!("CARGO_PKG_VERSION")
                )
            }
            "tools/call" => {
                let mut params = obj.remove("params").unwrap_or(Value::Null);
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                let tool_args = params.get_mut("arguments").map(Value::take).unwrap_or(Value::Null);
                let (text, is_err) = match dispatch_tool(&tool_name, tool_args) {
                    Ok(t) => (t, false),
                    Err(e) => (e, true),
                };
                write!(out, r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":"#)
                    .and_then(|_| serde_json::to_writer(&mut out, &text).map_err(io::Error::other))
                    .and_then(|_| writeln!(out, r#"}}],"isError":{is_err}}}}}"#))
            }
            _ => {
                let msg = format!("Method not found: {method}");
                write!(out, r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"#)
                    .and_then(|_| serde_json::to_writer(&mut out, &msg).map_err(io::Error::other))
                    .and_then(|_| writeln!(out, "}}}}"))
            }
        };
        if write_ok.is_err() || out.flush().is_err() { break; }
    }
}
