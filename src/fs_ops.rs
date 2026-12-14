//! Native Windows filesystem engines (`scan`, `rm`, `clone`) using shared zero-alloc NT walker,
//! O(depth) directory handles, junction-safe root unlink, and self-containment clone guard.

use crate::index::lexical_path_key;
use crate::nt::{
    create_hard_link, delete_path_posix, delete_relative_posix, for_each_dir_entry,
    mark_delete_posix, open_dir, open_dir_relative, walk_dirs_parallel, Handle, OwnedHandle,
    DELETE, DIR_BUF_WORDS, FILE_ATTR_DIR, FILE_ATTR_REPARSE, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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

pub fn default_threads() -> usize { thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16) }

pub fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1_073_741_824.0 { format!("{:.2} GB", f / 1_073_741_824.0) }
    else if f >= 1_048_576.0 { format!("{:.2} MB", f / 1_048_576.0) }
    else if f >= 1024.0 { format!("{:.1} KB", f / 1024.0) }
    else { format!("{b} B") }
}

fn check_protected_path(clean: &str) -> Result<(), String> {
    let norm = clean.trim_end_matches('\\').to_ascii_lowercase();
    if norm.starts_with("unc\\") || norm.starts_with(r"\\") {
        return Err(format!("BLOCKED: refusing UNC/network path '{clean}'"));
    }
    if norm.len() <= 2 && norm.ends_with(':') {
        return Err(format!("BLOCKED: refusing to delete drive root '{clean}'"));
    }
    let sub = norm.get(2..).unwrap_or(&norm);
    if (sub == r"\windows" || sub.starts_with(r"\windows\")) && !sub.starts_with(r"\windows\temp\") {
        return Err(format!("BLOCKED: refusing protected Windows OS path '{clean}'"));
    }
    const ROOTS: &[&str] = &[
        r"\program files", r"\program files (x86)", r"\programdata",
        r"\users", r"\recovery", r"\$recycle.bin", r"\system volume information",
    ];
    if ROOTS.contains(&sub) { return Err(format!("BLOCKED: refusing protected system directory '{clean}'")); }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = profile.trim_end_matches('\\').to_ascii_lowercase();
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

/// Validates a deletion target and returns `(safe_path, is_reparse_root)`.
/// Never follows a root junction/symlink into its target (so deleting a junction only unlinks the link).
pub fn validate_safe_delete_target(target: &Path) -> Result<(PathBuf, bool), String> {
    let raw_s = target.to_string_lossy();
    if raw_s.starts_with(r"\\") || raw_s.starts_with("//") {
        return Err(format!("BLOCKED: refusing UNC/device path '{raw_s}'"));
    }
    let meta = fs::symlink_metadata(target).map_err(|e| format!("cannot stat '{}': {e}", target.display()))?;
    let is_reparse = (meta.file_attributes() & FILE_ATTR_REPARSE) != 0;
    let resolved = if is_reparse {
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let name = target.file_name().ok_or_else(|| format!("BLOCKED: invalid reparse root '{}'", target.display()))?;
        fs::canonicalize(parent).map_err(|e| format!("cannot resolve parent of '{}': {e}", target.display()))?.join(name)
    } else {
        fs::canonicalize(target).map_err(|e| format!("cannot resolve '{}': {e}", target.display()))?
    };
    let s = resolved.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    check_protected_path(clean)?;
    Ok((PathBuf::from(clean), is_reparse))
}

pub fn fast_scan_dir(root: &Path, threads: usize) -> io::Result<ScanStats> {
    let root_h = open_dir(root, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true)?;
    let parts = walk_dirs_parallel(root_h, threads.max(1), ScanStats::default, |dir_h, buf, acc, subdirs| {
        if for_each_dir_entry(dir_h.raw(), buf, |e| {
            if e.is_dir() {
                acc.dirs += 1;
                if !e.is_reparse() {
                    match open_dir_relative(dir_h.raw(), e.name_utf16, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES) {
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

pub fn turbo_delete(target: &Path, is_reparse_root: bool, threads: usize) -> io::Result<DeleteStats> {
    let attrs = fs::symlink_metadata(target)?.file_attributes();
    let is_dir = (attrs & FILE_ATTR_DIR) != 0;
    if is_reparse_root || !is_dir {
        delete_path_posix(target, is_dir)?;
        return Ok(DeleteStats { files_deleted: u64::from(!is_dir), dirs_deleted: u64::from(is_dir), errors: 0 });
    }
    let root_h = open_dir(target, FILE_LIST_DIRECTORY | FILE_TRAVERSE | DELETE, false)?;
    let (mut stats, mut buf) = (DeleteStats::default(), vec![0u64; DIR_BUF_WORDS]);
    delete_dir_rec(root_h, threads.max(1), &mut buf, &mut stats);
    Ok(stats)
}

fn delete_dir_rec(dir_h: OwnedHandle, threads: usize, buf: &mut Vec<u64>, stats: &mut DeleteStats) {
    let (mut files, mut subdirs) = (Vec::new(), Vec::new());
    let (mut dirs_acc, mut err_acc) = (0u64, 0u64);
    if for_each_dir_entry(dir_h.raw(), buf, |e| {
        if e.is_dir() && !e.is_reparse() { subdirs.push(e.name_utf16.to_vec()); }
        else if e.is_dir() { if delete_relative_posix(dir_h.raw(), e.name_utf16, true).is_ok() { dirs_acc += 1; } else { err_acc += 1; } }
        else { files.push(e.name_utf16.to_vec()); }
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
    for sub in subdirs {
        match open_dir_relative(dir_h.raw(), &sub, FILE_LIST_DIRECTORY | FILE_TRAVERSE | DELETE) {
            Ok(sh) => delete_dir_rec(sh, threads, buf, stats),
            Err(_) => stats.errors += 1,
        }
    }
    if mark_delete_posix(dir_h.raw()).is_ok() { stats.dirs_deleted += 1; } else { stats.errors += 1; }
}

fn canonical_with_missing_tail(path: &Path) -> io::Result<PathBuf> {
    if let Ok(c) = fs::canonicalize(path) { return Ok(c); }
    let (mut tail, mut cur) = (Vec::new(), path);
    loop {
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        let Some(p) = cur.parent().filter(|p| !p.as_os_str().is_empty()) else { break; };
        if let Ok(mut base) = fs::canonicalize(p) {
            for seg in tail.into_iter().rev() { base.push(seg); }
            return Ok(base);
        }
        cur = p;
    }
    Ok(path.to_path_buf())
}

pub fn cas_clone_dir(src: &Path, dst: &Path, threads: usize) -> io::Result<CloneStats> {
    let src_canon = fs::canonicalize(src)?;
    if !src_canon.is_dir() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "clone source must be a directory")); }
    let (src_key, dst_key) = (lexical_path_key(&src_canon), lexical_path_key(&canonical_with_missing_tail(dst)?));
    if dst_key == src_key || dst_key.starts_with(&format!("{src_key}\\")) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BLOCKED: clone destination cannot be equal to or inside source"));
    }

    fs::create_dir_all(dst)?;
    let root_h = open_dir(&src_canon, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES, true)?;
    let mut walk = VecDeque::from([(root_h, src_canon, dst.to_path_buf())]);
    let (mut pairs, mut dirs_created, mut buf) = (Vec::new(), 1u64, vec![0u64; DIR_BUF_WORDS]);

    while let Some((dh, cs, cd)) = walk.pop_front() {
        let mut step_err: Option<io::Error> = None;
        for_each_dir_entry(dh.raw(), &mut buf, |e| {
            let name = e.name_os();
            let (sp, dp) = (cs.join(&name), cd.join(&name));
            if e.is_dir() {
                if !e.is_reparse() {
                    if let Err(err) = fs::create_dir_all(&dp) { step_err = Some(err); return false; }
                    match open_dir_relative(dh.raw(), e.name_utf16, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES) {
                        Ok(sh) => { dirs_created += 1; walk.push_back((sh, sp, dp)); }
                        Err(err) => { step_err = Some(err); return false; }
                    }
                }
            } else {
                pairs.push((sp, dp, e.size));
            }
            true
        })?;
        if let Some(err) = step_err { return Err(err); }
    }

    let (linked, copied, saved_b, copied_b, errs) = (
        AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    );
    if !pairs.is_empty() {
        let chunk_sz = pairs.len().div_ceil(threads.max(1).min(pairs.len()));
        thread::scope(|s| {
            for chunk in pairs.chunks(chunk_sz) {
                let (l, c, sb, cb, er) = (&linked, &copied, &saved_b, &copied_b, &errs);
                s.spawn(move || {
                    for (sp, dp, sz) in chunk {
                        if create_hard_link(dp, sp).is_ok() { l.fetch_add(1, Ordering::Relaxed); sb.fetch_add(*sz, Ordering::Relaxed); }
                        else if fs::copy(sp, dp).is_ok() { c.fetch_add(1, Ordering::Relaxed); cb.fetch_add(*sz, Ordering::Relaxed); }
                        else { er.fetch_add(1, Ordering::Relaxed); }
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
