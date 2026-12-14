//! Single-pass Cow<str> transactional multi-file editor with lossless byte-exact rollback,
//! UTF-8 BOM/CRLF preservation, 32 MiB OOM guard, stdin-isolated Job-Object process runner,
//! ring-buffered head+tail pipe draining, and ANSI-clean failure-first verify compactor.

use crate::index::{find_byte, invalidate_path, lexical_path_key};
use crate::nt::{
    atomic_replace_file, fast_file_stat, has_nt_resume, resume_process, wait_handle_timeout,
    Handle, JobGuard, CREATE_NO_WINDOW, CREATE_SUSPENDED,
};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_STREAM_BYTES: usize = 256 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 32 * 1024 * 1024;
const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplyEditsArgs {
    pub cwd: Option<String>,
    pub edits: Vec<FileEdit>,
    #[serde(default, alias = "best_effort")]
    pub best_effort: bool,
    #[serde(default, alias = "dry_run")]
    pub dry_run: bool,
    #[serde(default)]
    pub diff: bool,
    pub verify: Option<String>,
    #[serde(alias = "verify_cmds")]
    pub verify_cmds: Option<Vec<String>>,
    #[serde(alias = "compact_verify")]
    pub compact_verify: Option<bool>,
    #[serde(alias = "verify_timeout_sec")]
    pub verify_timeout_sec: Option<u64>,
    #[serde(alias = "max_verify_chars")]
    pub max_verify_chars: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileEdit {
    pub path: String,
    pub create: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    pub hunks: Option<Vec<EditHunk>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditHunk {
    pub target: String,
    pub replacement: String,
    #[serde(alias = "start_line")]
    pub start_line: Option<usize>,
    #[serde(alias = "end_line")]
    pub end_line: Option<usize>,
    #[serde(default, alias = "replace_all")]
    pub replace_all: bool,
}

enum RollbackPlan {
    RestoreBytes(Vec<u8>),
    RemoveCreated,
}

struct PreparedWrite {
    display_path: String,
    abs_path: PathBuf,
    new_bytes: Vec<u8>,
    summary: String,
    diff_preview: Option<String>,
    rollback: Option<RollbackPlan>,
}

pub fn resolve_path(cwd: Option<&str>, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() { pb }
    else if let Some(base) = cwd.filter(|s| !s.trim().is_empty()) { PathBuf::from(base).join(pb) }
    else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(pb) }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = Vec::with_capacity((bytes.len() / 40).max(16));
    starts.push(0);
    let mut pos = 0usize;
    while let Some(rel) = find_byte(&bytes[pos..], b'\n') {
        pos += rel + 1;
        if pos < bytes.len() { starts.push(pos); }
    }
    starts
}

fn byte_range(text: &str, starts: &[usize], s_opt: Option<usize>, e_opt: Option<usize>) -> Result<(usize, usize), String> {
    let (total, s, e) = (starts.len(), s_opt.unwrap_or(1), e_opt.unwrap_or(starts.len()));
    if s == 0 || e == 0 { return Err(format!("invalid line range {s}-{e}")); }
    if s > total { return Err(format!("startLine {s} exceeds file length ({total} lines)")); }
    if s > e { return Err(format!("invalid line range {s}-{e}")); }
    Ok((starts[s - 1], if e >= total { text.len() } else { starts[e] }))
}

fn closest_hint(text: &str, target: &str) -> String {
    let needle = target.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if needle.is_empty() { return String::new(); }
    if let Some((i, _)) = text.lines().enumerate().find(|(_, l)| l.contains(needle)) {
        return format!(" (closest match near L{})", i + 1);
    }
    let pref: String = needle.chars().take(24).collect();
    if pref.len() >= 6 {
        if let Some((i, _)) = text.lines().enumerate().find(|(_, l)| l.contains(&pref)) {
            return format!(" (similar prefix near L{})", i + 1);
        }
    }
    String::new()
}

/// Fused single-pass CRLF detector + normalizer (zero-alloc on pure LF files).
fn norm_eol_detect(s: &str) -> (Cow<'_, str>, bool) {
    let b = s.as_bytes();
    if find_byte(b, b'\r').is_none() { return (Cow::Borrowed(s), false); }
    let (mut crlf, mut lf, mut out, mut start, mut pos) = (0usize, 0usize, Vec::with_capacity(b.len()), 0usize, 0usize);
    while let Some(rel) = find_byte(&b[pos..], b'\n') {
        let nl = pos + rel;
        if nl > 0 && b[nl - 1] == b'\r' {
            crlf += 1;
            out.extend_from_slice(&b[start..nl - 1]);
            out.push(b'\n');
            start = nl + 1;
        } else { lf += 1; }
        pos = nl + 1;
    }
    if crlf == 0 { return (Cow::Borrowed(s), false); }
    out.extend_from_slice(&b[start..]);
    (Cow::Owned(unsafe { String::from_utf8_unchecked(out) }), crlf >= lf)
}

fn bytes_dominant_crlf(b: &[u8]) -> bool {
    let (mut crlf, mut lf, mut pos) = (0usize, 0usize, 0usize);
    while let Some(rel) = find_byte(&b[pos..], b'\n') {
        let nl = pos + rel;
        if nl > 0 && b[nl - 1] == b'\r' { crlf += 1; } else { lf += 1; }
        pos = nl + 1;
    }
    crlf > 0 && crlf >= lf
}

/// Streams LF text into `out`, converting `\n` to `\r\n` on the fly when `crlf` is true (1 allocation total).
fn push_with_eol(out: &mut Vec<u8>, s: &str, crlf: bool) {
    if !crlf { out.extend_from_slice(s.as_bytes()); return; }
    let (b, mut start, mut pos) = (s.as_bytes(), 0usize, 0usize);
    while let Some(rel) = find_byte(&b[pos..], b'\n') {
        let nl = pos + rel;
        if nl == 0 || b[nl - 1] != b'\r' {
            out.extend_from_slice(&b[start..nl]);
            out.extend_from_slice(b"\r\n");
            start = nl + 1;
        }
        pos = nl + 1;
    }
    out.extend_from_slice(&b[start..]);
}

/// O(hunks) accurate per-hunk diff directly from matched byte spans (no unchanged middle bloat).
fn hunk_diff(norm: &str, starts: &[usize], spans: &[(usize, usize, Cow<'_, str>)]) -> String {
    let (mut out, mut shift) = (String::new(), 0isize);
    let line_of = |off: usize| starts.partition_point(|&st| st <= off).saturating_sub(1);
    let line_at = |li: usize| norm[starts[li]..starts.get(li + 1).copied().unwrap_or(norm.len())].trim_end_matches('\n');
    for (hi, (s, e, repl)) in spans.iter().enumerate() {
        if hi >= 6 { let _ = writeln!(out, "... ({} more hunks)", spans.len() - hi); break; }
        let (ls, le) = (line_of(*s), line_of(e.saturating_sub(1).max(*s)));
        let (pre, post) = (ls.saturating_sub(2), (le + 3).min(starts.len()));
        let seg_e = starts.get(le + 1).copied().unwrap_or(norm.len());
        let old_seg = &norm[starts[ls]..seg_e];
        let mut new_seg = String::with_capacity(old_seg.len() + repl.len());
        new_seg.push_str(&norm[starts[ls]..*s]); new_seg.push_str(repl); new_seg.push_str(&norm[*e..seg_e]);
        let (ol, nl): (Vec<&str>, Vec<&str>) = (old_seg.lines().collect(), new_seg.lines().collect());
        let ctx = (ls - pre) + (post - (le + 1));
        let _ = writeln!(out, "@@ -{},{} +{},{} @@", pre + 1, ctx + ol.len(), (pre as isize + 1 + shift).max(1), ctx + nl.len());
        for li in pre..ls { let _ = writeln!(out, "  {}", line_at(li)); }
        for l in ol.iter().take(16) { let _ = writeln!(out, "- {l}"); }
        if ol.len() > 16 { let _ = writeln!(out, "  ... ({} more removed)", ol.len() - 16); }
        for l in nl.iter().take(16) { let _ = writeln!(out, "+ {l}"); }
        if nl.len() > 16 { let _ = writeln!(out, "  ... ({} more added)", nl.len() - 16); }
        for li in (le + 1)..post { let _ = writeln!(out, "  {}", line_at(li)); }
        shift += nl.len() as isize - ol.len() as isize;
    }
    out
}

fn check_size_cap(abs: &Path, display: &str) -> Result<(), String> {
    if let Some((_, size, _)) = fast_file_stat(abs) {
        if size > MAX_EDIT_FILE_BYTES {
            return Err(format!("{display}: file size ({size} B) exceeds 32 MiB edit cap"));
        }
    }
    Ok(())
}

fn prepare_file_edit(cwd: Option<&str>, fe: &FileEdit, want_diff: bool, dry_run: bool, keep_rollback: bool) -> Result<PreparedWrite, String> {
    if fe.path.trim().is_empty() { return Err("empty file path".into()); }
    let abs = resolve_path(cwd, &fe.path);
    match (&fe.create, &fe.hunks) {
        (Some(_), Some(_)) => Err(format!("{}: specify either `create` or `hunks`, not both", fe.path)),
        (None, None) => Err(format!("{}: must specify `create` or `hunks`", fe.path)),
        (Some(content), None) => {
            if abs.is_dir() { return Err(format!("{}: target path is an existing directory", fe.path)); }
            let existed = abs.exists();
            if existed && !fe.overwrite {
                return Err(format!("{}: file already exists (pass overwrite: true)", fe.path));
            }
            let (rollback, orig_bom, orig_crlf) = if existed {
                check_size_cap(&abs, &fe.path)?;
                let orig_bytes = fs::read(&abs).map_err(|e| format!("{}: read existing file failed: {e}", fe.path))?;
                let bom = orig_bytes.starts_with(UTF8_BOM);
                let is_text = !orig_bytes.iter().take(512).any(|&b| b == 0)
                    && !orig_bytes.starts_with(&[0xFF, 0xFE])
                    && !orig_bytes.starts_with(&[0xFE, 0xFF]);
                let crlf = is_text && bytes_dominant_crlf(&orig_bytes);
                (keep_rollback.then_some(RollbackPlan::RestoreBytes(orig_bytes)), bom, crlf)
            } else {
                (keep_rollback.then_some(RollbackPlan::RemoveCreated), false, false)
            };
            let new_bytes = if dry_run {
                Vec::new()
            } else {
                let mut out = Vec::with_capacity(content.len() + if orig_bom { 3 } else { 0 } + 64);
                if orig_bom && !content.as_bytes().starts_with(UTF8_BOM) {
                    out.extend_from_slice(UTF8_BOM);
                }
                if orig_crlf && !content.contains("\r\n") {
                    push_with_eol(&mut out, content, true);
                } else {
                    out.extend_from_slice(content.as_bytes());
                }
                out
            };
            Ok(PreparedWrite {
                display_path: fe.path.clone(), abs_path: abs,
                summary: format!("created ({} lines, {} B)", content.lines().count(), content.len()),
                new_bytes, diff_preview: None, rollback,
            })
        }
        (None, Some(hunks)) => {
            if hunks.is_empty() { return Err(format!("{}: hunks array is empty", fe.path)); }
            check_size_cap(&abs, &fe.path)?;
            let raw_bytes = fs::read(&abs).map_err(|e| format!("{}: read failed: {e}", fe.path))?;
            if raw_bytes.starts_with(&[0xFF, 0xFE]) || raw_bytes.starts_with(&[0xFE, 0xFF]) {
                return Err(format!("{}: UTF-16 encoding is not supported for text hunks", fe.path));
            }
            if raw_bytes.iter().take(512).any(|&b| b == 0) {
                return Err(format!("{}: binary file (contains NUL bytes)", fe.path));
            }
            let raw = String::from_utf8(raw_bytes)
                .map_err(|e| format!("{}: invalid UTF-8 ({e})", fe.path))?;
            let has_bom = raw.starts_with('\u{FEFF}');
            let body = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
            let (norm, uses_crlf) = norm_eol_detect(body);
            let mut starts_cache: Option<Vec<usize>> = None;
            let mut spans: Vec<(usize, usize, Cow<'_, str>)> = Vec::with_capacity(hunks.len());
            let mut match_total = 0usize;

            for (hi, h) in hunks.iter().enumerate() {
                let (target, _) = norm_eol_detect(&h.target);
                if target.is_empty() { return Err(format!("{}: hunk #{} has empty target", fe.path, hi + 1)); }
                let (sb, eb) = if h.start_line.is_some() || h.end_line.is_some() {
                    let starts = starts_cache.get_or_insert_with(|| compute_line_starts(&norm));
                    byte_range(&norm, starts, h.start_line, h.end_line)
                        .map_err(|e| format!("{}: hunk #{}: {e}", fe.path, hi + 1))?
                } else { (0, norm.len()) };

                let (slice, mut found, mut pos) = (&norm[sb..eb], Vec::new(), 0usize);
                while let Some(rel) = slice[pos..].find(target.as_ref()) {
                    found.push(sb + pos + rel);
                    pos += rel + target.len();
                }
                if found.is_empty() {
                    return Err(format!("{}: hunk #{} target not found{}", fe.path, hi + 1, closest_hint(&norm, &target)));
                }
                if found.len() > 1 && !h.replace_all {
                    return Err(format!("{}: hunk #{} matched {} times (add context, line bounds, or replaceAll: true)", fe.path, hi + 1, found.len()));
                }
                let (repl, _) = norm_eol_detect(&h.replacement);
                match_total += found.len();
                for s in found { spans.push((s, s + target.len(), repl.clone())); }
            }

            spans.sort_by_key(|(s, e, _)| (*s, *e));
            if spans.windows(2).any(|w| w[0].1 > w[1].0) { return Err(format!("{}: overlapping hunks detected", fe.path)); }
            let diff_preview = want_diff.then(|| {
                let starts = starts_cache.get_or_insert_with(|| compute_line_starts(&norm));
                hunk_diff(&norm, starts, &spans)
            });
            let delta: isize = spans.iter().map(|(s, e, r)| {
                r.as_bytes().iter().filter(|&&b| b == b'\n').count() as isize
                    - norm.as_bytes()[*s..*e].iter().filter(|&&b| b == b'\n').count() as isize
            }).sum();
            let new_bytes = if dry_run {
                Vec::new()
            } else {
                let cap = norm.len() + if uses_crlf { norm.len() / 24 } else { 128 } + if has_bom { 3 } else { 0 };
                let (mut out, mut cur) = (Vec::with_capacity(cap), 0usize);
                if has_bom { out.extend_from_slice(UTF8_BOM); }
                for (s, e, repl) in spans {
                    push_with_eol(&mut out, &norm[cur..s], uses_crlf);
                    push_with_eol(&mut out, &repl, uses_crlf);
                    cur = e;
                }
                push_with_eol(&mut out, &norm[cur..], uses_crlf);
                out
            };
            drop(norm);
            Ok(PreparedWrite {
                display_path: fe.path.clone(), abs_path: abs, new_bytes,
                summary: format!("updated ({match_total} matches), lines {delta:+}"),
                diff_preview,
                rollback: keep_rollback.then(|| RollbackPlan::RestoreBytes(raw.into_bytes())),
            })
        }
    }
}

fn collect_missing_ancestors(dir: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.exists() { break; }
        missing.push(p.to_path_buf());
        cur = p.parent();
    }
    missing // deepest first (bottom-up removal order)
}

fn write_file_atomic(path: &Path, content: &[u8]) -> Result<Vec<PathBuf>, String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".agytmp.{}.{seq}", std::process::id());
    let tmp = parent.map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));
    let mut created_dirs = Vec::new();
    if let Err(e) = fs::write(&tmp, content) {
        if e.kind() == io::ErrorKind::NotFound {
            if let Some(p) = parent {
                created_dirs = collect_missing_ancestors(p);
                fs::create_dir_all(p).map_err(|ce| format!("mkdir {}: {ce}", p.display()))?;
            }
            if let Err(we) = fs::write(&tmp, content) {
                for d in &created_dirs { let _ = fs::remove_dir(d); }
                return Err(format!("write temp: {we}"));
            }
        } else {
            return Err(format!("write temp: {e}"));
        }
    }
    if let Err(e) = atomic_replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        for d in &created_dirs { let _ = fs::remove_dir(d); }
        return Err(format!("atomic replace {}: {e}", path.display()));
    }
    invalidate_path(path);
    Ok(created_dirs)
}

/// O(1)-memory head+tail ring-buffered pipe drainer: keeps first `cap/2` and last `cap/2` bytes
/// so failures/panics at the bottom of verbose test runs are never lost.
fn drain_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let head_cap = cap / 2;
    let tail_cap = cap.saturating_sub(head_cap);
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let (mut tail_pos, mut tail_wrapped, mut total_seen) = (0usize, false, 0usize);
    let mut chunk = [0u8; 8192];

    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 { break; }
        total_seen += n;
        let mut slice = &chunk[..n];
        if head.len() < head_cap {
            let take = slice.len().min(head_cap - head.len());
            head.extend_from_slice(&slice[..take]);
            slice = &slice[take..];
        }
        if !slice.is_empty() && tail_cap > 0 {
            if slice.len() >= tail_cap {
                let start = slice.len() - tail_cap;
                tail.clear();
                tail.extend_from_slice(&slice[start..]);
                tail_pos = 0;
                tail_wrapped = true;
            } else if !tail_wrapped && tail.len() + slice.len() <= tail_cap {
                tail.extend_from_slice(slice);
            } else {
                if !tail_wrapped {
                    tail_pos = tail.len();
                    tail.resize(tail_cap, 0);
                    tail_wrapped = true;
                }
                let first = slice.len().min(tail_cap - tail_pos);
                tail[tail_pos..tail_pos + first].copy_from_slice(&slice[..first]);
                let rem = slice.len() - first;
                if rem > 0 { tail[..rem].copy_from_slice(&slice[first..]); }
                tail_pos = (tail_pos + slice.len()) % tail_cap;
            }
        }
    }

    if total_seen <= cap {
        head.extend_from_slice(&tail);
        return head;
    }
    let skipped = total_seen.saturating_sub(cap);
    let marker = format!("\n... [stream skipped {skipped} B] ...\n");
    let mut out = Vec::with_capacity(head.len() + marker.len() + tail.len());
    out.extend_from_slice(&head);
    out.extend_from_slice(marker.as_bytes());
    if tail_wrapped {
        out.extend_from_slice(&tail[tail_pos..]);
        out.extend_from_slice(&tail[..tail_pos]);
    } else {
        out.extend_from_slice(&tail);
    }
    out
}

/// Zero-poll Win32 `WaitForSingleObject` + stdin-isolated, suspended-attach Job-Object bounded runner.
/// Drops `JobGuard` BEFORE joining pipe reader threads so leaked detached grandchildren never hang MCP.
pub fn run_captured_timeout(
    prog: &str, args: &[&str], cwd: Option<&Path>, timeout: Duration, capture_stderr: bool,
) -> io::Result<(Option<i32>, String, u128)> {
    let t0 = Instant::now();
    let mut c = Command::new(prog);
    if prog == "cmd" && args.len() == 2 && args[0] == "/C" {
        c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{}\"", args[1]));
    } else {
        c.args(args);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr { Stdio::piped() } else { Stdio::null() });
    let use_susp = has_nt_resume();
    c.creation_flags(CREATE_NO_WINDOW | if use_susp { CREATE_SUSPENDED } else { 0 });
    if let Some(dir) = cwd { c.current_dir(dir); }

    let mut child = c.spawn()?;
    let raw_h = child.as_raw_handle() as Handle;
    let job = JobGuard::attach(raw_h);
    if use_susp && !resume_process(raw_h) {
        if let Some(ref j) = job { j.terminate(); } else { let _ = child.kill(); }
        let _ = child.wait();
        return Err(io::Error::other("NtResumeProcess failed"));
    }

    let (so, se) = (child.stdout.take(), child.stderr.take());
    let ho = thread::spawn(move || so.map(|r| drain_bounded(r, MAX_STREAM_BYTES)).unwrap_or_default());
    let he = thread::spawn(move || se.map(|r| drain_bounded(r, MAX_STREAM_BYTES)).unwrap_or_default());

    let code = if wait_handle_timeout(raw_h, timeout.as_millis().min(u32::MAX as u128) as u32) {
        child.wait().ok().and_then(|s| s.code()).or(Some(-1))
    } else {
        if let Some(ref j) = job { j.terminate(); } else { let _ = child.kill(); }
        let _ = child.wait();
        None
    };
    let had_job = job.is_some();
    // Kill any detached grandchildren still holding inherited pipe write-ends before joining readers.
    drop(job);
    let (out_b, err_b) = if code.is_some() || had_job {
        (ho.join().unwrap_or_default(), he.join().unwrap_or_default())
    } else {
        (Vec::new(), Vec::new())
    };
    let mut combined = String::from_utf8_lossy(&out_b).into_owned();
    let err_s = String::from_utf8_lossy(&err_b).into_owned();
    if !err_s.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') { combined.push('\n'); }
        combined.push_str(&err_s);
    }
    Ok((code, combined, t0.elapsed().as_millis()))
}

fn can_spawn_direct(cmd: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "echo", "dir", "del", "type", "set", "cd", "copy", "move", "mkdir", "md", "rmdir", "rd",
        "cls", "rem", "for", "if", "call", "start", "pushd", "popd", "ren", "rename", "mklink",
        "exit", "assoc", "ftype", "path", "ver", "vol", "title", "color", "prompt", "setlocal",
        "endlocal", "shift", "goto", "pause",
    ];
    if cmd.bytes().any(|b| matches!(b, b'|' | b'&' | b'>' | b'<' | b';' | b'%' | b'"' | b'\'' | b'^' | b'(' | b')')) { return false; }
    let first = cmd.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    !first.is_empty() && !BUILTINS.contains(&first.as_str())
}

/// Strips ANSI CSI/OSC escape codes and resolves bare `\r` progress overwrites in one pass.
fn strip_ansi_and_cr(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            0x1B => {
                i += 1;
                if i >= b.len() { break; }
                match b[i] {
                    b'[' => {
                        i += 1;
                        while i < b.len() && !(0x40..=0x7E).contains(&b[i]) { i += 1; }
                        if i < b.len() { i += 1; }
                    }
                    b']' => {
                        i += 1;
                        while i < b.len() {
                            if b[i] == 0x07 { i += 1; break; }
                            if b[i] == 0x1B && i + 1 < b.len() && b[i + 1] == b'\\' { i += 2; break; }
                            i += 1;
                        }
                    }
                    _ => { i += 1; }
                }
            }
            b'\r' => {
                if i + 1 < b.len() && b[i + 1] == b'\n' {
                    i += 1; // normalize CRLF to LF
                } else {
                    // Bare CR progress spinner: rewind to start of current line.
                    let line_start = out.iter().rposition(|&c| c == b'\n').map_or(0, |p| p + 1);
                    out.truncate(line_start);
                    i += 1;
                }
            }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_build_chatter(t: &str) -> bool {
    ["Compiling ", "Checking ", "Downloading ", "Fresh ", "Updating ", "Blocking waiting "]
        .iter().any(|p| t.starts_with(p))
}

fn is_passing_test_line(t: &str) -> bool {
    (t.starts_with("test ") && t.ends_with(" ... ok"))
        || t.starts_with("PASS ")
        || t.starts_with("--- PASS:")
        || t.starts_with("✓ ")
}

fn is_fatal_line(t: &str) -> bool {
    t.starts_with("error[")
        || t.starts_with("error:")
        || t.contains("error TS")
        || t.contains("FAILED")
        || t.contains("panicked at")
        || t == "failures:"
        || t.contains("AssertionError")
        || t.starts_with("FAIL ")
        || t.starts_with("--- FAIL:")
        || t.starts_with("Traceback ")
        || t.starts_with("thread '")
        || t.starts_with("... [stream skipped")
}

fn compact_verify_text(raw: &str, success: bool) -> String {
    let cleaned = strip_ansi_and_cr(raw);
    let lines: Vec<&str> = cleaned.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() { return String::new(); }
    if success {
        let mut summaries = Vec::new();
        let mut warn_count = 0usize;
        for l in &lines {
            let t = l.trim();
            if t.starts_with("warning:") || t.starts_with("warning[") {
                warn_count += 1;
            } else if t.starts_with("Finished ") || t.starts_with("test result:")
                || t.contains("passed") || t.contains("OK")
            {
                summaries.push(t);
            }
        }
        if summaries.len() > 6 {
            let drop_n = summaries.len() - 6;
            summaries.drain(..drop_n);
        }
        if summaries.is_empty() {
            if let Some(last) = lines.last() { summaries.push(last.trim()); }
        }
        let mut res = summaries.join(" | ");
        if warn_count > 0 { let _ = write!(res, " (+{warn_count} warning(s))"); }
        return res;
    }

    let (mut kept, mut build_drop, mut pass_drop) = (Vec::new(), 0usize, 0usize);
    for l in &lines {
        let t = l.trim();
        if is_build_chatter(t) { build_drop += 1; }
        else if is_passing_test_line(t) { pass_drop += 1; }
        else { kept.push(*l); }
    }

    let (mut fatal, mut other, mut follow_ctx) = (Vec::new(), Vec::new(), 0usize);
    for l in &kept {
        let t = l.trim();
        if is_fatal_line(t) {
            fatal.push(*l);
            follow_ctx = 4;
        } else if follow_ctx > 0 && (l.starts_with(' ') || l.starts_with('\t') || t.starts_with("-->") || t.starts_with('|') || t.starts_with('^')) {
            fatal.push(*l);
            follow_ctx -= 1;
        } else {
            follow_ctx = 0;
            other.push(*l);
        }
    }

    let mut ordered = Vec::with_capacity(kept.len() + 1);
    if build_drop > 0 || pass_drop > 0 {
        let mut parts = Vec::new();
        if build_drop > 0 { parts.push(format!("{build_drop} build")); }
        if pass_drop > 0 { parts.push(format!("{pass_drop} passing test")); }
        ordered.push(format!("(collapsed {} lines)", parts.join(", ")));
    }
    if !fatal.is_empty() {
        for l in fatal { ordered.push(l.to_string()); }
        for l in other { ordered.push(l.to_string()); }
    } else {
        for l in kept { ordered.push(l.to_string()); }
    }
    ordered.join("\n")
}

fn cap_verify_output(processed: &str, max_chars: usize) -> String {
    if processed.len() <= max_chars { return processed.to_string(); }
    if max_chars < 40 {
        return processed[..processed.floor_char_boundary(max_chars)].to_string();
    }
    let avail = max_chars.saturating_sub(32);
    let head_lim = (avail * 2 / 3).max(16);
    let tail_lim = avail.saturating_sub(head_lim).max(12);
    let mut head = processed.floor_char_boundary(head_lim.min(processed.len()));
    if let Some(nl) = processed[..head].rfind('\n') {
        if nl >= head * 7 / 10 { head = nl; }
    }
    let raw_tail = processed.len().saturating_sub(tail_lim);
    let mut tail = processed.ceil_char_boundary(raw_tail.max(head));
    if let Some(nl_rel) = processed[tail..].find('\n') {
        if nl_rel <= tail_lim * 3 / 10 && tail + nl_rel + 1 < processed.len() {
            tail += nl_rel + 1;
        }
    }
    format!("{}\n... [truncated {} B] ...\n{}", &processed[..head], tail.saturating_sub(head), &processed[tail..])
}

type VerifyRaw = Result<(Option<i32>, String, u128), String>;

fn exec_verify_raw(cmd: &str, cwd: Option<&str>, timeout_sec: u64) -> VerifyRaw {
    let trimmed = cmd.trim();
    if trimmed.is_empty() { return Err("empty command".into()); }
    let (cwd_p, timeout) = (cwd.filter(|s| !s.trim().is_empty()).map(Path::new), Duration::from_secs(timeout_sec.clamp(2, 150)));
    let res = if can_spawn_direct(trimmed) {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        run_captured_timeout(parts[0], &parts[1..], cwd_p, timeout, true)
            .or_else(|_| run_captured_timeout("cmd", &["/C", trimmed], cwd_p, timeout, true))
    } else {
        run_captured_timeout("cmd", &["/C", trimmed], cwd_p, timeout, true)
    };
    res.map_err(|e| format!("spawn failed: {e}"))
}

fn format_verify_result(cmd: &str, raw: Result<(Option<i32>, String, u128), String>, max_chars: usize, compact: bool) -> String {
    let trimmed = cmd.trim();
    let (code, combined, ms) = match raw {
        Ok(r) => r,
        Err(e) => return format!("verify `{trimmed}` {e}"),
    };
    let processed = if compact { compact_verify_text(&combined, code == Some(0)) } else { strip_ansi_and_cr(&combined).trim().to_string() };
    let capped = cap_verify_output(&processed, max_chars);
    match code {
        None => format!("verify `{trimmed}` TIMEOUT ({ms} ms)\n{capped}"),
        Some(0) => if capped.is_empty() { format!("verify `{trimmed}` PASS ({ms} ms)") } else { format!("verify `{trimmed}` PASS ({ms} ms): {capped}") },
        Some(c) => format!("verify `{trimmed}` FAIL (exit {c}, {ms} ms):\n{capped}"),
    }
}

pub fn execute_apply_edits(args: ApplyEditsArgs) -> Result<String, String> {
    let t0 = Instant::now();
    if args.edits.is_empty() { return Err("edits array is empty".into()); }
    if args.edits.len() > 50 { return Err("max 50 files per apply_edits call".into()); }

    let keep_rollback = !args.dry_run && !args.best_effort && args.edits.len() > 1;
    let (mut seen, mut prepared, mut errors) = (HashSet::with_capacity(args.edits.len()), Vec::with_capacity(args.edits.len()), Vec::new());
    for fe in &args.edits {
        let abs = resolve_path(args.cwd.as_deref(), &fe.path);
        if !fe.path.trim().is_empty() && !seen.insert(lexical_path_key(&abs)) {
            errors.push(format!("{}: duplicate file target in same apply_edits batch", fe.path));
            continue;
        }
        match prepare_file_edit(args.cwd.as_deref(), fe, args.diff, args.dry_run, keep_rollback) {
            Ok(pw) => prepared.push(pw),
            Err(e) => errors.push(e),
        }
    }
    if !errors.is_empty() && !args.best_effort {
        return Err(format!("Atomic abort (0 files written, {} error(s)):\n- {}", errors.len(), errors.join("\n- ")));
    }

    let (mut lines, mut written_records): (Vec<String>, Vec<(usize, Vec<PathBuf>)>) = (Vec::new(), Vec::new());
    for (idx, pw) in prepared.iter().enumerate() {
        if args.dry_run {
            lines.push(format!("- {} [dry-run]: {}", pw.display_path, pw.summary));
        } else {
            match write_file_atomic(&pw.abs_path, &pw.new_bytes) {
                Ok(created_dirs) => {
                    written_records.push((idx, created_dirs));
                    lines.push(format!("- {}: {}", pw.display_path, pw.summary));
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", pw.display_path));
                    if !args.best_effort {
                        let (mut rb_ok, mut rb_errs) = (Vec::new(), Vec::new());
                        for (prev_i, created_dirs) in written_records.iter().rev() {
                            let prev = &prepared[*prev_i];
                            match prev.rollback {
                                Some(RollbackPlan::RestoreBytes(ref orig)) => {
                                    match write_file_atomic(&prev.abs_path, orig) {
                                        Ok(_) => rb_ok.push(prev.display_path.clone()),
                                        Err(re) => rb_errs.push(format!("{}: restore failed: {re}", prev.display_path)),
                                    }
                                }
                                Some(RollbackPlan::RemoveCreated) | None => {
                                    match fs::remove_file(&prev.abs_path) {
                                        Ok(()) => {
                                            invalidate_path(&prev.abs_path);
                                            for d in created_dirs { let _ = fs::remove_dir(d); }
                                            rb_ok.push(prev.display_path.clone());
                                        }
                                        Err(re) => rb_errs.push(format!("{}: remove failed: {re}", prev.display_path)),
                                    }
                                }
                            }
                        }
                        if !rb_errs.is_empty() {
                            return Err(format!(
                                "PARTIAL ROLLBACK FAILURE (rolled back {}, failed {}):\nCommit errors:\n- {}\nRollback errors:\n- {}",
                                rb_ok.len(), rb_errs.len(), errors.join("\n- "), rb_errs.join("\n- ")
                            ));
                        }
                        return Err(format!("Atomic commit failed (rolled back {} file(s)):\n- {}", rb_ok.len(), errors.join("\n- ")));
                    }
                }
            }
        }
        if let Some(ref d) = pw.diff_preview { lines.push(d.trim_end().to_string()); }
    }

    let written = written_records.len();
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut out = if args.dry_run {
        format!("Dry-run validated {} file(s) in {ms:.2} ms:\n{}", prepared.len(), lines.join("\n"))
    } else {
        format!("Applied edits to {written} file(s) in {ms:.2} ms:\n{}", lines.join("\n"))
    };
    if !errors.is_empty() { let _ = write!(out, "\nErrors ({}):\n- {}", errors.len(), errors.join("\n- ")); }

    if !args.dry_run && (errors.is_empty() || args.best_effort) && written > 0 {
        let mut cmds: Vec<&str> = Vec::new();
        let mut skipped_cmds = 0usize;
        if let Some(ref c) = args.verify { if !c.trim().is_empty() { cmds.push(c.as_str()); } }
        if let Some(ref extra) = args.verify_cmds {
            let non_empty: Vec<&str> = extra.iter().map(String::as_str).filter(|s| !s.trim().is_empty()).collect();
            let room = 6usize.saturating_sub(cmds.len());
            if non_empty.len() > room { skipped_cmds = non_empty.len() - room; }
            cmds.extend(non_empty.into_iter().take(room));
        }
        if !cmds.is_empty() {
            let (timeout, max_c, compact, cwd_opt) = (
                args.verify_timeout_sec.unwrap_or(60),
                args.max_verify_chars.unwrap_or(4000),
                args.compact_verify.unwrap_or(true),
                args.cwd.as_deref(),
            );
            let raw_results: Vec<(&str, VerifyRaw)> = if cmds.len() == 1 {
                vec![(cmds[0], exec_verify_raw(cmds[0], cwd_opt, timeout))]
            } else {
                thread::scope(|s| {
                    let hs: Vec<_> = cmds.iter().map(|&c| s.spawn(move || (c, exec_verify_raw(c, cwd_opt, timeout)))).collect();
                    hs.into_iter().map(|h| h.join().unwrap_or_else(|_| ("", Err("verify thread panicked".into())))).collect()
                })
            };
            let mut formatted: Vec<Option<String>> = vec![None; raw_results.len()];
            let mut used_chars = 0usize;
            let mut fail_indices = Vec::new();
            let pass_cap = (max_c / raw_results.len().max(1)).max(400);
            for (i, (cmd, res)) in raw_results.into_iter().enumerate() {
                let is_pass = matches!(res, Ok((Some(0), _, _)));
                if is_pass {
                    let s = format_verify_result(cmd, res, pass_cap, compact);
                    used_chars += s.len();
                    formatted[i] = Some(s);
                } else {
                    fail_indices.push((i, cmd, res));
                }
            }
            if !fail_indices.is_empty() {
                let rem = max_c.saturating_sub(used_chars);
                let per_fail = (rem / fail_indices.len()).max(500);
                for (i, cmd, res) in fail_indices {
                    formatted[i] = Some(format_verify_result(cmd, res, per_fail, compact));
                }
            }
            let vres: Vec<String> = formatted.into_iter().flatten().collect();
            out.push_str("\n\n");
            out.push_str(&vres.join("\n"));
            if skipped_cmds > 0 {
                let _ = write!(out, "\n(note: {skipped_cmds} extra verifyCmds skipped; max 6)");
            }
        }
    }
    Ok(out)
}
