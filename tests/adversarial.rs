//! Comprehensive end-to-end adversarial test suite driving the compiled `agy-turbo` binary.
//! Tests JSON-RPC resilience, >350 KB pipe-deadlock immunity, atomic writes & rollback,
//! duplicate-path rejection, EOL/Unicode edge cases, same-size cache invalidation,
//! hardened delete safety guard (including junction non-descent), and deterministic snapshot.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_agy-turbo")
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("agy_adv_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TempDir {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn start() -> Self {
        let mut child = Command::new(bin_path())
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn agy-turbo mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut c = Self { child, stdin, stdout, next_id: 1 };
        let init = c.request("initialize", json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}));
        assert_eq!(init["result"]["serverInfo"]["name"], "agy-turbo");
        c.notify("notifications/initialized", json!({}));
        c
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").expect("write stdin");
        self.stdin.flush().expect("flush stdin");
    }

    fn read_resp(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read stdout");
        serde_json::from_str(line.trim()).expect("valid json response")
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send_raw(&json!({"jsonrpc":"2.0","method":method,"params":params}).to_string());
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string());
        let resp = self.read_resp();
        assert_eq!(resp["id"], id);
        resp
    }

    fn call_tool(&mut self, name: &str, args: Value) -> (bool, String) {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        let is_err = r["result"]["isError"].as_bool().unwrap_or(true);
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
        (!is_err, text)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

#[test]
fn jsonrpc_protocol_resilience_and_null_arguments() {
    let mut c = McpClient::start();
    c.send_raw("{not valid json");
    let err = c.read_resp();
    assert_eq!(err["error"]["code"], -32700);

    let unk = c.request("nonexistent/method", json!({}));
    assert_eq!(unk["error"]["code"], -32601);

    c.send_raw("");
    c.notify("notifications/cancelled", json!({}));
    let ping = c.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let list = c.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array().expect("tools array")
        .iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["apply_edits", "quick_outline", "read_slices", "fast_fs", "explore"]);

    let (ok, txt) = c.call_tool("explore", Value::Null);
    assert!(ok, "explore with null args should succeed, got: {txt}");
}

#[test]
fn verify_pipe_deadlock_immunity_over_350kb_stdout_and_stderr() {
    let tmp = TempDir::new("pipe");
    let mut c = McpClient::start();
    let t0 = Instant::now();
    let cmd = "powershell -NoProfile -Command \"[Console]::Out.Write('A'*200000); [Console]::Error.Write('E'*150000)\"";
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "probe.txt", "create": "ok\n", "overwrite": true}],
        "verify": cmd,
        "verifyTimeoutSec": 8
    }));
    assert!(ok, "apply_edits failed: {txt}");
    assert!(txt.contains("PASS"), "verify should PASS without pipe deadlock, got: {txt}");
    assert!(t0.elapsed().as_secs() < 6, "pipe drain took too long: {:?}", t0.elapsed());
}

#[test]
fn atomic_edits_duplicate_paths_eol_and_trailing_newline_bounds() {
    let tmp = TempDir::new("edits");
    let f1 = tmp.path().join("crlf.txt");
    let f2 = tmp.path().join("mixed.txt");
    fs::write(&f1, "line1\r\nline2\r\n").unwrap();
    fs::write(&f2, "a\nb\nc\nd\r\ne\nf\n").unwrap();

    let mut c = McpClient::start();

    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [
            {"path": "crlf.txt", "hunks": [{"target": "line1", "replacement": "X"}]},
            {"path": "./sub/../crlf.txt", "hunks": [{"target": "line2", "replacement": "Y"}]}
        ]
    }));
    assert!(!ok && txt.contains("duplicate"), "expected duplicate rejection, got: {txt}");
    assert_eq!(fs::read_to_string(&f1).unwrap(), "line1\r\nline2\r\n");

    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "diff": true,
        "edits": [
            {"path": "crlf.txt", "hunks": [{"target": "line2", "replacement": "привет 🚀", "startLine": 2, "endLine": 2}]},
            {"path": "mixed.txt", "hunks": [{"target": "c", "replacement": "C_NEW"}]}
        ]
    }));
    assert!(ok, "edit failed: {txt}");
    assert_eq!(fs::read_to_string(&f1).unwrap(), "line1\r\nпривет 🚀\r\n");
    let m = fs::read_to_string(&f2).unwrap();
    assert!(!m.contains("\r\n"), "dominant LF file should stay LF, got: {m:?}");
    assert!(m.contains("C_NEW"));
}

#[test]
fn cache_display_header_and_same_size_invalidation() {
    let tmp = TempDir::new("cache");
    let f = tmp.path().join("mod.rs");
    fs::write(&f, "pub fn alpha_one() {}\n").unwrap();

    let mut c = McpClient::start();
    let (ok, t1) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["mod.rs"]}));
    assert!(ok && t1.contains("## mod.rs") && t1.contains("alpha_one"));

    let (ok, t2) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["./mod.rs"]}));
    assert!(ok && t2.contains("(1 cached)") && t2.contains("## ./mod.rs"), "got: {t2}");

    let (ok, _) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "mod.rs", "hunks": [{"target": "alpha_one", "replacement": "omega_two"}]}]
    }));
    assert!(ok);

    let (ok, t3) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["mod.rs"]}));
    assert!(ok && t3.contains("omega_two") && !t3.contains("alpha_one"), "stale cache! got: {t3}");
}

#[test]
fn explore_cyrillic_ci_binary_skip_and_read_slices_short_filename() {
    let tmp = TempDir::new("exp");
    fs::write(tmp.path().join("a"), "Первая строка\nОшибка сети\nТретья строка\n").unwrap();
    fs::write(tmp.path().join("code.rs"), "pub fn Run_Engine() {}\n").unwrap();
    fs::write(tmp.path().join("bin.dat"), b"\x00\x01\x02Run_Engine\x00").unwrap();

    let mut c = McpClient::start();
    let (ok, exp) = c.call_tool("explore", json!({
        "cwd": tmp.path(),
        "query": "ошибка|run_engine",
        "ignoreCase": true,
        "withOutlines": true
    }));
    assert!(ok, "explore failed: {exp}");
    assert!(exp.contains("a ("), "should find Cyrillic CI match in `a`: {exp}");
    assert!(exp.contains("code.rs"), "should find ASCII CI match in `code.rs`: {exp}");
    assert!(!exp.contains("bin.dat"), "must skip NUL binary file: {exp}");

    let full_spec = format!("{}:1", tmp.path().join("a").display());
    let (ok, sl) = c.call_tool("read_slices", json!({
        "cwd": tmp.path(),
        "lineRanges": ["a:2-3", full_spec]
    }));
    assert!(ok && sl.contains("2: Ошибка сети") && sl.contains("1: Первая строка"), "got: {sl}");
}

#[test]
fn fast_fs_guard_blocks_system32_and_deletes_junction_without_descending() {
    let tmp = TempDir::new("fs");
    let mut c = McpClient::start();

    for bad in [r"C:\", r"C:\Windows", r"C:\Windows\System32", r"C:\Program Files", r"\\.\C:"] {
        let (ok, msg) = c.call_tool("fast_fs", json!({"action": "rm", "path": bad}));
        assert!(!ok && msg.contains("BLOCKED"), "path {bad} MUST be blocked, got: {msg}");
    }

    let victim = tmp.path().join("victim");
    let safe_target = tmp.path().join("safe_target");
    fs::create_dir_all(victim.join("nested")).unwrap();
    fs::create_dir_all(&safe_target).unwrap();
    let precious = safe_target.join("keep.txt");
    fs::write(&precious, "DO NOT DELETE").unwrap();

    let ro_file = victim.join("nested").join("readonly.txt");
    fs::write(&ro_file, "readonly data").unwrap();
    let mut perms = fs::metadata(&ro_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro_file, perms).unwrap();

    let junc = victim.join("link_to_safe");
    let mk = Command::new("cmd").args(["/C", "mklink", "/J", &junc.to_string_lossy(), &safe_target.to_string_lossy()]).output().unwrap();
    assert!(mk.status.success(), "mklink /J failed");

    let cloned = tmp.path().join("cloned");
    let (ok, cl) = c.call_tool("fast_fs", json!({"action": "clone", "path": victim, "dst": cloned}));
    assert!(ok && cl.contains("Hardlinked: 1"), "clone failed: {cl}");
    let (ok, sc) = c.call_tool("fast_fs", json!({"action": "scan", "path": cloned}));
    assert!(ok && sc.contains("Files: 1"), "scan failed: {sc}");

    let single = tmp.path().join("one.txt");
    fs::write(&single, "bye").unwrap();
    let (ok, rm1) = c.call_tool("fast_fs", json!({"action": "rm", "path": single}));
    assert!(ok && rm1.contains("Deleted files: 1") && !single.exists(), "single file rm failed: {rm1}");

    let (ok, rm2) = c.call_tool("fast_fs", json!({"action": "rm", "path": victim}));
    assert!(ok && !victim.exists(), "victim dir rm failed: {rm2}");
    assert_eq!(fs::read_to_string(&precious).unwrap(), "DO NOT DELETE", "junction target MUST remain intact!");
}

#[test]
fn snapshot_hook_deterministic_and_empty_safe() {
    let mut ch = Command::new(bin_path()).arg("snapshot").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    ch.stdin.as_mut().unwrap().write_all(b"{}").unwrap();
    let out = ch.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");

    let tmp = TempDir::new("snap");
    let sub = tmp.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    for name in ["z.txt", "a.txt", "m.txt", "b.txt", "k.txt", "c.txt", "d.txt", "e.txt"] {
        fs::write(sub.join(name), "x").unwrap();
    }
    let payload = json!({"workspacePaths": [tmp.path()]}).to_string();
    let run_snap = || {
        let mut p = Command::new(bin_path()).arg("snapshot").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        p.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
        String::from_utf8(p.wait_with_output().unwrap().stdout).unwrap()
    };
    let s1 = run_snap();
    let s2 = run_snap();
    assert_eq!(s1, s2, "snapshot must be 100% deterministic");
    let parsed: Value = serde_json::from_str(&s1).unwrap();
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg.contains("a.txt, b.txt, c.txt, d.txt, e.txt, k.txt"), "must sort before take(6): {msg}");
}

#[test]
fn rm_root_junction_unlinks_only_link_and_blocks_forward_slash_device_paths() {
    let tmp = TempDir::new("jroot");
    let mut c = McpClient::start();

    for bad in ["//./C:", "//?/C:/Windows", "//server/share"] {
        let (ok, msg) = c.call_tool("fast_fs", json!({"action": "rm", "path": bad}));
        assert!(!ok && msg.contains("BLOCKED"), "forward-slash device/UNC path {bad} MUST be blocked: {msg}");
    }

    let precious_dir = tmp.path().join("precious_dir");
    fs::create_dir_all(&precious_dir).unwrap();
    let keep = precious_dir.join("keep.txt");
    fs::write(&keep, "SURVIVE").unwrap();

    let link_root = tmp.path().join("link_root");
    let mk = Command::new("cmd").args(["/C", "mklink", "/J", &link_root.to_string_lossy(), &precious_dir.to_string_lossy()]).output().unwrap();
    assert!(mk.status.success(), "mklink /J failed");

    let (ok, st) = c.call_tool("fast_fs", json!({"action": "stat", "path": link_root}));
    assert!(ok && st.contains("kind=reparse_dir"), "expected reparse_dir stat, got: {st}");

    let (ok, msg) = c.call_tool("fast_fs", json!({"action": "rm", "path": link_root}));
    assert!(ok, "rm on root junction failed: {msg}");
    assert!(!link_root.exists(), "junction itself should be removed");
    assert_eq!(fs::read_to_string(&keep).unwrap(), "SURVIVE", "root junction target MUST NOT be deleted!");
}

#[test]
fn clone_blocks_self_and_descendant_destination() {
    let tmp = TempDir::new("clone_guard");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), "hello").unwrap();

    let mut c = McpClient::start();
    let (ok1, m1) = c.call_tool("fast_fs", json!({"action": "clone", "path": src, "dst": src}));
    assert!(!ok1 && m1.contains("BLOCKED"), "self clone must be blocked: {m1}");

    let nested = src.join("sub").join("backup");
    let (ok2, m2) = c.call_tool("fast_fs", json!({"action": "clone", "path": src, "dst": nested}));
    assert!(!ok2 && m2.contains("BLOCKED"), "descendant clone must be blocked: {m2}");
    assert!(!nested.exists(), "nested dir must not be created when blocked");
}

#[test]
fn verify_timeout_kills_grandchild_tree_without_pipe_hang() {
    let tmp = TempDir::new("jobkill");
    let mut c = McpClient::start();
    let t0 = Instant::now();
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "t.txt", "create": "hi\n", "overwrite": true}],
        "verify": "ping -n 60 127.0.0.1",
        "verifyTimeoutSec": 2
    }));
    let elapsed = t0.elapsed().as_secs_f64();
    assert!(ok && txt.contains("TIMEOUT"), "expected TIMEOUT, got: {txt}");
    assert!(elapsed < 4.5, "JobGuard failed to kill grandchild tree quickly: {elapsed:.2}s");
}

#[test]
fn explore_unicode_ci_crlf_exact_lines_and_empty_exts() {
    let tmp = TempDir::new("ucrlf");
    let mut content = String::new();
    for i in 1..=12 {
        if i == 10 { content.push_str("Строка Десять Ошибка Сети\r\n"); }
        else { content.push_str(&format!("Обычная строка номер {i}\r\n")); }
    }
    fs::write(tmp.path().join("ru_crlf.txt"), &content).unwrap();

    let mut c = McpClient::start();
    let (ok, exp) = c.call_tool("explore", json!({
        "cwd": tmp.path(),
        "query": "ошибка",
        "ignoreCase": true,
        "exts": []
    }));
    assert!(ok, "explore failed: {exp}");
    assert!(exp.contains("L10: Строка Десять Ошибка Сети"), "Unicode CI on CRLF drifted! got: {exp}");
}

#[test]
fn apply_edits_strict_rollback_per_hunk_diff_and_guards() {
    let tmp = TempDir::new("rollback");
    let f1 = tmp.path().join("first.txt");
    let f2 = tmp.path().join("locked.txt");
    let dir = tmp.path().join("subdir");
    fs::create_dir_all(&dir).unwrap();
    fs::write(&f1, "orig_1\n").unwrap();
    fs::write(&f2, "orig_2\n").unwrap();

    // Make f2 read-only so MoveFileExW replace fails at commit time
    let mut perms = fs::metadata(&f2).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&f2, perms).unwrap();

    let mut c = McpClient::start();
    let (ok, err) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [
            {"path": "first.txt", "hunks": [{"target": "orig_1", "replacement": "MUTATED"}]},
            {"path": "locked.txt", "hunks": [{"target": "orig_2", "replacement": "MUTATED"}]}
        ]
    }));
    // Restore permissions before assertions so TempDir cleanup succeeds
    let mut p2 = fs::metadata(&f2).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    p2.set_readonly(false);
    fs::set_permissions(&f2, p2).unwrap();

    assert!(!ok && err.contains("rolled back 1 file(s)"), "expected strict rollback, got: ok={ok} err={err}");
    assert_eq!(fs::read_to_string(&f1).unwrap(), "orig_1\n", "first.txt MUST be rolled back!");

    // Guard: create on existing directory & startLine > file length
    let (ok_d, ed) = c.call_tool("apply_edits", json!({"cwd": tmp.path(), "edits": [{"path": "subdir", "create": "x", "overwrite": true}]}));
    assert!(!ok_d && ed.contains("directory"), "expected directory guard: {ed}");
    let (ok_s, es) = c.call_tool("apply_edits", json!({"cwd": tmp.path(), "edits": [{"path": "first.txt", "hunks": [{"target": "orig_1", "replacement": "x", "startLine": 99}]}]}));
    assert!(!ok_s && es.contains("exceeds file length"), "expected startLine bound error: {es}");

    // Per-hunk diff on 60-line file editing L3 and L55 must emit 2 separate @@ hunks without dumping middle lines
    let multi = tmp.path().join("multi.rs");
    let body: String = (1..=60).map(|i| format!("let v{i} = {i};\n")).collect();
    fs::write(&multi, body).unwrap();
    let (ok_m, dm) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(), "diff": true, "dryRun": true,
        "edits": [{"path": "multi.rs", "hunks": [
            {"target": "let v3 = 3;", "replacement": "let v3 = 300;"},
            {"target": "let v55 = 55;", "replacement": "let v55 = 5500;"}
        ]}]
    }));
    assert!(ok_m && dm.matches("@@ -").count() == 2 && !dm.contains("let v30 = 30;"), "bad per-hunk diff: {dm}");
}

#[test]
fn read_slices_streams_large_file_and_outline_guards_binary() {
    let tmp = TempDir::new("large");
    let big = tmp.path().join("huge.log");
    let mut data = String::with_capacity(650_000);
    for i in 1..=10_000 { data.push_str(&format!("entry_line_{i:05}_padding_padding_padding_padding_padding_end\n")); }
    fs::write(&big, &data).unwrap();
    fs::write(tmp.path().join("raw.bin"), b"\x00\x01\x02fn fake() {}\x00").unwrap();

    let mut c = McpClient::start();
    let (ok, sl) = c.call_tool("read_slices", json!({"cwd": tmp.path(), "lineRanges": ["huge.log:2,5000"]}));
    assert!(ok && sl.contains("2: entry_line_00002") && sl.contains("5000: entry_line_05000"), "large slice failed: {sl}");

    let (ok, ol) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["raw.bin"]}));
    assert!(ok && ol.contains("binary/non-UTF8"), "binary outline guard failed: {ol}");
}

#[test]
fn snapshot_finds_manifest_beyond_28_top_level_dirs() {
    let tmp = TempDir::new("snap35");
    for i in 0..35 { fs::create_dir_all(tmp.path().join(format!("dir_{i:02}"))).unwrap(); }
    fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

    let payload = json!({"workspacePaths": [tmp.path()]}).to_string();
    let mut p = Command::new(bin_path()).arg("snapshot").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    p.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = String::from_utf8(p.wait_with_output().unwrap().stdout).unwrap();
    assert!(out.contains("Project: Cargo.toml"), "manifest missed when >28 dirs exist: {out}");
}

#[test]
fn avx2_search_boundaries_1byte_repeat_and_l1_tiled_line_numbers() {
    let tmp = TempDir::new("avx2");
    // Build >22 KB file so L1-tiled multi-pattern path engages, with matches at L1, L5, and L420
    let mut text = String::from("z_at_start\n");
    for i in 2..=450 {
        if i == 5 { text.push_str("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxAbA_boundary_31_32_33\n"); }
        else if i == 420 { text.push_str("tail_marker_ZZZZ_near_end_of_large_tiled_file_ok\n"); }
        else { text.push_str(&format!("filler_line_{i:04}_0123456789abcdef0123456789abcdef\n")); }
    }
    fs::write(tmp.path().join("tiled.txt"), &text).unwrap();

    let mut c = McpClient::start();
    let (ok, r1) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "aba|zzzz", "ignoreCase": true, "withOutlines": false}));
    assert!(ok && r1.contains("L5: ") && r1.contains("L420: "), "tiled AVX2 line numbers wrong: {r1}");

    let (ok, r2) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "Z", "ignoreCase": true, "withOutlines": false}));
    assert!(ok && r2.contains("L1: z_at_start"), "1-byte AVX2 CI match failed: {r2}");
}

#[test]
fn verify_stdin_isolated_detached_child_no_hang_and_quoted_cmd_path() {
    let tmp = TempDir::new("vproc");
    let mut c = McpClient::start();

    // (a) Child reading stdin must get immediate EOF and never hijack next MCP ping
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "a.txt", "create": "1\n", "overwrite": true}],
        "verify": "powershell -NoProfile -Command \"$x=[Console]::In.ReadToEnd(); Write-Output ('EOF:' + $x.Length)\"",
        "verifyTimeoutSec": 8
    }));
    assert!(ok && txt.contains("PASS") && txt.contains("EOF:0"), "stdin not isolated: {txt}");
    assert_eq!(c.request("ping", json!({}))["result"], json!({}));

    // (b) Detached grandchild inheriting stdout/stderr must NOT hang pipe join after parent exits 0
    let t0 = Instant::now();
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "b.txt", "create": "2\n", "overwrite": true}],
        "verify": "start /b ping -n 60 127.0.0.1 >nul & echo DONE",
        "verifyTimeoutSec": 8
    }));
    assert!(ok && txt.contains("PASS"), "detached child verify failed: {txt}");
    assert!(t0.elapsed().as_secs_f64() < 4.0, "detached child caused pipe hang: {:?}", t0.elapsed());

    // (c) Quoted executable with spaces + quoted arg must not fail under cmd /D /S /C
    let spaced_dir = tmp.path().join("Dir With Spaces");
    fs::create_dir_all(&spaced_dir).unwrap();
    let copied_bin = spaced_dir.join("agy-turbo.exe");
    fs::copy(bin_path(), &copied_bin).unwrap();
    let quoted_cmd = format!("\"{}\" \"--version\"", copied_bin.display());
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "c.txt", "create": "3\n", "overwrite": true}],
        "verify": quoted_cmd,
        "verifyTimeoutSec": 8
    }));
    assert!(ok && txt.contains("PASS") && txt.contains("agy-turbo "), "quoted cmd failed: {txt}");

    // (d) --help returns exit 0 and mentions update
    let help = Command::new(bin_path()).arg("--help").output().unwrap();
    assert!(help.status.success(), "--help must exit 0");
    assert!(String::from_utf8_lossy(&help.stdout).contains("update"));
}

#[test]
fn rollback_preserves_non_utf8_bytes_cleans_dirs_bom_and_concurrent_reader_posix_replace() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("rb2");
    let u16_path = tmp.path().join("u16.bin");
    let orig_u16: Vec<u8> = vec![0xFF, 0xFE, b'H', 0, b'i', 0];
    fs::write(&u16_path, &orig_u16).unwrap();

    let ro = tmp.path().join("ro.txt");
    fs::write(&ro, "locked\n").unwrap();
    let mut perms = fs::metadata(&ro).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro, perms).unwrap();

    let mut c = McpClient::start();
    let (ok, err) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [
            {"path": "u16.bin", "create": "overwritten\n", "overwrite": true},
            {"path": "fresh_dir/sub/new.txt", "create": "temp\n"},
            {"path": "ro.txt", "hunks": [{"target": "locked", "replacement": "fail"}]}
        ]
    }));
    let mut p2 = fs::metadata(&ro).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    p2.set_readonly(false);
    fs::set_permissions(&ro, p2).unwrap();

    assert!(!ok && err.contains("rolled back 2 file(s)"), "expected rollback of 2 files: {err}");
    assert_eq!(fs::read(&u16_path).unwrap(), orig_u16, "UTF-16 file MUST be restored byte-exact, not deleted!");
    assert!(!tmp.path().join("fresh_dir").exists(), "empty created parent dirs must be cleaned on rollback");

    // UTF-8 BOM + CRLF preservation on line 1 edit
    let bom_f = tmp.path().join("bom.ps1");
    fs::write(&bom_f, b"\xEF\xBB\xBFWrite-Host 'old'\r\nWrite-Host 'keep'\r\n").unwrap();
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "bom.ps1", "hunks": [{"target": "Write-Host 'old'", "replacement": "Write-Host 'new'"}]}]
    }));
    assert!(ok, "bom edit failed: {txt}");
    assert_eq!(fs::read(&bom_f).unwrap(), b"\xEF\xBB\xBFWrite-Host 'new'\r\nWrite-Host 'keep'\r\n");

    // POSIX FileRenameInformationEx succeeds while concurrent reader holds dst with FILE_SHARE_READ|WRITE|DELETE
    let live = tmp.path().join("live.rs");
    fs::write(&live, "fn old_fn() {}\n").unwrap();
    let _reader = fs::OpenOptions::new().read(true).share_mode(0x07).open(&live).unwrap();
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "live.rs", "hunks": [{"target": "old_fn", "replacement": "new_fn"}]}]
    }));
    assert!(ok, "POSIX replace failed with concurrent reader: {txt}");
    assert_eq!(fs::read_to_string(&live).unwrap(), "fn new_fn() {}\n");
}

#[test]
fn snapshot_relative_hook_with_spaces_ampersand_and_update_banner() {
    let tmp = TempDir::new("hook");
    let plugin_root = tmp.path().join("John Doe & Co");
    let bin_dir = plugin_root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::copy(bin_path(), bin_dir.join("agy-turbo.exe")).unwrap();

    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

    let cache = tmp.path().join("update-cache.json");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    fs::write(&cache, json!({"checked": now, "latest": "v9.9.9"}).to_string()).unwrap();

    // Run relative hook path from plugin root containing spaces & `&`, with empty first workspacePath
    let payload = json!({"workspacePaths": ["", ws]}).to_string();
    let mut ch = Command::new("cmd")
        .args(["/D", "/C", r"bin\agy-turbo.exe snapshot"])
        .current_dir(&plugin_root)
        .env("AGY_TURBO_UPDATE_CACHE", &cache)
        .stdin(Stdio::piped()).stdout(Stdio::piped())
        .spawn().unwrap();
    ch.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = ch.wait_with_output().unwrap();
    assert!(out.status.success(), "relative snapshot hook failed");
    let s = String::from_utf8(out.stdout).unwrap();
    assert!(s.contains("Project: Cargo.toml"), "empty workspacePath fallback broken: {s}");
    assert!(s.contains("v9.9.9 available"), "update banner missing: {s}");

    // AGY_TURBO_NO_UPDATE_CHECK=1 suppresses banner
    let mut ch2 = Command::new(bin_path())
        .arg("snapshot")
        .env("AGY_TURBO_UPDATE_CACHE", &cache)
        .env("AGY_TURBO_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped()).stdout(Stdio::piped())
        .spawn().unwrap();
    ch2.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    let s2 = String::from_utf8(ch2.wait_with_output().unwrap().stdout).unwrap();
    assert!(!s2.contains("v9.9.9"), "opt-out env failed to suppress banner: {s2}");
}

#[test]
fn mcp_strict_args_snake_case_aliases_and_2025_03_26_negotiation() {
    let tmp = TempDir::new("mcp25");
    let f = tmp.path().join("t.txt");
    fs::write(&f, "orig\n").unwrap();

    // Negotiate 2025-03-26 on fresh client
    let mut child = Command::new(bin_path()).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let init: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let _ = child.kill(); let _ = child.wait();

    let mut c = McpClient::start();
    let list = c.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let explore = tools.iter().find(|t| t["name"] == "explore").unwrap();
    assert_eq!(explore["annotations"]["readOnlyHint"], true);
    let apply = tools.iter().find(|t| t["name"] == "apply_edits").unwrap();
    assert_eq!(apply["annotations"]["destructiveHint"], true);

    // snake_case dry_run: true MUST NOT write to disk
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "dry_run": true,
        "edits": [{"path": "t.txt", "hunks": [{"target": "orig", "replacement": "MUTATED"}]}]
    }));
    assert!(ok && txt.contains("Dry-run"), "snake_case dry_run failed: {txt}");
    assert_eq!(fs::read_to_string(&f).unwrap(), "orig\n", "dry_run wrote to disk!");

    // Unknown typo field MUST fail with isError: true
    let (ok, err) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "dryRunn": true,
        "edits": [{"path": "t.txt", "hunks": [{"target": "orig", "replacement": "X"}]}]
    }));
    assert!(!ok && err.contains("unknown field"), "typo arg must be rejected: {err}");

    let (ok, err) = c.call_tool("explore", json!({"cwd": tmp.path(), "pattern": "orig"}));
    assert!(!ok && err.contains("unknown field"), "unknown explore arg must be rejected: {err}");
}

#[test]
fn clone_guard_blocks_dotdot_reclone_preserves_third_snapshot_and_rm_guards() {
    let tmp = TempDir::new("fs2");
    let a = tmp.path().join("A");
    let b = tmp.path().join("B");
    let c_dir = tmp.path().join("C");
    fs::create_dir_all(&a).unwrap();
    fs::write(a.join("f.txt"), "v1").unwrap();

    let mut c = McpClient::start();
    // Missing parent .. traversal back into source MUST be blocked
    let sneaky = a.join("missing").join("..").join("inside");
    let (ok, msg) = c.call_tool("fast_fs", json!({"action": "clone", "path": a, "dst": sneaky}));
    assert!(!ok && msg.contains("BLOCKED"), "dotdot self-clone bypass not blocked: {msg}");

    // Clone A -> B, clone B -> C, update A to v2, re-clone A -> B: C MUST stay v1!
    let (ok, m) = c.call_tool("fast_fs", json!({"action": "clone", "path": a, "dst": b}));
    assert!(ok && m.contains("Errors: 0"), "clone A->B failed: {m}");
    let (ok, m) = c.call_tool("fast_fs", json!({"action": "clone", "path": b, "dst": c_dir}));
    assert!(ok && m.contains("Errors: 0"), "clone B->C failed: {m}");

    // Replace A/f.txt with a new file (new inode) containing "v2"
    fs::remove_file(a.join("f.txt")).unwrap();
    fs::write(a.join("f.txt"), "v2").unwrap();

    let (ok, m) = c.call_tool("fast_fs", json!({"action": "clone", "path": a, "dst": b}));
    assert!(ok && m.contains("Errors: 0"), "re-clone A->B failed: {m}");
    assert_eq!(fs::read_to_string(b.join("f.txt")).unwrap(), "v2");
    assert_eq!(fs::read_to_string(c_dir.join("f.txt")).unwrap(), "v1", "re-clone corrupted 3rd hardlink snapshot C!");

    // Idempotent second clone A -> B (same FileId) -> Errors: 0
    let (ok, m) = c.call_tool("fast_fs", json!({"action": "clone", "path": a, "dst": b}));
    assert!(ok && m.contains("Errors: 0"), "idempotent re-clone failed: {m}");

    // Hardened rm blocks system subtrees, system junctions, ADS on user root, and embedded NUL
    let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into());
    for bad in [
        r"C:\$Recycle.Bin\sub".to_string(),
        r"C:\Users\All Users".to_string(),
        format!(r"{profile}\Desktop::$INDEX_ALLOCATION"),
        format!("{}\0evil", tmp.path().display()),
    ] {
        let (ok, msg) = c.call_tool("fast_fs", json!({"action": "rm", "path": bad}));
        assert!(!ok && (msg.contains("BLOCKED") || msg.contains("cannot stat") || msg.contains("NUL")), "unsafe rm allowed for {bad}: {msg}");
    }

    // Long path (>270 chars) rm works via verbatim \\?\
    let mut deep = tmp.path().join("long");
    for i in 0..10 { deep = deep.join(format!("segment_long_name_{i:02}_abcdef0123456789")); }
    let deep_verb = PathBuf::from(format!(r"\\?\{}", deep.display()));
    fs::create_dir_all(&deep_verb).unwrap();
    fs::write(deep_verb.join("leaf.txt"), "deep").unwrap();
    assert!(deep.to_string_lossy().len() > 265);
    let (ok, m) = c.call_tool("fast_fs", json!({"action": "rm", "path": tmp.path().join("long")}));
    assert!(ok && m.contains("Errors: 0") && !deep_verb.exists(), "long-path rm failed: {m}");
}

#[test]
fn explore_centered_snippets_distinct_ranking_context_pathfilter_escaped_pipe_and_large_file() {
    let tmp = TempDir::new("exp2");
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join("tests")).unwrap();

    // (a) Match past col 250
    let long_line = format!("{}TARGET_COL_300_NEEDLE{}\n", "x".repeat(260), "y".repeat(60));
    fs::write(tmp.path().join("src").join("wide.rs"), &long_line).unwrap();

    // (b) Ranking: 3 distinct terms vs 5 repeats of 1 term
    fs::write(tmp.path().join("src").join("all3.rs"), "line1\nalpha\nbeta\ngamma\nline5\n").unwrap();
    fs::write(tmp.path().join("src").join("only1.rs"), "alpha\nalpha\nalpha\nalpha\nalpha\n").unwrap();

    // (c) Path filter exclusion + escaped literal pipe `a || b`
    fs::write(tmp.path().join("src").join("logic.rs"), "let ok = a || b;\nlet other = a;\n").unwrap();
    fs::write(tmp.path().join("tests").join("logic_test.rs"), "let ok = a || b;\n").unwrap();

    // (d) >512 KiB file (650 KiB) searched via streaming AVX2 path
    let mut big = "filler_line_0123456789abcdef0123456789abcdef\n".repeat(14_500);
    big.push_str("STREAM_LARGE_FILE_MARKER_OK\n");
    fs::write(tmp.path().join("src").join("large.log"), &big).unwrap();

    let mut c = McpClient::start();
    let (ok, r1) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "TARGET_COL_300_NEEDLE", "withOutlines": false}));
    assert!(ok && r1.contains("TARGET_COL_300_NEEDLE") && r1.contains("..."), "centered snippet failed: {r1}");

    let (ok, r2) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "alpha|beta|gamma", "contextLines": 1, "withOutlines": false}));
    assert!(ok, "explore ranking failed: {r2}");
    let p_all3 = r2.find("src/all3.rs").expect("all3.rs missing");
    let p_only1 = r2.find("src/only1.rs").expect("only1.rs missing");
    assert!(p_all3 < p_only1, "distinct-term file must rank ahead of single-term repeat: {r2}");
    assert!(r2.contains("L1| line1") && r2.contains("L5| line5"), "contextLines missing: {r2}");

    let (ok, r3) = c.call_tool("explore", json!({
        "cwd": tmp.path(), "query": r"a \|\| b", "pathFilter": "src|!test", "withOutlines": false
    }));
    assert!(ok && r3.contains("src/logic.rs") && !r3.contains("logic_test.rs") && !r3.contains("let other"), "pathFilter or escaped pipe failed: {r3}");

    let (ok, r4) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "STREAM_LARGE_FILE_MARKER_OK", "withOutlines": false}));
    assert!(ok && r4.contains("src/large.log") && r4.contains("STREAM_LARGE_FILE_MARKER_OK"), "streaming >512 KiB search failed: {r4}");

    // withOutlines: false should utilize >55% of maxChars when many files match
    let many_dir = tmp.path().join("many");
    fs::create_dir_all(&many_dir).unwrap();
    for i in 0..40 {
        fs::write(many_dir.join(format!("m_{i:02}.txt")), format!("HIT_BUDGET_LINE_{i:02}_{}\n", "z".repeat(40))).unwrap();
    }
    let (ok, r5) = c.call_tool("explore", json!({
        "cwd": &many_dir, "query": "HIT_BUDGET_LINE", "withOutlines": false, "maxFiles": 40, "maxChars": 2000
    }));
    assert!(ok && r5.len() > 1200, "withOutlines:false wasted >40% of maxChars (len={}): {r5}", r5.len());
}

#[test]
fn fscache_unicode_uppercase_invalidation_non_utf8_and_preserved_mtime() {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)] #[derive(Copy, Clone)] struct FileTime { lo: u32, hi: u32 }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileTime(h: *mut std::ffi::c_void, c: *mut FileTime, a: *mut FileTime, w: *mut FileTime) -> i32;
        fn SetFileTime(h: *mut std::ffi::c_void, c: *const FileTime, a: *const FileTime, w: *const FileTime) -> i32;
    }

    let tmp = TempDir::new("fsc2");
    let ru = tmp.path().join("Отчет.rs");
    fs::write(&ru, "pub fn old_cyrillic_sym() {}\n").unwrap();

    let mut c = McpClient::start();
    let (ok, r1) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "old_cyrillic_sym", "withOutlines": false}));
    assert!(ok && r1.contains("old_cyrillic_sym"), "initial Cyrillic explore failed: {r1}");
    let (ok, _) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "Отчет.rs", "hunks": [{"target": "old_cyrillic_sym", "replacement": "new_cyrillic_sym"}]}]
    }));
    assert!(ok);
    let (ok, r2) = c.call_tool("explore", json!({"cwd": tmp.path(), "query": "new_cyrillic_sym", "withOutlines": false}));
    assert!(ok && r2.contains("new_cyrillic_sym"), "stale Cyrillic cache after edit! got: {r2}");

    // Non-NUL invalid UTF-8 cached as binary/non-UTF8
    fs::write(tmp.path().join("badutf8.txt"), [0xFFu8, 0xFE, 0x80, 0x81]).unwrap();
    let (ok, o1) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["badutf8.txt"]}));
    assert!(ok && o1.contains("binary/non-UTF8"), "expected binary/non-UTF8: {o1}");
    let (ok, o2) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["badutf8.txt"]}));
    assert!(ok && o2.contains("(1 cached)") && o2.contains("binary/non-UTF8"), "invalid UTF-8 must be cached: {o2}");

    // Same-size overwrite with preserved LastWriteTime (NTFS still bumps ChangeTime!)
    let ct = tmp.path().join("ctime.rs");
    fs::write(&ct, "pub fn sig_alpha() {}\n").unwrap();
    let mut old_wt = FileTime { lo: 0, hi: 0 };
    {
        let f = fs::File::open(&ct).unwrap();
        assert_ne!(unsafe { GetFileTime(f.as_raw_handle(), std::ptr::null_mut(), std::ptr::null_mut(), &mut old_wt) }, 0);
    }
    let (ok, q1) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["ctime.rs"]}));
    assert!(ok && q1.contains("sig_alpha"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&ct, "pub fn sig_omega() {}\n").unwrap(); // exact same length!
    {
        let f = fs::OpenOptions::new().write(true).open(&ct).unwrap();
        assert_ne!(unsafe { SetFileTime(f.as_raw_handle(), std::ptr::null(), std::ptr::null(), &old_wt) }, 0);
    }
    let (ok, q2) = c.call_tool("quick_outline", json!({"cwd": tmp.path(), "paths": ["ctime.rs"]}));
    assert!(ok && q2.contains("sig_omega") && !q2.contains("sig_alpha"), "ChangeTime failed to invalidate preserved-mtime cache: {q2}");
}

#[test]
fn quick_outline_rust_bom_markdown_fence_ts_class_cpp_and_toml() {
    let tmp = TempDir::new("ol2");
    fs::write(
        tmp.path().join("sample.rs"),
        "\u{FEFF}#[inline] pub fn bom_line1() {}\nunsafe fn raw_op() {}\nmacro_rules! my_mac {}\npub const LIMIT: usize = 4;\n/* fn commented_out() {} */\n",
    ).unwrap();
    fs::write(
        tmp.path().join("doc.md"),
        "# Real Heading\n```bash\n# Fake Comment In Fence\n```\n## Real Sub\n",
    ).unwrap();
    fs::write(
        tmp.path().join("app.js"),
        "export class Engine {\n  constructor(x) {\n    if (x) {}\n  }\n  async fetchData(url) {\n    return url;\n  }\n}\n",
    ).unwrap();
    fs::write(
        tmp.path().join("core.cpp"),
        "namespace engine {\n/* struct FakeInComment {}; */\nstatic int compute_val(int x) { return x; }\n}\n",
    ).unwrap();
    fs::write(tmp.path().join("cfg.toml"), "[package] # inline comment\nname = \"x\"\n").unwrap();
    let many_rs: String = (1..=90).map(|i| format!("pub fn func_{i:02}() {{}}\n")).collect();
    fs::write(tmp.path().join("many.rs"), many_rs).unwrap();

    let mut c = McpClient::start();
    let (ok, ol) = c.call_tool("quick_outline", json!({
        "cwd": tmp.path(),
        "paths": ["sample.rs", "doc.md", "app.js", "core.cpp", "cfg.toml", "many.rs"],
        "maxChars": 12000
    }));
    assert!(ok, "quick_outline failed: {ol}");
    assert!(ol.contains("bom_line1") && ol.contains("raw_op") && ol.contains("my_mac") && ol.contains("LIMIT") && !ol.contains("commented_out"), "Rust outline wrong: {ol}");
    assert!(ol.contains("# Real Heading") && ol.contains("## Real Sub") && !ol.contains("Fake Comment"), "MD fence leak: {ol}");
    assert!(ol.contains("constructor(x)") && ol.contains("async fetchData") && !ol.contains("if (x)"), "JS class methods wrong: {ol}");
    assert!(ol.contains("namespace engine") && ol.contains("compute_val") && !ol.contains("FakeInComment"), "C++ outline wrong: {ol}");
    assert!(ol.contains("[package]"), "TOML inline comment broke outline: {ol}");
    assert!(ol.contains("80 of 90 symbols shown"), "missing total symbol count: {ol}");
}

#[test]
fn verify_head_tail_preserves_bottom_failure_strips_ansi_and_handles_small_budget() {
    let tmp = TempDir::new("vcomp");
    let mut c = McpClient::start();
    let script = tmp.path().join("noisy.ps1");
    fs::write(&script, r#"
$e = [char]27
for ($i = 0; $i -lt 4500; $i++) {
    [Console]::Out.WriteLine("Compiling crate_$i v0.1.0 (C:\long\padding\path\0123456789abcdef0123456789abcdef)")
}
[Console]::Out.WriteLine("test unit_ok_case ... ok")
[Console]::Out.WriteLine("${e}[31merror[E0308]: mismatched types${e}[0m")
[Console]::Out.WriteLine("  --> src/lib.rs:42:9")
exit 1
"#).unwrap();
    let cmd = format!("powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"", script.display());
    let (ok, txt) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "v.txt", "create": "1\n", "overwrite": true}],
        "verify": cmd,
        "verifyTimeoutSec": 15
    }));
    assert!(ok && txt.contains("FAIL (exit 1"), "expected verify FAIL: {txt}");
    assert!(txt.contains("error[E0308]: mismatched types"), "bottom failure was lost! {txt}");
    assert!(!txt.contains('\x1b'), "ANSI escape leaked into verify output! {txt}");
    assert!(txt.contains("[stream skipped"), "expected head+tail stream skipped marker: {txt}");

    // Small maxVerifyChars (<120) must preserve tail without underflow
    let (ok, txt2) = c.call_tool("apply_edits", json!({
        "cwd": tmp.path(),
        "edits": [{"path": "v2.txt", "create": "2\n", "overwrite": true}],
        "verify": "powershell -NoProfile -Command \"Write-Output ('HEAD_' + 'x'*150 + [Environment]::NewLine + 'TAIL_MARKER'); exit 1\"",
        "maxVerifyChars": 100,
        "verifyTimeoutSec": 10
    }));
    assert!(ok && txt2.contains("TAIL_MARKER"), "small maxVerifyChars lost tail: {txt2}");
}

#[test]
fn self_update_cli_help_validation_and_cache() {
    let h = Command::new(bin_path()).args(["update", "--help"]).output().unwrap();
    assert!(h.status.success() && String::from_utf8_lossy(&h.stdout).contains("--check"));

    let bad = Command::new(bin_path()).args(["update", "--version", "not-semver"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let bad_repo = Command::new(bin_path()).args(["update", "--repo", "bad;repo"]).output().unwrap();
    assert_eq!(bad_repo.status.code(), Some(2));
}
