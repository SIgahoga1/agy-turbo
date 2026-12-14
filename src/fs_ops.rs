//! Native Windows filesystem engines (`scan`, `rm`, `clone`) using shared zero-alloc NT walker,
//! `EaSize` ReparseTag name-surrogate classification (OneDrive/ProjFS safe), verbatim `\\?\` paths,
//! pinned-handle TOCTOU-free delete guard, and snapshot-safe NTFS hardlink clone.

use crate::index::lexical_path_key;
use crate::nt::{
    atomic_replace_file, create_hard_link, delete_path_posix, delete_relative_posix,
    for_each_dir_entry, is_reparse_tag_surrogate, mark_delete_posix, open_dir, open_dir_relative,
    open_for_delete, open_for_inspect, query_attr_tag, same_file_id, walk_dirs_parallel, Handle,
    OwnedHandle, DELETE, DIR_BUF_WORDS, FILE_ATTR_DIR, FILE_ATTR_REPARSE, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread;

#[derive(Debug, Default)]
pub struct ScanStats { pub files: u64, pub dirs: u64, pub bytes: u64, pub alloc_bytes: u64, pub errors: u64 }
#[derive(Debug, Default)]
pub struct DeleteStats { pub files_deleted: u64, pub dirs_deleted: u64, pub errors: u64 }
#[derive(Debug, Default)]
pub struct CloneStats {
    pub files_hardlinked: u64, pub files_copied: u64, pub dirs_created: u64,
    pub bytes_saved_zero_write: u64, pub bytes_copied: u64, pub errors: u64,
}

pub struct DeleteTarget {
    pub display: String,
    pub handle: OwnedHandle,
    pub is_dir: bool,
    pub is_name_surrogate: bool,
}

pub fn default_threads() -> usize { thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16) }

pub fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1_073_741_824.0 { format!("{:.2} GB", f / 1_073_741_824.0) }
    else if f >= 1_048_576.0 { format!("{:.2} MB", f / 1_048_576.0) }
    else if f >= 1024.0 { format!("{:.1} KB", f / 1024.0) }
    else { format!("{b} B") }
}

struct ProtectedEnv {
    sys_root: Option<String>,
    exact_roots: Vec<String>,
    user_profile: Option<String>,
}

fn norm_env_path(var: &str) -> Option<String> {
    let raw = std::env::var(var).ok()?;
    let p = fs::canonicalize(&raw).unwrap_or_else(|_| PathBuf::from(&raw));
    let s = p.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\').to_ascii_lowercase();
    (!clean.is_empty()).then_some(clean)
}

fn protected_env() -> &'static ProtectedEnv {
    static ENV: OnceLock<ProtectedEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut exact_roots = Vec::new();
        for v in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
            if let Some(p) = norm_env_path(v) { exact_roots.push(p); }
        }
        ProtectedEnv {
            sys_root: norm_env_path("SystemRoot"),
            exact_roots,
            user_profile: norm_env_path("USERPROFILE"),
        }
    })
}

fn strip_ads_suffix(s: &str) -> &str {
    // Preserve drive colon at index 1 (`C:...`), strip any subsequent `:stream` ADS suffix.
    let start = if s.as_bytes().get(1) == Some(&b':') { 2 } else { 0 };
    match s[start..].find(':') {
        Some(rel) => &s[..start + rel],
        None => s,
    }
}

fn check_protected_path(clean: &str) -> Result<(), String> {
    let base = strip_ads_suffix(clean).replace('/', "\\");
    let norm = base.trim_end_matches('\\').to_ascii_lowercase();
    if norm.is_empty() || norm.starts_with("unc\\") || norm.starts_with(r"\\")
        || norm.starts_with("volume{") || norm.contains(r"\device\") || norm.contains("globalroot")
    {
        return Err(format!("BLOCKED: refusing UNC/device/volume path '{clean}'"));
    }
    if norm.len() <= 2 && norm.ends_with(':') {
        return Err(format!("BLOCKED: refusing to delete drive root '{clean}'"));
    }
    let sub = norm.get(2..).unwrap_or(&norm);
    if (sub == r"\windows" || sub.starts_with(r"\windows\")) && !sub.starts_with(r"\windows\temp\") {
        return Err(format!("BLOCKED: refusing protected Windows OS path '{clean}'"));
    }
    const BLOCKED_SUBTREES: &[&str] = &[
        r"\recovery", r"\$recycle.bin", r"\system volume information", r"\boot",
    ];
    for root in BLOCKED_SUBTREES {
        if sub == *root || sub.starts_with(&format!("{root}\\")) {
            return Err(format!("BLOCKED: refusing protected system subtree '{clean}'"));
        }
    }
    const EXACT_ROOTS: &[&str] = &[
        r"\program files", r"\program files (x86)", r"\programdata", r"\users",
        r"\documents and settings", r"\users\all users", r"\users\default user",
    ];
    if EXACT_ROOTS.contains(&sub) {
        return Err(format!("BLOCKED: refusing protected system directory '{clean}'"));
    }
    let env = protected_env();
    if let Some(ref sr) = env.sys_root {
        let sr_temp = format!(r"{sr}\temp\");
        if (norm == *sr || norm.starts_with(&format!(r"{sr}\"))) && !norm.starts_with(&sr_temp) {
            return Err(format!("BLOCKED: refusing protected SystemRoot path '{clean}'"));
        }
    }
    if env.exact_roots.contains(&norm) {
        return Err(format!("BLOCKED: refusing protected system root '{clean}'"));
    }
    if let Some(ref p) = env.user_profile {
        const USER_ROOTS: &[&str] = &[
            "", r"\desktop", r"\documents", r"\downloads", r"\pictures",
            r"\appdata", r"\appdata\local", r"\appdata\roaming",
        ];
        if USER_ROOTS.iter().any(|suffix| norm == format!("{p}{suffix}")) {
            return Err(format!("BLOCKED: refusing protected user root '{clean}'"));
        }
    }
    Ok(())
}

fn to_verbatim_local(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\?\") { return path.to_path_buf(); }
    let b = s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        let mut out = String::with_capacity(s.len() + 4);
        out.push_str(r"\\?\");
        for ch in s.chars() { out.push(if ch == '/' { '\\' } else { ch }); }
        return PathBuf::from(out);
    }
    path.to_path_buf()
}

fn normalize_lexical(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 { out.pop(); depth -= 1; }
            }
            Component::Normal(n) => { out.push(n); depth += 1; }
        }
    }
    Ok(out)
}

/// Validates a deletion target and returns a TOCTOU-pinned `DeleteTarget` handle.
/// Never follows name-surrogate roots (junctions/symlinks), preserves verbatim `\\?\` paths
/// (safe for >260 chars and trailing-dot names), and lets non-surrogate cloud dirs (OneDrive/ProjFS) delete cleanly.
pub fn validate_safe_delete_target(target: &Path) -> Result<DeleteTarget, String> {
    let raw_s = target.to_string_lossy();
    if raw_s.contains('\0') {
        return Err("BLOCKED: path contains embedded NUL".into());
    }
    if raw_s.starts_with(r"\\") || raw_s.starts_with("//") {
        return Err(format!("BLOCKED: refusing UNC/device path '{raw_s}'"));
    }
    let inspect_h = open_for_inspect(target).map_err(|e| format!("cannot stat '{}': {e}", target.display()))?;
    let (attrs, tag) = query_attr_tag(inspect_h.raw()).map_err(|e| format!("cannot query attrs '{}': {e}", target.display()))?;
    drop(inspect_h);
    let is_dir = (attrs & FILE_ATTR_DIR) != 0;
    let is_reparse = (attrs & FILE_ATTR_REPARSE) != 0;
    let is_name_surrogate = is_reparse_tag_surrogate(attrs, tag);

    let verbatim = if is_name_surrogate {
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let name = target.file_name().ok_or_else(|| format!("BLOCKED: invalid reparse root '{}'", target.display()))?;
        to_verbatim_local(&fs::canonicalize(parent).map_err(|e| format!("cannot resolve parent of '{}': {e}", target.display()))?.join(name))
    } else {
        to_verbatim_local(&fs::canonicalize(target).map_err(|e| format!("cannot resolve '{}': {e}", target.display()))?)
    };
    let s = verbatim.to_string_lossy();
    let display = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    check_protected_path(&display)?;

    let follow_reparse = is_dir && is_reparse && !is_name_surrogate;
    let handle = open_for_delete(&verbatim, is_dir, is_name_surrogate, follow_reparse)
        .map_err(|e| format!("cannot open '{}' for delete: {e}", display))?;
    let (a2, t2) = query_attr_tag(handle.raw()).map_err(|e| format!("cannot verify '{}': {e}", display))?;
    if ((a2 & FILE_ATTR_DIR) != 0) != is_dir || is_reparse_tag_surrogate(a2, t2) != is_name_surrogate {
        return Err(format!("BLOCKED: target type changed concurrently (TOCTOU) for '{display}'"));
    }
    Ok(DeleteTarget { display, handle, is_dir, is_name_surrogate })
}

pub fn fast_scan_dir(root: &Path, threads: usize) -> io::Result<ScanStats> {
    let root_h = open_dir(root, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true)?;
    let parts = walk_dirs_parallel(root_h, threads.max(1), ScanStats::default, |dir_h, buf, acc, subdirs| {
        if for_each_dir_entry(dir_h.raw(), buf, |e| {
            if e.is_dir() {
                acc.dirs += 1;
                if !e.is_name_surrogate() {
                    let follow = e.is_reparse();
                    match open_dir_relative(dir_h.raw(), e.name_utf16, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, follow) {
                        Ok(sh) => subdirs.push(sh),
                        Err(_) => acc.errors += 1,
                    }
                }
            } else {
                acc.files += 1; acc.bytes += e.size; acc.alloc_bytes += e.alloc_size;
            }
            true
        }).is_err() { acc.errors += 1; }
    });
    let mut tot = ScanStats { dirs: 1, ..Default::default() };
    for p in parts {
        tot.files += p.files; tot.dirs += p.dirs; tot.bytes += p.bytes;
        tot.alloc_bytes += p.alloc_bytes; tot.errors += p.errors;
    }
    Ok(tot)
}

pub fn turbo_delete(target: DeleteTarget, threads: usize) -> io::Result<DeleteStats> {
    if target.is_name_surrogate || !target.is_dir {
        mark_delete_posix(target.handle.raw())?;
        return Ok(DeleteStats {
            files_deleted: u64::from(!target.is_dir),
            dirs_deleted: u64::from(target.is_dir),
            errors: 0,
        });
    }
    let (mut stats, mut buf) = (DeleteStats::default(), vec![0u64; DIR_BUF_WORDS]);
    delete_dir_rec(target.handle, threads.max(1), &mut buf, &mut stats);
    Ok(stats)
}

fn delete_dir_rec(dir_h: OwnedHandle, threads: usize, buf: &mut Vec<u64>, stats: &mut DeleteStats) {
    let (mut files, mut subdirs) = (Vec::new(), Vec::new());
    let (mut dirs_acc, mut err_acc) = (0u64, 0u64);
    if for_each_dir_entry(dir_h.raw(), buf, |e| {
        if e.is_dir() && !e.is_name_surrogate() {
            subdirs.push((e.name_utf16.to_vec(), e.is_reparse()));
        } else if e.is_dir() {
            if delete_relative_posix(dir_h.raw(), e.name_utf16, true).is_ok() { dirs_acc += 1; } else { err_acc += 1; }
        } else {
            files.push(e.name_utf16.to_vec());
        }
        true
    }).is_err() { stats.errors += 1; return; }
    stats.dirs_deleted += dirs_acc;
    stats.errors += err_acc;

    if files.len() >= 32 && threads > 1 {
        let raw_parent = dir_h.raw() as usize;
        let (del, err) = (AtomicU64::new(0), AtomicU64::new(0));
        let chunk_sz = files.len().div_ceil(threads.min(files.len()));
        thread::scope(|s| {
            for chunk in files.chunks(chunk_sz) {
                let (d_ref, e_ref) = (&del, &err);
                s.spawn(move || {
                    let h = raw_parent as Handle;
                    let (mut ld, mut le) = (0, 0);
                    for name in chunk { if delete_relative_posix(h, name, false).is_ok() { ld += 1; } else { le += 1; } }
                    d_ref.fetch_add(ld, Ordering::Relaxed); e_ref.fetch_add(le, Ordering::Relaxed);
                });
            }
        });
        stats.files_deleted += del.load(Ordering::Relaxed);
        stats.errors += err.load(Ordering::Relaxed);
    } else {
        for name in &files {
            if delete_relative_posix(dir_h.raw(), name, false).is_ok() { stats.files_deleted += 1; } else { stats.errors += 1; }
        }
    }
    for (sub, follow_rep) in subdirs {
        match open_dir_relative(dir_h.raw(), &sub, FILE_LIST_DIRECTORY | FILE_TRAVERSE | DELETE, follow_rep) {
            Ok(sh) => delete_dir_rec(sh, threads, buf, stats),
            Err(_) => stats.errors += 1,
        }
    }
    if mark_delete_posix(dir_h.raw()).is_ok() { stats.dirs_deleted += 1; } else { stats.errors += 1; }
}

fn canonical_with_missing_tail(path: &Path) -> io::Result<PathBuf> {
    let lex = normalize_lexical(path)?;
    if let Ok(c) = fs::canonicalize(&lex) { return Ok(to_verbatim_local(&c)); }
    let mut tail = Vec::new();
    let mut cur: &Path = &lex;
    loop {
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        let Some(p) = cur.parent().filter(|p| !p.as_os_str().is_empty()) else { break; };
        if let Ok(mut base) = fs::canonicalize(p) {
            for seg in tail.into_iter().rev() { base.push(seg); }
            return Ok(to_verbatim_local(&base));
        }
        cur = p;
    }
    Ok(to_verbatim_local(&lex))
}

fn copy_replace_atomic(sp: &Path, dp: &Path) -> io::Result<()> {
    static CLONE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = CLONE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".agyclone.{}.{seq}", std::process::id());
    let tmp = dp.parent().map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));
    if let Err(e) = fs::copy(sp, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace_file(&tmp, dp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn cas_clone_dir(src: &Path, dst: &Path, threads: usize) -> io::Result<CloneStats> {
    let src_canon = to_verbatim_local(&fs::canonicalize(src)?);
    if !src_canon.is_dir() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "clone source must be a directory")); }
    let dst_canon = canonical_with_missing_tail(dst)?;
    let (src_key, dst_key) = (lexical_path_key(&src_canon), lexical_path_key(&dst_canon));
    if dst_key == src_key || dst_key.starts_with(&format!("{src_key}\\")) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BLOCKED: clone destination cannot be equal to or inside source"));
    }

    fs::create_dir_all(&dst_canon)?;
    let root_h = open_dir(&src_canon, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true)?;
    let mut walk = VecDeque::from([(root_h, src_canon, dst_canon)]);
    let (mut pairs, mut dirs_created, mut dir_errors, mut buf) = (Vec::new(), 1u64, 0u64, vec![0u64; DIR_BUF_WORDS]);

    while let Some((dh, cs, cd)) = walk.pop_front() {
        if for_each_dir_entry(dh.raw(), &mut buf, |e| {
            if e.is_name_surrogate() { return true; }
            let name = e.name_os();
            let (sp, dp) = (cs.join(&name), cd.join(&name));
            if e.is_dir() {
                match fs::create_dir(&dp) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(_) => { dir_errors += 1; return true; }
                }
                match open_dir_relative(dh.raw(), e.name_utf16, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, e.is_reparse()) {
                    Ok(sh) => { dirs_created += 1; walk.push_back((sh, sp, dp)); }
                    Err(_) => { dir_errors += 1; }
                }
            } else {
                pairs.push((sp, dp, e.size));
            }
            true
        }).is_err() {
            dir_errors += 1;
        }
    }

    let (linked, copied, saved_b, copied_b, errs) = (
        AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(dir_errors),
    );
    let cross_volume = AtomicBool::new(false);
    if !pairs.is_empty() {
        let chunk_sz = pairs.len().div_ceil(threads.max(1).min(pairs.len()));
        thread::scope(|s| {
            for chunk in pairs.chunks(chunk_sz) {
                let (l, c, sb, cb, er, xv) = (&linked, &copied, &saved_b, &copied_b, &errs, &cross_volume);
                s.spawn(move || {
                    for (sp, dp, sz) in chunk {
                        if xv.load(Ordering::Relaxed) {
                            if copy_replace_atomic(sp, dp).is_ok() { c.fetch_add(1, Ordering::Relaxed); cb.fetch_add(*sz, Ordering::Relaxed); }
                            else { er.fetch_add(1, Ordering::Relaxed); }
                            continue;
                        }
                        match create_hard_link(dp, sp) {
                            Ok(()) => { l.fetch_add(1, Ordering::Relaxed); sb.fetch_add(*sz, Ordering::Relaxed); }
                            Err(e) if e.raw_os_error() == Some(17) => {
                                xv.store(true, Ordering::Relaxed);
                                if copy_replace_atomic(sp, dp).is_ok() { c.fetch_add(1, Ordering::Relaxed); cb.fetch_add(*sz, Ordering::Relaxed); }
                                else { er.fetch_add(1, Ordering::Relaxed); }
                            }
                            Err(e) if e.raw_os_error() == Some(183) => {
                                if same_file_id(sp, dp) == Some(true)
                                    || (delete_path_posix(dp, false).is_ok() && create_hard_link(dp, sp).is_ok())
                                {
                                    l.fetch_add(1, Ordering::Relaxed); sb.fetch_add(*sz, Ordering::Relaxed);
                                } else if copy_replace_atomic(sp, dp).is_ok() {
                                    c.fetch_add(1, Ordering::Relaxed); cb.fetch_add(*sz, Ordering::Relaxed);
                                } else {
                                    er.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Err(_) => {
                                if copy_replace_atomic(sp, dp).is_ok() { c.fetch_add(1, Ordering::Relaxed); cb.fetch_add(*sz, Ordering::Relaxed); }
                                else { er.fetch_add(1, Ordering::Relaxed); }
                            }
                        }
                    }
                });
            }
        });
    }
    Ok(CloneStats {
        files_hardlinked: linked.load(Ordering::Relaxed), files_copied: copied.load(Ordering::Relaxed),
        dirs_created, bytes_saved_zero_write: saved_b.load(Ordering::Relaxed),
        bytes_copied: copied_b.load(Ordering::Relaxed), errors: errs.load(Ordering::Relaxed),
    })
}
