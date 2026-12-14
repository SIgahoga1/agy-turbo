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
    let cmd = "node -e \"console.log('A'.repeat(200000)); console.error('E'.repeat(150000))\"";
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
        "verify": "node -e \"setTimeout(() => console.log('late'), 60000)\"",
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
