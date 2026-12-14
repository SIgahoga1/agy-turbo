//! Single-pass Cow<str> transactional multi-file editor + Job-Object bounded process runner.

use crate::index::{find_byte, invalidate_path, lexical_path_key};
use crate::nt::{atomic_replace_file, wait_handle_timeout, Handle, JobGuard};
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

#[derive(Debug, Deserialize)] #[serde(rename_all = "camelCase")]
pub struct ApplyEditsArgs {
    pub cwd: Option<String>, pub edits: Vec<FileEdit>,
    #[serde(default)] pub best_effort: bool, #[serde(default)] pub dry_run: bool, #[serde(default)] pub diff: bool,
    pub verify: Option<String>, pub verify_cmds: Option<Vec<String>>, pub compact_verify: Option<bool>,
    pub verify_timeout_sec: Option<u64>, pub max_verify_chars: Option<usize>,
}
#[derive(Debug, Deserialize)] #[serde(rename_all = "camelCase")]
pub struct FileEdit { pub path: String, pub create: Option<String>, #[serde(default)] pub overwrite: bool, pub hunks: Option<Vec<EditHunk>> }
#[derive(Debug, Deserialize)] #[serde(rename_all = "camelCase")]
pub struct EditHunk { pub target: String, pub replacement: String, pub start_line: Option<usize>, pub end_line: Option<usize>, #[serde(default)] pub replace_all: bool }
struct PreparedWrite {
    display_path: String, abs_path: PathBuf, new_content: String, summary: String,
    diff_preview: Option<String>, rollback_prev: Option<String>,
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

/// Streams LF text into `out`, converting `\n` to `\r\n` on the fly when `crlf` is true (1 allocation total).
fn push_with_eol(out: &mut String, s: &str, crlf: bool) {
    if !crlf { out.push_str(s); return; }
    let (b, mut start, mut pos) = (s.as_bytes(), 0usize, 0usize);
    while let Some(rel) = find_byte(&b[pos..], b'\n') {
        let nl = pos + rel;
        if nl == 0 || b[nl - 1] != b'\r' {
            out.push_str(&s[start..nl]);
            out.push_str("\r\n");
            start = nl + 1;
        }
        pos = nl + 1;
    }
    out.push_str(&s[start..]);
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

fn prepare_file_edit(cwd: Option<&str>, fe: &FileEdit, want_diff: bool, dry_run: bool, keep_rollback: bool) -> Result<PreparedWrite, String> {
    if fe.path.trim().is_empty() { return Err("empty file path".into()); }
    let abs = resolve_path(cwd, &fe.path);
    match (&fe.create, &fe.hunks) {
        (Some(_), Some(_)) => Err(format!("{}: specify either `create` or `hunks`, not both", fe.path)),
        (None, None) => Err(format!("{}: must specify `create` or `hunks`", fe.path)),
        (Some(content), None) => {
            if abs.is_dir() { return Err(format!("{}: target path is an existing directory", fe.path)); }
            if abs.exists() && !fe.overwrite { return Err(format!("{}: file already exists (pass overwrite: true)", fe.path)); }
            let rollback_prev = if keep_rollback && abs.exists() { fs::read_to_string(&abs).ok() } else { None };
            Ok(PreparedWrite {
                display_path: fe.path.clone(), abs_path: abs,
                summary: format!("created ({} lines, {} B)", content.lines().count(), content.len()),
                new_content: if dry_run { String::new() } else { content.clone() },
                diff_preview: None, rollback_prev,
            })
        }
        (None, Some(hunks)) => {
            if hunks.is_empty() { return Err(format!("{}: hunks array is empty", fe.path)); }
            let raw = fs::read_to_string(&abs).map_err(|e| format!("{}: read failed: {e}", fe.path))?;
            let (norm, uses_crlf) = norm_eol_detect(&raw);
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
            let new_content = if dry_run {
                String::new()
            } else {
                let cap = norm.len() + if uses_crlf { norm.len() / 24 } else { 128 };
                let (mut out, mut cur) = (String::with_capacity(cap), 0usize);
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
                display_path: fe.path.clone(), abs_path: abs, new_content,
                summary: format!("updated ({match_total} matches), lines {delta:+}"),
                diff_preview, rollback_prev: keep_rollback.then_some(raw),
            })
        }
    }
}

fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_name = format!(".{fname}.agytmp.{}.{seq}", std::process::id());
    let tmp = parent.map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));
    if let Err(e) = fs::write(&tmp, content.as_bytes()) {
        if e.kind() == io::ErrorKind::NotFound {
            if let Some(p) = parent { fs::create_dir_all(p).map_err(|ce| format!("mkdir {}: {ce}", p.display()))?; }
            fs::write(&tmp, content.as_bytes()).map_err(|we| format!("write temp: {we}"))?;
        } else {
            return Err(format!("write temp: {e}"));
        }
    }
    if let Err(e) = atomic_replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("atomic replace {}: {e}", path.display()));
    }
    invalidate_path(path);
    Ok(())
}

fn drain_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let (mut out, mut chunk) = (Vec::new(), [0u8; 8192]);
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 { break; }
        if out.len() < cap { out.extend_from_slice(&chunk[..n.min(cap - out.len())]); }
    }
    out
}

/// Zero-poll Win32 `WaitForSingleObject` + Job-Object tree-kill bounded child process runner.
pub fn run_captured_timeout(
    prog: &str, args: &[&str], cwd: Option<&Path>, timeout: Duration, capture_stderr: bool,
) -> io::Result<(Option<i32>, String, u128)> {
    let t0 = Instant::now();
    let mut c = Command::new(prog);
    if prog == "cmd" && args.len() == 2 && args[0] == "/C" { c.arg("/C").raw_arg(args[1]); } else { c.args(args); }
    c.stdout(Stdio::piped()).stderr(if capture_stderr { Stdio::piped() } else { Stdio::null() });
    if let Some(dir) = cwd { c.current_dir(dir); }
    let mut child = c.spawn()?;
    let job = JobGuard::attach(child.as_raw_handle() as Handle);
    let (so, se) = (child.stdout.take(), child.stderr.take());
    let ho = thread::spawn(move || so.map(|r| drain_bounded(r, MAX_STREAM_BYTES)).unwrap_or_default());
    let he = thread::spawn(move || se.map(|r| drain_bounded(r, MAX_STREAM_BYTES)).unwrap_or_default());

    let code = if wait_handle_timeout(child.as_raw_handle() as Handle, timeout.as_millis().min(u32::MAX as u128) as u32) {
        child.wait().ok().and_then(|s| s.code()).or(Some(-1))
    } else {
        if let Some(ref j) = job { j.terminate(); } else { let _ = child.kill(); }
        let _ = child.wait();
        None
    };
    let (out_b, err_b) = if code.is_some() || job.is_some() {
        (ho.join().unwrap_or_default(), he.join().unwrap_or_default())
    } else { (Vec::new(), Vec::new()) };
    let mut combined = String::from_utf8_lossy(&out_b).into_owned();
    let err_s = String::from_utf8_lossy(&err_b).into_owned();
    if !err_s.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') { combined.push('\n'); }
        combined.push_str(&err_s);
    }
    Ok((code, combined, t0.elapsed().as_millis()))
}

fn can_spawn_direct(cmd: &str) -> bool {
    const BUILTINS: &[&str] = &["echo", "dir", "del", "type", "set", "cd", "copy", "move", "mkdir", "rmdir", "cls", "rem", "for", "if", "call"];
    if cmd.bytes().any(|b| matches!(b, b'|' | b'&' | b'>' | b'<' | b';' | b'%' | b'"' | b'\'' | b'^' | b'(' | b')')) { return false; }
    let first = cmd.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    !first.is_empty() && !BUILTINS.contains(&first.as_str())
}

fn compact_verify_text(raw: &str, success: bool) -> String {
    let lines: Vec<&str> = raw.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() { return String::new(); }
    if success {
        let mut keep: Vec<&str> = lines.iter().map(|l| l.trim()).filter(|t| {
            t.starts_with("Finished ") || t.starts_with("test result:") || t.starts_with("warning:")
                || t.contains("passed") || t.contains("OK")
        }).take(6).collect();
        if keep.is_empty() { if let Some(last) = lines.last() { keep.push(last.trim()); } }
        return keep.join(" | ");
    }
    let (mut kept, mut dropped) = (Vec::new(), 0usize);
    for l in &lines {
        if ["Compiling ", "Checking ", "Downloading ", "Fresh ", "Updating ", "Blocking waiting "]
            .iter().any(|p| l.trim().starts_with(p)) { dropped += 1; } else { kept.push(*l); }
    }
    if dropped > 0 { format!("(collapsed {dropped} build lines)\n{}", kept.join("\n")) } else { kept.join("\n") }
}

fn run_verify_cmd(cmd: &str, cwd: Option<&str>, timeout_sec: u64, max_chars: usize, compact: bool) -> String {
    let trimmed = cmd.trim();
    if trimmed.is_empty() { return "verify skipped: empty command".into(); }
    let (cwd_p, timeout) = (cwd.filter(|s| !s.trim().is_empty()).map(Path::new), Duration::from_secs(timeout_sec.clamp(2, 150)));
    let res = if can_spawn_direct(trimmed) {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        run_captured_timeout(parts[0], &parts[1..], cwd_p, timeout, true)
            .or_else(|_| run_captured_timeout("cmd", &["/C", trimmed], cwd_p, timeout, true))
    } else {
        run_captured_timeout("cmd", &["/C", trimmed], cwd_p, timeout, true)
    };
    let (code, combined, ms) = match res { Ok(r) => r, Err(e) => return format!("verify `{trimmed}` spawn failed: {e}") };
    let processed = if compact { compact_verify_text(&combined, code == Some(0)) } else { combined.trim().to_string() };
    let capped = if processed.len() > max_chars {
        let head = processed.floor_char_boundary(max_chars * 2 / 3);
        let tail = processed.ceil_char_boundary(processed.len().saturating_sub(max_chars.saturating_sub(head + 40)));
        format!("{}\n... [truncated {} B] ...\n{}", &processed[..head], tail.saturating_sub(head), &processed[tail..])
    } else { processed };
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

    let (mut lines, mut written_idx) = (Vec::new(), Vec::new());
    for (idx, pw) in prepared.iter().enumerate() {
        if args.dry_run {
            lines.push(format!("- {} [dry-run]: {}", pw.display_path, pw.summary));
        } else {
            match write_file_atomic(&pw.abs_path, &pw.new_content) {
                Ok(()) => { written_idx.push(idx); lines.push(format!("- {}: {}", pw.display_path, pw.summary)); }
                Err(e) => {
                    errors.push(format!("{}: {e}", pw.display_path));
                    if !args.best_effort {
                        for &prev_i in written_idx.iter().rev() {
                            let prev = &prepared[prev_i];
                            match prev.rollback_prev {
                                Some(ref orig) => { let _ = write_file_atomic(&prev.abs_path, orig); }
                                None => { let _ = fs::remove_file(&prev.abs_path); invalidate_path(&prev.abs_path); }
                            }
                        }
                        return Err(format!("Atomic commit failed (rolled back {} file(s)):\n- {}", written_idx.len(), errors.join("\n- ")));
                    }
                }
            }
        }
        if let Some(ref d) = pw.diff_preview { lines.push(d.trim_end().to_string()); }
    }

    let written = written_idx.len();
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut out = if args.dry_run {
        format!("Dry-run validated {} file(s) in {ms:.2} ms:\n{}", prepared.len(), lines.join("\n"))
    } else {
        format!("Applied edits to {written} file(s) in {ms:.2} ms:\n{}", lines.join("\n"))
    };
    if !errors.is_empty() { let _ = write!(out, "\nErrors ({}):\n- {}", errors.len(), errors.join("\n- ")); }

    if !args.dry_run && (errors.is_empty() || args.best_effort) && written > 0 {
        let mut cmds: Vec<&str> = Vec::new();
        if let Some(ref c) = args.verify { if !c.trim().is_empty() { cmds.push(c.as_str()); } }
        if let Some(ref extra) = args.verify_cmds { for c in extra.iter().take(6) { if !c.trim().is_empty() { cmds.push(c.as_str()); } } }
        if !cmds.is_empty() {
            let (timeout, max_c, compact, cwd_opt) = (
                args.verify_timeout_sec.unwrap_or(60), args.max_verify_chars.unwrap_or(4000),
                args.compact_verify.unwrap_or(true), args.cwd.as_deref(),
            );
            let vres: Vec<String> = if cmds.len() == 1 {
                vec![run_verify_cmd(cmds[0], cwd_opt, timeout, max_c, compact)]
            } else {
                let per = (max_c / cmds.len()).max(600);
                thread::scope(|s| {
                    let hs: Vec<_> = cmds.iter().map(|&c| s.spawn(move || run_verify_cmd(c, cwd_opt, timeout, per, compact))).collect();
                    hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
                })
            };
            out.push_str("\n\n"); out.push_str(&vres.join("\n"));
        }
    }
    Ok(out)
}
