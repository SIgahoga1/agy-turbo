//! Unified RAM-cached File/Outline/Explore/Snapshot engine:
//! Lock-free lazy-LRU `FsCache` (64 MiB, zero-copy `Arc<String>`, unified Unicode keys),
//! AVX2 two-byte SIMD search + L1 tiling + streaming 512 KiB..4 MiB search,
//! stateful multi-language outliner, match-centered explore snippets with contextLines/pathFilter,
//! and OneDrive/ProjFS-aware `SessionStart` snapshot.

use crate::edits::{resolve_path, run_captured_timeout};
use crate::nt::{
    fast_file_sig, for_each_dir_entry, open_dir, open_dir_relative, walk_dirs_parallel,
    DIR_BUF_WORDS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024;
const MAX_STREAM_SEARCH_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OUTLINE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_EXPLORE_WALK_FILES: usize = 5000;
const SKIP_DIRS: &[&str] = &[
    ".git", "node_modules", "target", "dist", "build", ".next",
    ".venv", "venv", "__pycache__", ".idea", ".vscode", "vendor", "pkg",
];
const BIN_EXTS: &[&str] = &[
    "exe", "dll", "pdb", "lib", "obj", "o", "rlib", "rmeta", "png", "jpg", "jpeg", "webp", "gif",
    "ico", "pdf", "zip", "7z", "gz", "tar", "woff", "woff2", "ttf", "otf", "mp3", "mp4", "wav",
    "wasm", "db", "sqlite", "bin",
];

type OutlineItem = (String, PathBuf, Option<(u64, u64)>);

fn should_skip_dir(name: &str) -> bool { SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(name)) }
fn is_binary_ext_ci(ext: &str) -> bool { !ext.is_empty() && BIN_EXTS.iter().any(|b| b.eq_ignore_ascii_case(ext)) }
#[inline] fn trunc(s: &str, max: usize) -> &str { if s.len() <= max { s } else { &s[..s.floor_char_boundary(max)] } }
#[inline] fn starts_with_ci(s: &str, pat: &str) -> bool { s.len() >= pat.len() && s.as_bytes()[..pat.len()].eq_ignore_ascii_case(pat.as_bytes()) }

// ── AVX2 SIMD Byte & Two-Byte Substring Search ──

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_byte_avx2(hay: &[u8], needle: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let (ptr, len, vn, mut i) = (hay.as_ptr(), hay.len(), _mm256_set1_epi8(needle as i8), 0usize);
    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vn)) as u32;
        if m != 0 { return Some(i + m.trailing_zeros() as usize); }
        i += 32;
    }
    hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_byte_avx2(hay: &[u8], needle: u8) -> usize {
    use std::arch::x86_64::*;
    let (ptr, len, vn, mut i, mut cnt) = (hay.as_ptr(), hay.len(), _mm256_set1_epi8(needle as i8), 0usize, 0usize);
    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        cnt += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vn)) as u32).count_ones() as usize;
        i += 32;
    }
    cnt + hay[i..].iter().filter(|&&b| b == needle).count()
}

#[inline]
fn count_byte(hay: &[u8], needle: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    if hay.len() >= 32 && std::is_x86_feature_detected!("avx2") { return unsafe { count_byte_avx2(hay, needle) }; }
    hay.iter().filter(|&&b| b == needle).count()
}

#[inline]
pub fn find_byte(hay: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if hay.len() >= 32 && std::is_x86_feature_detected!("avx2") { return unsafe { find_byte_avx2(hay, needle) }; }
    hay.iter().position(|&b| b == needle)
}

#[inline] fn bytes_match(a: &[u8], b: &[u8], ci: bool) -> bool { if ci { a.eq_ignore_ascii_case(b) } else { a == b } }

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_pat_avx2(hay: &[u8], pat: &[u8], ci: bool) -> Option<usize> {
    use std::arch::x86_64::*;
    let (pl, limit, ptr) = (pat.len(), hay.len() - pat.len() + 1, hay.as_ptr());
    let off2 = if pl > 2 && pat[0] == pat[pl - 1] { pl - 2 } else { pl - 1 };
    let vp0 = _mm256_set1_epi8(pat[0] as i8);
    let vm0 = _mm256_set1_epi8(if ci && pat[0].is_ascii_alphabetic() { 0x20 } else { 0 });
    let vp1 = _mm256_set1_epi8(pat[off2] as i8);
    let vm1 = _mm256_set1_epi8(if ci && pat[off2].is_ascii_alphabetic() { 0x20 } else { 0 });
    let mut i = 0usize;
    while i + 32 <= limit {
        let a = _mm256_or_si256(unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) }, vm0);
        let eq = if off2 == 0 {
            _mm256_cmpeq_epi8(a, vp0)
        } else {
            let b = _mm256_or_si256(unsafe { _mm256_loadu_si256(ptr.add(i + off2) as *const __m256i) }, vm1);
            _mm256_and_si256(_mm256_cmpeq_epi8(a, vp0), _mm256_cmpeq_epi8(b, vp1))
        };
        let mut m = _mm256_movemask_epi8(eq) as u32;
        while m != 0 {
            let pos = i + m.trailing_zeros() as usize;
            if pl <= 1 || bytes_match(&hay[pos..pos + pl], pat, ci) { return Some(pos); }
            m &= m - 1;
        }
        i += 32;
    }
    (i..limit).find(|&pos| bytes_match(&hay[pos..pos + pl], pat, ci))
}

fn find_pat_bytes(hay: &[u8], pat: &[u8], ci: bool) -> Option<usize> {
    if hay.len() < pat.len() || pat.is_empty() { return None; }
    #[cfg(target_arch = "x86_64")]
    if hay.len() >= 32 + pat.len() && std::is_x86_feature_detected!("avx2") { return unsafe { find_pat_avx2(hay, pat, ci) }; }
    (0..=hay.len() - pat.len()).find(|&pos| bytes_match(&hay[pos..pos + pat.len()], pat, ci))
}

// ── Lock-Free Lazy-LRU Zero-Copy File Cache (Unified Unicode Keys) ──

#[inline]
fn push_norm_key_str(out: &mut String, s: &str) {
    if s.is_ascii() {
        out.reserve(s.len());
        for b in s.bytes() { out.push(if b == b'/' { '\\' } else { (b as char).to_ascii_lowercase() }); }
    } else {
        for ch in s.chars() {
            if ch == '/' { out.push('\\'); }
            else { for lc in ch.to_lowercase() { out.push(lc); } }
        }
    }
}

pub fn lexical_path_key(abs: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for c in abs.components() {
        match c {
            std::path::Component::Prefix(p) => {
                let s = p.as_os_str().to_string_lossy();
                let mut seg = String::with_capacity(s.len());
                push_norm_key_str(&mut seg, s.strip_prefix(r"\\?\").unwrap_or(&s));
                parts.push(seg);
            }
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => { if parts.len() > 1 { parts.pop(); } }
            std::path::Component::Normal(n) => {
                let s = n.to_string_lossy();
                let mut seg = String::with_capacity(s.len());
                push_norm_key_str(&mut seg, &s);
                parts.push(seg);
            }
        }
    }
    parts.join("\\")
}

fn fill_rel_key(key_buf: &mut String, base_len: usize, rel: &str) {
    key_buf.truncate(base_len);
    push_norm_key_str(key_buf, rel);
}

static CACHE_TICK: AtomicU64 = AtomicU64::new(1);
#[inline] fn next_tick() -> u64 { CACHE_TICK.fetch_add(1, Ordering::Relaxed) }

struct CachedFile {
    len: u64,
    sig: u64,
    line_count: usize,
    non_text: bool,
    last_used: AtomicU64,
    text: Option<Arc<String>>,
    outline_body: Option<Arc<String>>,
}
struct CacheState { map: HashMap<String, CachedFile>, total_bytes: usize }
static FS_CACHE: OnceLock<RwLock<CacheState>> = OnceLock::new();
fn fs_cache() -> &'static RwLock<CacheState> { FS_CACHE.get_or_init(|| RwLock::new(CacheState { map: HashMap::new(), total_bytes: 0 })) }

#[inline]
fn entry_bytes(key_len: usize, e: &CachedFile) -> usize {
    key_len + 192 + e.text.as_ref().map_or(0, |s| s.len()) + e.outline_body.as_ref().map_or(0, |s| s.len())
}

#[inline]
fn touch_lru(c: &CachedFile, tick: u64) {
    let prev = c.last_used.load(Ordering::Relaxed);
    if tick.saturating_sub(prev) >= 64 {
        c.last_used.store(tick, Ordering::Relaxed);
    }
}

pub fn invalidate_path(abs: &Path) {
    let key = lexical_path_key(abs);
    if let Ok(mut g) = fs_cache().write() {
        if let Some(old) = g.map.remove(&key) {
            g.total_bytes = g.total_bytes.saturating_sub(entry_bytes(key.len(), &old));
        }
    }
}

fn insert_cache_batch(entries: Vec<(String, CachedFile)>) {
    if entries.is_empty() { return; }
    let max_single = MAX_INDEX_FILE_BYTES as usize + 65_536;
    let incoming: Vec<(String, CachedFile, usize)> = entries
        .into_iter()
        .filter_map(|(k, e)| {
            let sz = entry_bytes(k.len(), &e);
            (sz <= max_single).then_some((k, e, sz))
        })
        .collect();
    if incoming.is_empty() { return; }
    let incoming_total: usize = incoming.iter().map(|(_, _, sz)| *sz).sum();

    if let Ok(mut g) = fs_cache().write() {
        if g.total_bytes + incoming_total > MAX_CACHE_BYTES && !g.map.is_empty() {
            let mut by_age: Vec<(u64, String)> = g.map.iter().map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone())).collect();
            by_age.sort_unstable_by_key(|(t, _)| *t);
            let target = (MAX_CACHE_BYTES * 3 / 4).saturating_sub(incoming_total.min(MAX_CACHE_BYTES / 2));
            for (_, old_k) in by_age {
                if g.total_bytes <= target { break; }
                if let Some(old) = g.map.remove(&old_k) {
                    g.total_bytes = g.total_bytes.saturating_sub(entry_bytes(old_k.len(), &old));
                }
            }
        }
        for (key, entry, added) in incoming {
            let klen = key.len();
            if let Some(old) = g.map.insert(key, entry) {
                g.total_bytes = g.total_bytes.saturating_sub(entry_bytes(klen, &old));
            }
            g.total_bytes += added;
        }
    }
}

fn lookup_in_guard(g: &CacheState, key: &str, len: u64, sig: u64, tick: u64) -> Option<Option<Arc<String>>> {
    let c = g.map.get(key)?;
    if c.len != len || c.sig != sig { return None; }
    touch_lru(c, tick);
    if c.non_text { Some(None) } else { c.text.as_ref().map(|t| Some(Arc::clone(t))) }
}

/// Loads UTF-8 text for cache. Never caches transient `fs::read` I/O errors as `non_text`.
fn load_text_for_cache(abs: &Path, len: u64, sig: u64) -> (Option<Arc<String>>, Option<CachedFile>) {
    let tick = next_tick();
    let Ok(bytes) = fs::read(abs) else { return (None, None); };
    let neg = CachedFile { len, sig, line_count: 0, non_text: true, last_used: AtomicU64::new(tick), text: None, outline_body: None };
    if bytes.iter().take(512).any(|&b| b == 0) { return (None, Some(neg)); }
    match String::from_utf8(bytes) {
        Ok(s) => {
            let lc = s.lines().count();
            let arc = Arc::new(s);
            (Some(Arc::clone(&arc)), Some(CachedFile { len, sig, line_count: lc, non_text: false, last_used: AtomicU64::new(tick), text: Some(arc), outline_body: None }))
        }
        Err(_) => (None, Some(neg)),
    }
}

// ── Stateful Multi-Language Outliner & Slice Engine ──

fn strip_leading_rust_attrs(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        if !t.starts_with("#[") { return t; }
        let (mut depth, mut end) = (0usize, None);
        for (i, b) in t.bytes().enumerate() {
            match b {
                b'[' => depth += 1,
                b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 { end = Some(i + 1); break; }
                }
                _ => {}
            }
        }
        let Some(pos) = end else { return t; };
        s = &t[pos..];
    }
}

fn is_rust_outline(trimmed: &str) -> bool {
    let mut s = strip_leading_rust_attrs(trimmed);
    if s.is_empty() { return false; }
    // Peel visibility `pub` or `pub(...)`
    if let Some(rest) = s.strip_prefix("pub") {
        if let Some(after) = rest.strip_prefix('(') {
            if let Some(close) = after.find(')') {
                s = after[close + 1..].trim_start();
            }
        } else if rest.starts_with(char::is_whitespace) {
            s = rest.trim_start();
        }
    }
    // Peel modifiers before item keyword
    loop {
        if let Some(r) = s.strip_prefix("default ") { s = r.trim_start(); }
        else if let Some(r) = s.strip_prefix("async ") { s = r.trim_start(); }
        else if let Some(r) = s.strip_prefix("unsafe ") { s = r.trim_start(); }
        else if let Some(r) = s.strip_prefix("const ") {
            let r = r.trim_start();
            if r.starts_with("fn ") || r.starts_with("unsafe ") || r.starts_with("extern ") { s = r; }
            else { return true; } // `const NAME: ...`
        } else if let Some(r) = s.strip_prefix("extern ") {
            let r = r.trim_start();
            if let Some(q) = r.strip_prefix('"') {
                if let Some(endq) = q.find('"') { s = q[endq + 1..].trim_start(); } else { break; }
            } else { s = r; }
        } else {
            break;
        }
    }
    ["fn ", "struct ", "enum ", "trait ", "impl ", "impl<", "mod ", "type ", "static ", "macro_rules!"]
        .iter().any(|p| s.starts_with(p))
}

fn is_ts_js_class_method(trimmed: &str) -> bool {
    const CTRL: &[&str] = &[
        "if", "for", "while", "switch", "catch", "return", "else", "try", "do", "new",
        "throw", "await", "super", "typeof", "delete", "void", "case", "yield", "import", "export",
    ];
    let mut s = trimmed;
    loop {
        let mut advanced = false;
        for kw in ["public ", "private ", "protected ", "static ", "readonly ", "async ", "override ", "abstract ", "get ", "set "] {
            if let Some(r) = s.strip_prefix(kw) { s = r.trim_start(); advanced = true; break; }
        }
        if !advanced { break; }
    }
    s = s.trim_start_matches('*').trim_start();
    let Some(paren) = s.find('(') else { return false; };
    let head = s[..paren].trim();
    let head = head.split('<').next().unwrap_or(head).trim();
    if head.is_empty() || CTRL.contains(&head) { return false; }
    head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'#')
        && !head.as_bytes()[0].is_ascii_digit()
        && (trimmed.contains('{') || trimmed.ends_with(')') || trimmed.contains("):"))
}

fn is_c_cpp_outline(indent: usize, trimmed: &str) -> bool {
    if indent <= 4 && ["class ", "struct ", "enum ", "namespace ", "template<", "template <", "#define ", "typedef ", "using "]
        .iter().any(|p| trimmed.starts_with(p))
    {
        return true;
    }
    if indent == 0 && !trimmed.starts_with("//") && !trimmed.starts_with('#') && !trimmed.starts_with('}') {
        const BAD: &[&str] = &["if", "for", "while", "switch", "return", "else", "case", "goto", "do"];
        if let Some(lp) = trimmed.find('(') {
            let before = trimmed[..lp].trim();
            let first = before.split_whitespace().next().unwrap_or("");
            if !first.is_empty() && !BAD.contains(&first) && before.contains(char::is_whitespace)
                && (trimmed.contains(')') || trimmed.ends_with('('))
                && !before.contains('=')
            {
                return true;
            }
        }
    }
    false
}

fn strip_toml_comment(s: &str) -> &str {
    let mut in_sq = false;
    let mut in_dq = false;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'\'' if !in_dq => in_sq = !in_sq,
            b'"' if !in_sq => in_dq = !in_dq,
            b'#' if !in_sq && !in_dq => return s[..i].trim_end(),
            _ => {}
        }
    }
    s
}

fn is_fallback_outline(indent: usize, trimmed: &str) -> bool {
    if ["fn ", "function ", "def ", "class "].iter().any(|p| trimmed.starts_with(p)) { return true; }
    if indent == 0 && !trimmed.starts_with('#') {
        // Shell function: `foo() {` or `foo ()`
        if let Some(lp) = trimmed.find("()") {
            let name = trimmed[..lp].trim();
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return true;
            }
        }
        // Makefile target: `build: deps` (not `VAR :=` / `+=` / `?=` / URL)
        if let Some(col) = trimmed.find(':') {
            let after = trimmed.as_bytes().get(col + 1).copied();
            let target = &trimmed[..col];
            if !target.is_empty() && !target.contains(char::is_whitespace)
                && !matches!(after, Some(b'=') | Some(b'/'))
                && !target.ends_with('+') && !target.ends_with('?')
                && target.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
            {
                return true;
            }
        }
    }
    false
}

fn compute_outline_body(ext: &str, text: &str) -> (usize, Arc<String>) {
    let (mut body, mut total_hits, mut total_lines) = (String::with_capacity(512), 0usize, 0usize);
    let mut md_fence: Option<(u8, usize)> = None;
    let mut in_block_comment = false;
    let mut py_doc: Option<&'static str> = None;
    let mut ts_class_braces: Option<i32> = None;

    let c_like = matches!(
        ext,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "go"
            | "c" | "h" | "cpp" | "hpp" | "java" | "cs" | "kt" | "swift"
            | "css" | "scss" | "less"
    );

    for (idx, orig_raw) in text.lines().enumerate() {
        total_lines = idx + 1;
        let raw = if idx == 0 { orig_raw.strip_prefix('\u{FEFF}').unwrap_or(orig_raw) } else { orig_raw };
        let trimmed = raw.trim();
        if trimmed.is_empty() { continue; }
        let indent = raw.len() - raw.trim_start().len();

        // Markdown fenced code blocks (``` / ~~~)
        if matches!(ext, "md" | "markdown") {
            let b0 = trimmed.as_bytes()[0];
            if b0 == b'`' || b0 == b'~' {
                let run = trimmed.bytes().take_while(|&b| b == b0).count();
                if run >= 3 {
                    match md_fence {
                        None => { md_fence = Some((b0, run)); continue; }
                        Some((fc, fl)) if fc == b0 && run >= fl && trimmed[run..].trim().is_empty() => {
                            md_fence = None; continue;
                        }
                        _ => {}
                    }
                }
            }
            if md_fence.is_some() { continue; }
        }

        // C-like block comments /* ... */
        if c_like {
            if in_block_comment {
                if trimmed.contains("*/") { in_block_comment = false; }
                continue;
            }
            if trimmed.starts_with("//") { continue; }
            if let Some(rest) = trimmed.strip_prefix("/*") {
                if !rest.contains("*/") { in_block_comment = true; }
                continue;
            }
        }

        // Python multi-line docstrings
        if ext == "py" {
            if let Some(delim) = py_doc {
                if trimmed.matches(delim).count() % 2 == 1 { py_doc = None; }
                continue;
            }
            let mut started_doc = false;
            for delim in ["\"\"\"", "'''"] {
                if trimmed.starts_with(delim) {
                    if trimmed.matches(delim).count() % 2 == 1 { py_doc = Some(delim); }
                    started_doc = true;
                    break;
                }
            }
            if started_doc || trimmed.starts_with('#') { continue; }
        }

        let matched = match ext {
            "rs" => is_rust_outline(trimmed),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
                let top = ["export ", "function ", "async function ", "class ", "interface ", "type ", "enum "]
                    .iter().any(|p| trimmed.starts_with(p))
                    || (trimmed.starts_with("const ") && (trimmed.contains("=>") || trimmed.contains("function(")));
                let method = !top && indent >= 2 && ts_class_braces.is_some() && is_ts_js_class_method(trimmed);
                if trimmed.contains("class ") && (trimmed.starts_with("class ") || trimmed.starts_with("export ")) {
                    let delta = trimmed.bytes().filter(|&b| b == b'{').count() as i32
                        - trimmed.bytes().filter(|&b| b == b'}').count() as i32;
                    ts_class_braces = Some(delta.max(1));
                } else if let Some(depth) = ts_class_braces {
                    let delta = trimmed.bytes().filter(|&b| b == b'{').count() as i32
                        - trimmed.bytes().filter(|&b| b == b'}').count() as i32;
                    let nd = depth + delta;
                    ts_class_braces = (nd > 0).then_some(nd);
                }
                top || method
            }
            "py" => indent <= 4 && ["def ", "async def ", "class "].iter().any(|p| trimmed.starts_with(p)),
            "go" => trimmed.starts_with("func ") || trimmed.starts_with("type "),
            "ps1" | "psm1" => ["function ", "filter ", "class ", "param("].iter().any(|p| starts_with_ci(trimmed, p)),
            "md" | "markdown" => trimmed.starts_with('#'),
            "toml" => {
                let clean = strip_toml_comment(trimmed);
                clean.starts_with('[') && clean.ends_with(']')
            }
            "json" => indent <= 2 && trimmed.starts_with('"') && trimmed.contains("\":"),
            "yaml" | "yml" => indent == 0 && !trimmed.starts_with('#') && trimmed.contains(':'),
            "css" | "scss" | "less" => indent == 0 && (trimmed.ends_with('{') || trimmed.starts_with("@media") || trimmed.starts_with("@keyframes")),
            "c" | "h" | "cpp" | "hpp" => is_c_cpp_outline(indent, trimmed),
            "java" | "cs" | "kt" | "swift" =>
                indent <= 4 && ["class ", "struct ", "enum ", "interface ", "record ", "protocol ", "extension ", "public ", "private ", "protected ", "func ", "fun "]
                    .iter().any(|p| trimmed.starts_with(p)),
            _ => is_fallback_outline(indent, trimmed),
        };

        if matched {
            if total_hits < 80 {
                let pad = if indent >= 2 && !matches!(ext, "md" | "markdown" | "json") { "    " } else { "  " };
                let _ = writeln!(body, "{pad}L{}: {}", idx + 1, trunc(trimmed, 100));
            }
            total_hits += 1;
        }
    }
    if total_hits > 80 {
        let _ = writeln!(body, "  ... (80 of {total_hits} symbols shown)");
    } else if total_hits == 0 {
        body.push_str("  (no top-level symbols detected)\n");
    }
    (total_lines, Arc::new(body))
}

fn outline_cached(display: &str, abs: &Path, known_sig: Option<(u64, u64)>, pending: &mut Vec<(String, CachedFile)>) -> (String, bool) {
    let Some((len, sig)) = known_sig.or_else(|| fast_file_sig(abs)) else {
        return (format!("## {display} (error: file not found or unreadable)\n"), false);
    };
    if len > MAX_OUTLINE_FILE_BYTES { return (format!("## {display} (skipped: {len} B exceeds 4 MiB outline cap)\n"), false); }
    let key = lexical_path_key(abs);
    let mut existing_text = None;
    if let Ok(g) = fs_cache().read() {
        if let Some(c) = g.map.get(&key) {
            if c.len == len && c.sig == sig {
                touch_lru(c, next_tick());
                if c.non_text { return (format!("## {display} (binary/non-UTF8 file, {len} B)\n"), true); }
                if let Some(ref body) = c.outline_body {
                    return (format!("## {display} ({} lines, {len} B)\n{body}", c.line_count), true);
                }
                existing_text = c.text.clone();
            }
        }
    }
    let text_arc = match existing_text {
        Some(t) => t,
        None => match fs::read(abs) {
            Ok(bytes) => {
                if bytes.iter().take(512).any(|&b| b == 0) {
                    pending.push((key, CachedFile { len, sig, line_count: 0, non_text: true, last_used: AtomicU64::new(next_tick()), text: None, outline_body: None }));
                    return (format!("## {display} (binary/non-UTF8 file, {len} B)\n"), false);
                }
                match String::from_utf8(bytes) {
                    Ok(s) => Arc::new(s),
                    Err(_) => {
                        pending.push((key, CachedFile { len, sig, line_count: 0, non_text: true, last_used: AtomicU64::new(next_tick()), text: None, outline_body: None }));
                        return (format!("## {display} (binary/non-UTF8 file, {len} B)\n"), false);
                    }
                }
            }
            Err(e) => return (format!("## {display} (error: {e})\n"), false),
        },
    };
    let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let (line_count, body) = compute_outline_body(&ext, &text_arc);
    let keep_text = (len <= MAX_INDEX_FILE_BYTES).then(|| Arc::clone(&text_arc));
    pending.push((key, CachedFile { len, sig, line_count, non_text: false, last_used: AtomicU64::new(next_tick()), text: keep_text, outline_body: Some(Arc::clone(&body)) }));
    (format!("## {display} ({line_count} lines, {len} B)\n{body}"), false)
}

fn outline_batch(items: &[OutlineItem]) -> Vec<(String, bool)> {
    if items.len() <= 8 {
        let mut pending = Vec::new();
        let res = items.iter().map(|(d, p, sig)| outline_cached(d, p, *sig, &mut pending)).collect();
        insert_cache_batch(pending);
        return res;
    }
    let workers = thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4);
    let chunk_sz = items.len().div_ceil(workers);
    let (results, all_pending) = thread::scope(|s| {
        let hs: Vec<_> = items.chunks(chunk_sz).map(|ch| s.spawn(move || {
            let mut pending = Vec::new();
            let res: Vec<_> = ch.iter().map(|(d, p, sig)| outline_cached(d, p, *sig, &mut pending)).collect();
            (res, pending)
        })).collect();
        let (mut all_r, mut all_p) = (Vec::with_capacity(items.len()), Vec::new());
        for h in hs {
            if let Ok((r, p)) = h.join() { all_r.extend(r); all_p.extend(p); }
        }
        (all_r, all_p)
    });
    insert_cache_batch(all_pending);
    results
}

fn append_capped(out: &mut String, block: &str, max_chars: usize) -> bool {
    if out.len() + block.len() > max_chars {
        let rem = max_chars.saturating_sub(out.len() + 28);
        if rem > 32 { out.push_str(trunc(block, rem)); }
        out.push_str("\n... [output capped]");
        return true;
    }
    out.push_str(block);
    false
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuickOutlineArgs {
    pub cwd: Option<String>,
    pub paths: Vec<String>,
    #[serde(alias = "max_chars")]
    pub max_chars: Option<usize>,
}

pub fn execute_quick_outline(args: QuickOutlineArgs) -> Result<String, String> {
    let t0 = Instant::now();
    if args.paths.is_empty() { return Err("paths array is empty".into()); }
    if args.paths.len() > 40 { return Err("max 40 paths per quick_outline call".into()); }
    let max_c = args.max_chars.unwrap_or(8500).clamp(500, 12000);
    let items: Vec<OutlineItem> = args.paths.iter().map(|p| (p.clone(), resolve_path(args.cwd.as_deref(), p), None)).collect();
    let results = outline_batch(&items);
    let cached = results.iter().filter(|(_, c)| *c).count();
    let mut out = format!(
        "[quick_outline: {} file(s){} in {:.2} ms]\n",
        args.paths.len(), if cached > 0 { format!(" ({cached} cached)") } else { String::new() },
        t0.elapsed().as_secs_f64() * 1000.0
    );
    for (block, _) in results { if append_capped(&mut out, &block, max_c) { break; } }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadSlicesArgs {
    pub cwd: Option<String>,
    pub outlines: Option<Vec<String>>,
    #[serde(alias = "line_ranges")]
    pub line_ranges: Option<Vec<String>>,
    #[serde(alias = "max_chars")]
    pub max_chars: Option<usize>,
}

fn parse_line_range_spec(spec: &str) -> Result<(String, Vec<(usize, usize)>), String> {
    let b = spec.as_bytes();
    let from = if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') { 3 } else { 0 };
    let colon = from + spec[from..].rfind(':').ok_or_else(|| format!("invalid lineRange '{spec}': expected path:start-end"))?;
    if colon == 0 { return Err(format!("invalid lineRange '{spec}': empty path")); }
    let mut ranges = Vec::new();
    for seg in spec[colon + 1..].split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (s, e) = if let Some((a, b)) = seg.split_once('-') {
            (a.trim().parse::<usize>().map_err(|_| format!("bad start in '{spec}'"))?,
             b.trim().parse::<usize>().map_err(|_| format!("bad end in '{spec}'"))?)
        } else { let n = seg.parse::<usize>().map_err(|_| format!("bad line in '{spec}'"))?; (n, n) };
        if s == 0 || e < s { return Err(format!("invalid range {s}-{e} in '{spec}'")); }
        ranges.push((s, e));
    }
    if ranges.is_empty() { return Err(format!("no ranges in '{spec}'")); }
    Ok((spec[..colon].to_string(), ranges))
}

fn slice_from_file(abs: &Path, display: &str, ranges: &[(usize, usize)]) -> String {
    let max_needed = ranges.iter().map(|(_, e)| *e).max().unwrap_or(0);
    let mut block = format!("## {display}\n");
    let mut seen = 0usize;
    if let Some((len, sig)) = fast_file_sig(abs) {
        if len <= MAX_INDEX_FILE_BYTES {
            let key = lexical_path_key(abs);
            let tick = next_tick();
            let cached = fs_cache().read().ok().and_then(|g| lookup_in_guard(&g, &key, len, sig, tick));
            let text_opt = match cached {
                Some(hit) => hit,
                None => {
                    let (t, e_opt) = load_text_for_cache(abs, len, sig);
                    if let Some(e) = e_opt { insert_cache_batch(vec![(key, e)]); }
                    t
                }
            };
            if let Some(arc) = text_opt {
                for (idx, line) in arc.lines().enumerate() {
                    seen = idx + 1;
                    if ranges.iter().any(|&(s, e)| seen >= s && seen <= e) { let _ = writeln!(block, "{seen}: {line}"); }
                    if seen >= max_needed { break; }
                }
                for &(s, e) in ranges { if s > seen { let _ = writeln!(block, "  [L{s}-L{e}: out of range (file has {seen} lines)]"); } }
                return block;
            }
        }
    }
    let Ok(f) = fs::File::open(abs) else { return format!("## {display} (error: cannot open file)\n"); };
    let (mut reader, mut line) = (BufReader::new(f), String::new());
    while seen < max_needed {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                seen += 1;
                if ranges.iter().any(|&(s, e)| seen >= s && seen <= e) {
                    let _ = writeln!(block, "{seen}: {}", line.trim_end_matches(&['\r', '\n'][..]));
                }
            }
            Err(e) => { let _ = writeln!(block, "  [read error at L{}: {e}]", seen + 1); break; }
        }
    }
    for &(s, e) in ranges { if s > seen { let _ = writeln!(block, "  [L{s}-L{e}: out of range (file has {seen} lines)]"); } }
    block
}

pub fn execute_read_slices(args: ReadSlicesArgs) -> Result<String, String> {
    let t0 = Instant::now();
    let (max_c, cwd) = (args.max_chars.unwrap_or(8500).clamp(500, 12000), args.cwd.as_deref());
    let mut sections = Vec::new();
    if let Some(ref outlines) = args.outlines {
        if !outlines.is_empty() {
            let items: Vec<OutlineItem> = outlines.iter().take(40).map(|p| (p.clone(), resolve_path(cwd, p), None)).collect();
            sections.extend(outline_batch(&items).into_iter().map(|(s, _)| s));
        }
    }
    if let Some(ref specs) = args.line_ranges {
        for spec in specs {
            let (p, ranges) = parse_line_range_spec(spec)?;
            sections.push(slice_from_file(&resolve_path(cwd, &p), &p, &ranges));
        }
    }
    if sections.is_empty() { return Err("provide at least one of `outlines` or `lineRanges`".into()); }
    let mut out = format!("[read_slices in {:.2} ms]\n", t0.elapsed().as_secs_f64() * 1000.0);
    for sec in sections { if append_capped(&mut out, &sec, max_c) { break; } }
    Ok(out)
}

// ── Fused Parallel NT Walk + AVX2 L1-Tiled & Large-File Streaming Search Engine ──

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExploreArgs {
    pub cwd: Option<String>,
    pub path: Option<String>,
    pub query: Option<String>,
    #[serde(default = "default_true", alias = "ignore_case")]
    pub ignore_case: bool,
    pub exts: Option<Vec<String>>,
    #[serde(alias = "path_filter")]
    pub path_filter: Option<String>,
    #[serde(alias = "context_lines")]
    pub context_lines: Option<usize>,
    #[serde(alias = "max_depth")]
    pub max_depth: Option<usize>,
    #[serde(alias = "max_files")]
    pub max_files: Option<usize>,
    #[serde(default = "default_true", alias = "with_outlines")]
    pub with_outlines: bool,
    #[serde(alias = "max_chars")]
    pub max_chars: Option<usize>,
}
fn default_true() -> bool { true }

/// Splits pipe-delimited query while honouring `\|` as a literal `|` (leaving all other `\` intact for Windows paths).
fn split_query_terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = q.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if ch == '|' {
            let t = cur.trim();
            if !t.is_empty() { out.push(t.to_string()); }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let t = cur.trim();
    if !t.is_empty() { out.push(t.to_string()); }
    out
}

struct PathFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}
impl PathFilter {
    fn parse(raw: Option<&str>) -> Option<Self> {
        let raw = raw?.trim();
        if raw.is_empty() { return None; }
        let (mut include, mut exclude) = (Vec::new(), Vec::new());
        for seg in raw.split('|').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(neg) = seg.strip_prefix('!') {
                let n = neg.trim().to_lowercase();
                if !n.is_empty() { exclude.push(n); }
            } else {
                include.push(seg.to_lowercase());
            }
        }
        (!include.is_empty() || !exclude.is_empty()).then_some(Self { include, exclude })
    }
    fn matches(&self, rel: &str) -> bool {
        let lower = if rel.is_ascii() { rel.to_ascii_lowercase() } else { rel.to_lowercase() };
        if self.exclude.iter().any(|ex| lower.contains(ex.as_str())) { return false; }
        self.include.is_empty() || self.include.iter().any(|inc| lower.contains(inc.as_str()))
    }
}

enum Pattern { Exact(Vec<u8>), AsciiCi(Vec<u8>), UnicodeCi(String) }
impl Pattern {
    fn new(raw: &str, ci: bool) -> Self {
        if !ci { Self::Exact(raw.as_bytes().to_vec()) }
        else if raw.is_ascii() { Self::AsciiCi(raw.to_ascii_lowercase().into_bytes()) }
        else { Self::UnicodeCi(raw.to_lowercase()) }
    }
    fn has_newline(&self) -> bool {
        match self { Self::Exact(b) | Self::AsciiCi(b) => b.contains(&b'\n'), Self::UnicodeCi(s) => s.contains('\n') }
    }
    #[inline]
    fn find_in(&self, text: &str, from: usize) -> Option<usize> {
        let sub = text.get(from..)?;
        match self {
            Self::Exact(b) => find_pat_bytes(sub.as_bytes(), b, false).map(|off| from + off),
            Self::AsciiCi(b) => find_pat_bytes(sub.as_bytes(), b, true).map(|off| from + off),
            Self::UnicodeCi(p) => {
                let base = text.as_ptr() as usize;
                for line in sub.split('\n') {
                    if line.to_lowercase().contains(p.as_str()) { return Some(line.as_ptr() as usize - base); }
                }
                None
            }
        }
    }
}

fn format_centered_snippet(raw_line: &str, match_col_in_raw: usize) -> String {
    let trimmed_start = raw_line.trim_start();
    let lead_ws = raw_line.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    if trimmed.len() <= 96 { return trimmed.to_string(); }
    let mcol = match_col_in_raw.saturating_sub(lead_ws).min(trimmed.len());
    if mcol <= 60 {
        return format!("{}...", trunc(trimmed, 96));
    }
    let start = trimmed.floor_char_boundary(mcol.saturating_sub(32));
    let end = trimmed.ceil_char_boundary((mcol + 56).min(trimmed.len()));
    let mut s = String::with_capacity(end - start + 8);
    if start > 0 { s.push_str("..."); }
    s.push_str(&trimmed[start..end]);
    if end < trimmed.len() { s.push_str("..."); }
    s
}

/// L1-tiled multi-pattern SIMD line extractor with match-centered snippets, distinct-pattern bitmask,
/// total hit counter (up to 100), and optional merged `contextLines` (`L39|` vs `L40:`).
fn find_matching_lines(
    text: &str, ps: &[Pattern], cursors: &mut Vec<Option<usize>>,
    max_shown: usize, ctx_lines: usize, line_base: usize,
) -> (Vec<String>, u64, usize) {
    let bytes = text.as_bytes();
    let mut raw_hits: Vec<(usize, usize, usize, usize)> = Vec::new(); // (line_no, ls, le, m)
    let (mut distinct_mask, mut total_hits, mut line_no, mut counted_to) = (0u64, 0usize, line_base, 0usize);
    const MAX_COUNT_HITS: usize = 100;

    let mut scan = |off: usize, end: usize| {
        let win = &text[off..end];
        cursors.clear();
        cursors.extend(ps.iter().map(|p| p.find_in(win, 0)));
        while total_hits < MAX_COUNT_HITS {
            let mut best: Option<usize> = None;
            for &c in cursors.iter() {
                if let Some(pos) = c {
                    if best.is_none_or(|b| pos < b) { best = Some(pos); }
                }
            }
            let Some(rel_m) = best else { break; };
            let m = off + rel_m;
            line_no += count_byte(&bytes[counted_to..m], b'\n');
            let ls = bytes[..m].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            let le = find_byte(&bytes[m..], b'\n').map_or(bytes.len(), |i| m + i);
            let line_rel_end = le.min(end) - off;
            for (pi, &c) in cursors.iter().enumerate() {
                if c.is_some_and(|pos| pos <= line_rel_end) {
                    distinct_mask |= 1u64 << (pi.min(63));
                }
            }
            if raw_hits.len() < max_shown { raw_hits.push((line_no, ls, le, m)); }
            total_hits += 1;
            if le >= bytes.len() { counted_to = bytes.len(); break; }
            let next_global = le + 1;
            line_no += 1;
            counted_to = next_global;
            if next_global >= end { break; }
            let next_rel = next_global - off;
            for (pat, cur) in ps.iter().zip(cursors.iter_mut()) {
                if cur.is_some_and(|c| c < next_rel) { *cur = pat.find_in(win, next_rel); }
            }
        }
        total_hits < MAX_COUNT_HITS
    };

    if ps.len() > 1 && text.len() > 16_384 && ps.iter().all(|p| !p.has_newline()) {
        let mut off = 0usize;
        while off < bytes.len() {
            let target = (off + 16_384).min(bytes.len());
            let end = if target >= bytes.len() { bytes.len() }
                else { find_byte(&bytes[target..], b'\n').map_or(bytes.len(), |r| target + r + 1) };
            if !scan(off, end) { break; }
            off = end;
        }
    } else {
        scan(0, text.len());
    }

    if raw_hits.is_empty() { return (Vec::new(), distinct_mask, 0); }

    if ctx_lines == 0 {
        let out = raw_hits.into_iter().map(|(ln, ls, le, m)| {
            let snip = format_centered_snippet(text[ls..le].trim_end_matches('\r'), m - ls);
            format!("L{ln}: {snip}")
        }).collect();
        return (out, distinct_mask, total_hits);
    }

    // Build merged context windows around shown hits without duplicating lines.
    let mut rendered: BTreeMap<usize, String> = BTreeMap::new();
    for &(ln, ls, le, m) in &raw_hits {
        let snip = format_centered_snippet(text[ls..le].trim_end_matches('\r'), m - ls);
        rendered.insert(ln, format!("L{ln}: {snip}"));
        // Preceding context lines
        let mut cur_end = ls;
        for step in 1..=ctx_lines {
            if cur_end == 0 { break; }
            let prev_nl = cur_end - 1;
            let prev_ls = bytes[..prev_nl].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            let ctx_ln = ln - step;
            rendered.entry(ctx_ln).or_insert_with(|| {
                format!("L{ctx_ln}| {}", trunc(text[prev_ls..prev_nl].trim_end_matches('\r').trim(), 96))
            });
            cur_end = prev_ls;
        }
        // Following context lines
        let mut cur_start = le;
        for step in 1..=ctx_lines {
            if cur_start >= bytes.len() { break; }
            let next_ls = cur_start + 1;
            if next_ls >= bytes.len() { break; }
            let next_le = find_byte(&bytes[next_ls..], b'\n').map_or(bytes.len(), |i| next_ls + i);
            let ctx_ln = ln + step;
            rendered.entry(ctx_ln).or_insert_with(|| {
                format!("L{ctx_ln}| {}", trunc(text[next_ls..next_le].trim_end_matches('\r').trim(), 96))
            });
            cur_start = next_le;
        }
    }
    (rendered.into_values().collect(), distinct_mask, total_hits)
}

/// Uncached streaming AVX2 search for large text files in `(512 KiB .. 4 MiB]` (keeps `FsCache` bounded).
fn stream_search_large_file(
    abs: &Path, ps: &[Pattern], cursors: &mut Vec<Option<usize>>, max_shown: usize, ctx_lines: usize,
) -> (Vec<String>, u64, usize) {
    let Ok(mut f) = fs::File::open(abs) else { return (Vec::new(), 0, 0); };
    let mut probe = [0u8; 8192];
    let Ok(n0) = f.read(&mut probe) else { return (Vec::new(), 0, 0); };
    if n0 == 0 || probe[..n0].contains(&0) { return (Vec::new(), 0, 0); }

    let mut buf = Vec::with_capacity(64 * 1024 + 4096);
    buf.extend_from_slice(&probe[..n0]);
    let mut raw_chunk = [0u8; 64 * 1024];
    let (mut out_lines, mut mask, mut total, mut line_base) = (Vec::new(), 0u64, 0usize, 1usize);
    let mut eof = false;

    loop {
        while !eof && buf.len() < 64 * 1024 {
            match f.read(&mut raw_chunk) {
                Ok(0) => { eof = true; }
                Ok(n) => buf.extend_from_slice(&raw_chunk[..n]),
                Err(_) => return (out_lines, mask, total),
            }
        }
        if buf.is_empty() { break; }
        let split_at = if eof {
            buf.len()
        } else {
            buf.iter().rposition(|&b| b == b'\n').map_or(buf.len(), |i| i + 1)
        };
        let chunk_str = String::from_utf8_lossy(&buf[..split_at]);
        let need = max_shown.saturating_sub(out_lines.len());
        let (lines, cmask, ctot) = find_matching_lines(&chunk_str, ps, cursors, need, ctx_lines, line_base);
        mask |= cmask;
        total = (total + ctot).min(100);
        out_lines.extend(lines);
        line_base += count_byte(&buf[..split_at], b'\n');
        buf.drain(..split_at);
        if total >= 100 || (eof && buf.is_empty()) { break; }
    }
    (out_lines, mask, total)
}

struct WalkedFile { rel: String, size: u64, sig: u64 }
struct SearchHit {
    rel: String,
    abs: PathBuf,
    size: u64,
    sig: u64,
    matches: Vec<String>,
    distinct_pats: u32,
    total_hits: usize,
}

pub fn execute_explore(args: ExploreArgs) -> Result<String, String> {
    let t0 = Instant::now();
    let (max_depth, max_files, max_c, ctx_lines) = (
        args.max_depth.unwrap_or(5).clamp(1, 12),
        args.max_files.unwrap_or(30).clamp(1, 150),
        args.max_chars.unwrap_or(8500).clamp(1000, 12000),
        args.context_lines.unwrap_or(0).min(4),
    );
    let root = resolve_path(args.cwd.as_deref(), args.path.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("."));
    let exts: Option<Vec<String>> = args.exts.and_then(|v| {
        let norm: Vec<String> = v.into_iter().map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
        (!norm.is_empty()).then_some(norm)
    });
    let pfilter = PathFilter::parse(args.path_filter.as_deref());
    let pats: Vec<Pattern> = split_query_terms(args.query.as_deref().unwrap_or(""))
        .into_iter().map(|s| Pattern::new(&s, args.ignore_case)).collect();
    let has_query = !pats.is_empty();
    let root_h = open_dir(&root, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true)
        .map_err(|e| format!("open_dir {}: {e}", root.display()))?;

    let (dirs_seen, total_files, walk_capped) = (AtomicUsize::new(1), AtomicUsize::new(0), AtomicBool::new(false));
    let walk_workers = thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 4);
    let file_chunks = walk_dirs_parallel(
        (root_h, String::new(), 0usize),
        walk_workers,
        Vec::<WalkedFile>::new,
        |(dir_h, prefix, depth), buf, local, subdirs| {
            if walk_capped.load(Ordering::Relaxed) { return; }
            let _ = for_each_dir_entry(dir_h.raw(), buf, |e| {
                if walk_capped.load(Ordering::Relaxed) { return false; }
                let name = e.name_os().to_string_lossy().into_owned();
                if e.is_dir() {
                    if depth < max_depth && !e.is_name_surrogate() && !should_skip_dir(&name) {
                        dirs_seen.fetch_add(1, Ordering::Relaxed);
                        if let Ok(sh) = open_dir_relative(dir_h.raw(), e.name_utf16, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, e.is_reparse()) {
                            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                            subdirs.push((sh, rel, depth + 1));
                        }
                    }
                } else {
                    let ext = name.rsplit_once('.').map(|(_, x)| x).unwrap_or("");
                    if is_binary_ext_ci(ext) || exts.as_ref().is_some_and(|al| !al.iter().any(|a| a.eq_ignore_ascii_case(ext))) { return true; }
                    let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                    if pfilter.as_ref().is_some_and(|pf| !pf.matches(&rel)) { return true; }
                    if total_files.fetch_add(1, Ordering::Relaxed) >= MAX_EXPLORE_WALK_FILES {
                        walk_capped.store(true, Ordering::Relaxed);
                        return false;
                    }
                    local.push(WalkedFile { rel, size: e.size, sig: e.sig() });
                }
                true
            });
        },
    );
    let mut files: Vec<WalkedFile> = file_chunks.into_iter().flatten().collect();
    if files.len() > MAX_EXPLORE_WALK_FILES { files.truncate(MAX_EXPLORE_WALK_FILES); }
    let total_walked = files.len();
    let was_capped = walk_capped.load(Ordering::Relaxed);
    let skipped_large = AtomicUsize::new(0);

    let selected: Vec<SearchHit> = if has_query {
        let mut root_prefix = lexical_path_key(&root);
        if !root_prefix.ends_with('\\') { root_prefix.push('\\'); }
        let (root_prefix_len, tick, next_idx) = (root_prefix.len(), next_tick(), AtomicUsize::new(0));
        let run_worker = || -> (Vec<SearchHit>, Vec<(String, CachedFile)>) {
            let (mut local, mut misses) = (Vec::new(), Vec::new());
            let mut key_buf = String::with_capacity(root_prefix_len + 96);
            key_buf.push_str(&root_prefix);
            let mut cursors = Vec::with_capacity(pats.len());
            let mut batch_res: Vec<Option<Option<Arc<String>>>> = Vec::with_capacity(64);
            loop {
                let start = next_idx.fetch_add(64, Ordering::Relaxed);
                if start >= files.len() { break; }
                let slice = &files[start..(start + 64).min(files.len())];
                batch_res.clear();
                batch_res.resize(slice.len(), None);
                if let Ok(g) = fs_cache().read() {
                    for (slot, f) in batch_res.iter_mut().zip(slice) {
                        if f.size > MAX_INDEX_FILE_BYTES { *slot = Some(None); continue; }
                        fill_rel_key(&mut key_buf, root_prefix_len, &f.rel);
                        *slot = lookup_in_guard(&g, &key_buf, f.size, f.sig, tick);
                    }
                }
                for (f, slot) in slice.iter().zip(batch_res.iter_mut()) {
                    if f.size > MAX_STREAM_SEARCH_BYTES {
                        skipped_large.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if f.size > MAX_INDEX_FILE_BYTES {
                        let abs = root.join(&f.rel);
                        let (hits, mask, total) = stream_search_large_file(&abs, &pats, &mut cursors, 5, ctx_lines);
                        if !hits.is_empty() {
                            local.push(SearchHit {
                                rel: f.rel.clone(), abs, size: f.size, sig: f.sig,
                                matches: hits, distinct_pats: mask.count_ones(), total_hits: total,
                            });
                        }
                        continue;
                    }
                    let text_opt = match slot.take() {
                        Some(hit) => hit,
                        None => {
                            let abs = root.join(&f.rel);
                            let (txt, entry_opt) = load_text_for_cache(&abs, f.size, f.sig);
                            if let Some(entry) = entry_opt {
                                fill_rel_key(&mut key_buf, root_prefix_len, &f.rel);
                                misses.push((key_buf.clone(), entry));
                            }
                            txt
                        }
                    };
                    let Some(text) = text_opt else { continue; };
                    let (hits, mask, total) = find_matching_lines(&text, &pats, &mut cursors, 5, ctx_lines, 1);
                    if !hits.is_empty() {
                        local.push(SearchHit {
                            rel: f.rel.clone(), abs: root.join(&f.rel), size: f.size, sig: f.sig,
                            matches: hits, distinct_pats: mask.count_ones(), total_hits: total,
                        });
                    }
                }
            }
            (local, misses)
        };
        let (mut all, all_misses) = if files.len() <= 24 {
            run_worker()
        } else {
            let workers = thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 6);
            thread::scope(|s| {
                let hs: Vec<_> = (0..workers).map(|_| s.spawn(run_worker)).collect();
                let (mut hits, mut misses) = (Vec::new(), Vec::new());
                for h in hs {
                    if let Ok((lh, lm)) = h.join() { hits.extend(lh); misses.extend(lm); }
                }
                (hits, misses)
            })
        };
        insert_cache_batch(all_misses);
        all.sort_by(|a, b| {
            b.distinct_pats.cmp(&a.distinct_pats)
                .then_with(|| b.total_hits.cmp(&a.total_hits))
                .then_with(|| a.rel.cmp(&b.rel))
        });
        all.truncate(max_files);
        all
    } else {
        files.sort_by(|a, b| a.rel.cmp(&b.rel));
        files.into_iter().take(max_files).map(|f| {
            let abs = root.join(&f.rel);
            SearchHit { rel: f.rel, abs, size: f.size, sig: f.sig, matches: Vec::new(), distinct_pats: 0, total_hits: 0 }
        }).collect()
    };

    let (mut outlines, mut cache_hits) = (Vec::new(), 0usize);
    if args.with_outlines && !selected.is_empty() {
        let items: Vec<OutlineItem> = selected.iter().take(12).map(|h| (h.rel.clone(), h.abs.clone(), Some((h.size, h.sig)))).collect();
        for (txt, cached) in outline_batch(&items) { if cached { cache_hits += 1; } outlines.push(txt); }
    }

    let skipped_big = skipped_large.load(Ordering::Relaxed);
    let mut out = format!(
        "[explore {} | walked {}{} files ({} dirs) | shown {}{}{} | {:.2} ms]\n",
        root.display(), total_walked, if was_capped { "+" } else { "" }, dirs_seen.load(Ordering::Relaxed),
        selected.len(),
        if cache_hits > 0 { format!(" | {cache_hits} cached outlines") } else { String::new() },
        if skipped_big > 0 { format!(" | skipped {skipped_big} >4MB") } else { String::new() },
        t0.elapsed().as_secs_f64() * 1000.0
    );
    if has_query {
        out.push_str("\n### Matches\n");
        if selected.is_empty() { out.push_str("(no matches)\n"); }
        let match_cap = if outlines.is_empty() { max_c.saturating_sub(28) } else { max_c * 3 / 4 };
        for h in &selected {
            let extra = if h.total_hits > 5 {
                format!(", +{} more", h.total_hits - 5)
            } else {
                String::new()
            };
            let mut block = format!("- {} ({} B{extra})\n", h.rel, h.size);
            for m in &h.matches { let _ = writeln!(block, "    {m}"); }
            if out.len() + block.len() > match_cap {
                out.push_str("  ... [matches capped]\n");
                break;
            }
            out.push_str(&block);
        }
    } else {
        out.push_str("\n### Files\n");
        let files_cap = if outlines.is_empty() { max_c } else { max_c * 2 / 3 };
        for h in &selected {
            let line = format!("- {} ({} B)\n", h.rel, h.size);
            if append_capped(&mut out, &line, files_cap) { break; }
        }
    }
    if !outlines.is_empty() && out.len() + 64 < max_c {
        out.push_str("\n### Outlines\n");
        let rem_total = max_c.saturating_sub(out.len() + 32);
        let fair_per = (rem_total / outlines.len().max(1)).max(320);
        for block in outlines {
            let piece = if block.len() > fair_per {
                format!("{}\n  ... [outline trimmed]\n", trunc(&block, fair_per.saturating_sub(28)))
            } else {
                block
            };
            if append_capped(&mut out, &piece, max_c) { break; }
        }
    }
    Ok(out)
}

// ── SessionStart Snapshot Hook (intentionally ignores unknown host JSON fields) ──

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HookInput {
    #[serde(default)]
    workspace_paths: Vec<String>,
    cwd: Option<String>,
}

pub fn run_snapshot_hook() {
    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);
    let input: HookInput = serde_json::from_str(&raw).unwrap_or_default();
    let ws_s = input.workspace_paths.iter()
        .find(|s| !s.trim().is_empty())
        .cloned()
        .or(input.cwd)
        .unwrap_or_default();
    let ws = PathBuf::from(ws_s.trim());
    if ws_s.trim().is_empty() || !ws.is_dir() { println!("{{}}"); return; }

    let has_git = ws.join(".git").exists();
    let git_cmd = |args: &[&str]| {
        run_captured_timeout("git", args, Some(&ws), Duration::from_millis(800), false)
            .ok().filter(|(c, s, _)| *c == Some(0) && !s.trim().is_empty()).map(|(_, s, _)| s.trim().to_string())
    };
    let (manifests, layout, git_st, git_log) = thread::scope(|s| {
        let hl = s.spawn(|| {
            let (mut manifests, mut layout) = (Vec::new(), Vec::new());
            let Ok(dh) = open_dir(&ws, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true) else { return (manifests, layout); };
            let (mut buf, mut sub_buf, mut entries) = (vec![0u64; DIR_BUF_WORDS], vec![0u64; 4096], Vec::new());
            const KNOWN: &[&str] = &["Cargo.toml", "package.json", "pyproject.toml", "go.mod", "Makefile", "CMakeLists.txt", "plugin.json"];
            if for_each_dir_entry(dh.raw(), &mut buf, |e| {
                let name = e.name_os().to_string_lossy().into_owned();
                if !e.is_dir() && KNOWN.iter().any(|m| m.eq_ignore_ascii_case(&name)) { manifests.push(name.clone()); }
                entries.push((e.is_dir(), e.is_name_surrogate(), e.is_reparse(), name, if e.is_dir() { e.name_utf16.to_vec() } else { Vec::new() }));
                true
            }).is_err() { return (manifests, layout); }
            manifests.sort();
            entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.3.cmp(&b.3)));
            for (is_dir, is_surrogate, is_rep, name, utf16) in entries.into_iter().take(28) {
                if !is_dir { layout.push(format!("  {name}")); continue; }
                if should_skip_dir(&name) { layout.push(format!("  {name}/ (skipped)")); continue; }
                let mut kids = Vec::new();
                if !is_surrogate {
                    if let Ok(sh) = open_dir_relative(dh.raw(), &utf16, FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES, is_rep) {
                        let _ = for_each_dir_entry(sh.raw(), &mut sub_buf, |c| {
                            let cn = c.name_os().to_string_lossy().into_owned();
                            kids.push(if c.is_dir() { format!("{cn}/") } else { cn });
                            true
                        });
                    }
                }
                kids.sort(); kids.truncate(6);
                layout.push(if kids.is_empty() { format!("  {name}/") } else { format!("  {name}/ -> {}", kids.join(", ")) });
            }
            (manifests, layout)
        });
        let hs = s.spawn(|| has_git.then(|| git_cmd(&["status", "--short", "--branch"])).flatten());
        let hg = s.spawn(|| has_git.then(|| git_cmd(&["log", "-n", "3", "--oneline"])).flatten());
        let (m, l) = hl.join().unwrap_or_default();
        (m, l, hs.join().unwrap_or(None), hg.join().unwrap_or(None))
    });

    let mut msg = format!("[agy-turbo snapshot] Workspace: {}\n", ws.display());
    if let Some(notice) = crate::update::snapshot_update_notice() {
        let _ = writeln!(msg, "Update: {notice}");
    }
    if !manifests.is_empty() { let _ = writeln!(msg, "Project: {}", manifests.join(", ")); }
    if let Some(st) = git_st { msg.push_str("Git:\n"); for l in st.lines().take(12) { let _ = writeln!(msg, "  {l}"); } }
    if let Some(lg) = git_log { msg.push_str("Recent commits:\n"); for l in lg.lines().take(3) { let _ = writeln!(msg, "  {l}"); } }
    if !layout.is_empty() { msg.push_str("Layout:\n"); for l in layout.into_iter().take(24) { let _ = writeln!(msg, "{l}"); } }
    if msg.len() > 1400 { msg.truncate(msg.floor_char_boundary(1380)); msg.push_str("\n...[truncated]"); }
    println!("{}", json!({"injectSteps":[{"systemMessage":{"systemMessage": msg.trim_end()}}]}));
}
