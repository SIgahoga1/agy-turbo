//! Zero-dependency native Windows self-update checker & updater via `winhttp.dll`.
//! Uses `HEAD https://github.com/<repo>/releases/latest` (302 Location header -> tag) with zero
//! GitHub API rate limits, native Windows Schannel TLS 1.2+, 24h local cache for zero-latency
//! `SessionStart` notices, and fail-closed SHA256 staged upgrades via bundled `scripts/install.ps1`.

#![allow(non_snake_case, non_camel_case_types)]

use crate::nt::{try_with_wide, CREATE_NO_WINDOW, DETACHED_PROCESS};
use serde::{Deserialize, Serialize};
use std::ffi::{c_void, OsStr, OsString};
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_REPO: &str = "SIgahoga1/agy-turbo";
const CHECK_TTL_SECS: u64 = 24 * 60 * 60;

type HInternet = *mut c_void;
const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
const WINHTTP_QUERY_LOCATION: u32 = 33;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const INTERNET_DEFAULT_HTTPS_PORT: u16 = 443;

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(ua: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> HInternet;
    fn WinHttpSetTimeouts(h: HInternet, resolve: i32, connect: i32, send: i32, recv: i32) -> i32;
    fn WinHttpConnect(sess: HInternet, server: *const u16, port: u16, reserved: u32) -> HInternet;
    fn WinHttpOpenRequest(
        conn: HInternet, verb: *const u16, obj: *const u16, ver: *const u16,
        referer: *const u16, accept: *const *const u16, flags: u32,
    ) -> HInternet;
    fn WinHttpSetOption(h: HInternet, opt: u32, buf: *const c_void, len: u32) -> i32;
    fn WinHttpSendRequest(
        req: HInternet, hdrs: *const u16, hdrs_len: u32, opt: *const c_void,
        opt_len: u32, total_len: u32, ctx: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(req: HInternet, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        req: HInternet, level: u32, name: *const u16, buf: *mut c_void,
        buf_len: *mut u32, idx: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(h: HInternet) -> i32;
}

struct WinHttpHandle(HInternet);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { WinHttpCloseHandle(self.0) }; }
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct UpdateCache {
    checked: u64,
    latest: String,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else { return false; };
    !owner.is_empty() && !name.is_empty() && !name.contains('/')
        && owner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().strip_prefix('v').or_else(|| raw.trim().strip_prefix('V')).unwrap_or(raw.trim());
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() { return None; }
    Some((major, minor, patch))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn active_repo() -> String {
    std::env::var("AGY_TURBO_REPO")
        .ok()
        .filter(|r| valid_repo(r))
        .unwrap_or_else(|| DEFAULT_REPO.to_string())
}

fn cache_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGY_TURBO_UPDATE_CACHE") {
        if !p.trim().is_empty() { return PathBuf::from(p); }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("agy-turbo").join("update-cache.json");
        }
    }
    std::env::temp_dir().join("agy-turbo-update-cache.json")
}

fn read_cache() -> Option<UpdateCache> {
    let raw = fs::read_to_string(cache_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache(cache: &UpdateCache) {
    let p = cache_path();
    if let Some(parent) = p.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(json) = serde_json::to_string(cache) {
        let _ = fs::write(&p, json);
    }
}

/// Fetches latest GitHub release tag via `HEAD https://github.com/<repo>/releases/latest` (0 API rate limits).
pub fn fetch_latest_tag(repo: &str) -> Result<String, String> {
    if !valid_repo(repo) { return Err(format!("invalid GitHub repo '{repo}'")); }
    let ua = format!("agy-turbo/{}", env!("CARGO_PKG_VERSION"));
    let obj = format!("/{repo}/releases/latest");

    let sess = try_with_wide(OsStr::new(&ua), |w_ua| unsafe {
        let h = WinHttpOpen(w_ua, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, ptr::null(), ptr::null(), 0);
        if !h.is_null() { h } else { WinHttpOpen(w_ua, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, ptr::null(), ptr::null(), 0) }
    }).map_err(|e| format!("ua encode: {e}"))?;
    if sess.is_null() { return Err(format!("WinHttpOpen failed: {}", std::io::Error::last_os_error())); }
    let sess = WinHttpHandle(sess);
    unsafe { WinHttpSetTimeouts(sess.0, 2500, 2500, 2500, 3000) };

    let conn = try_with_wide(OsStr::new("github.com"), |w_host| unsafe {
        WinHttpConnect(sess.0, w_host, INTERNET_DEFAULT_HTTPS_PORT, 0)
    }).map_err(|e| format!("host encode: {e}"))?;
    if conn.is_null() { return Err(format!("WinHttpConnect failed: {}", std::io::Error::last_os_error())); }
    let conn = WinHttpHandle(conn);

    let req = try_with_wide(OsStr::new("HEAD"), |w_verb| {
        try_with_wide(OsStr::new(&obj), |w_obj| unsafe {
            WinHttpOpenRequest(conn.0, w_verb, w_obj, ptr::null(), ptr::null(), ptr::null(), WINHTTP_FLAG_SECURE)
        })
    }).map_err(|e| format!("req encode: {e}"))?.map_err(|e| format!("obj encode: {e}"))?;
    if req.is_null() { return Err(format!("WinHttpOpenRequest failed: {}", std::io::Error::last_os_error())); }
    let req = WinHttpHandle(req);

    let disable_redir = WINHTTP_DISABLE_REDIRECTS;
    unsafe {
        WinHttpSetOption(req.0, WINHTTP_OPTION_DISABLE_FEATURE, &disable_redir as *const u32 as *const c_void, 4);
    }
    if unsafe { WinHttpSendRequest(req.0, ptr::null(), 0, ptr::null(), 0, 0, 0) } == 0 {
        return Err(format!("GitHub request failed: {}", std::io::Error::last_os_error()));
    }
    if unsafe { WinHttpReceiveResponse(req.0, ptr::null_mut()) } == 0 {
        return Err(format!("GitHub response failed: {}", std::io::Error::last_os_error()));
    }

    let mut status: u32 = 0;
    let mut slen: u32 = 4;
    let _ = unsafe {
        WinHttpQueryHeaders(
            req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, ptr::null(),
            &mut status as *mut u32 as *mut c_void, &mut slen, ptr::null_mut(),
        )
    };
    if !(300..400).contains(&status) {
        return Err(format!("no release redirect from github.com/{repo} (HTTP {status})"));
    }

    let mut loc_buf = [0u16; 512];
    let mut loc_bytes = (loc_buf.len() * 2) as u32;
    if unsafe {
        WinHttpQueryHeaders(
            req.0, WINHTTP_QUERY_LOCATION, ptr::null(),
            loc_buf.as_mut_ptr() as *mut c_void, &mut loc_bytes, ptr::null_mut(),
        )
    } == 0 {
        return Err("missing Location header from GitHub release redirect".into());
    }
    let loc = OsString::from_wide(&loc_buf[..(loc_bytes as usize) / 2]).to_string_lossy().into_owned();
    let tag = loc
        .rsplit_once("/releases/tag/")
        .map(|(_, t)| t.split(['?', '#']).next().unwrap_or(t).trim())
        .filter(|t| parse_semver(t).is_some())
        .ok_or_else(|| format!("unexpected release redirect target: {loc}"))?;
    Ok(tag.to_string())
}

/// Zero-latency (<0.05 ms) cached update check for `SessionStart` snapshot hook.
/// Spawns a detached background refresh at most once per 24 hours when not disabled.
pub fn snapshot_update_notice() -> Option<String> {
    if std::env::var("AGY_TURBO_NO_UPDATE_CHECK").as_deref() == Ok("1") { return None; }
    let now = now_unix();
    let cached = read_cache();
    let stale = cached.as_ref().is_none_or(|c| now.saturating_sub(c.checked) >= CHECK_TTL_SECS);
    if stale {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe)
                .arg("update-check-bg")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                .spawn();
        }
    }
    let latest = cached?.latest;
    let cur = env!("CARGO_PKG_VERSION");
    is_newer(&latest, cur).then(|| format!("agy-turbo v{cur} -> {latest} available (run: agy-turbo update)"))
}

/// Silent background update check invoked by `snapshot` when cache TTL expires.
pub fn run_update_check_bg() {
    if std::env::var("AGY_TURBO_NO_UPDATE_CHECK").as_deref() == Ok("1") { return; }
    let now = now_unix();
    let prev_latest = read_cache().map(|c| c.latest).unwrap_or_default();
    // Write timestamp first so offline sessions do not respawn checks for 24h.
    write_cache(&UpdateCache { checked: now, latest: prev_latest.clone() });
    let repo = active_repo();
    if let Ok(tag) = fetch_latest_tag(&repo) {
        write_cache(&UpdateCache { checked: now, latest: tag });
    }
}

/// Interactive CLI self-updater: `agy-turbo update [--check] [--force] [--version vX.Y.Z] [--repo owner/name]`.
pub fn run_update_cli(args: &[String]) {
    let mut check_only = false;
    let mut force = false;
    let mut version_override: Option<String> = None;
    let mut repo = active_repo();

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--check" | "-c" => check_only = true,
            "--force" | "-f" => force = true,
            "--version" | "-v" => {
                i += 1;
                let Some(v) = args.get(i) else { eprintln!("Error: --version requires a value (e.g. v0.1.2)"); std::process::exit(2); };
                if parse_semver(v).is_none() { eprintln!("Error: invalid semver tag '{v}'"); std::process::exit(2); }
                version_override = Some(if v.starts_with('v') || v.starts_with('V') { v.clone() } else { format!("v{v}") });
            }
            "--repo" => {
                i += 1;
                let Some(r) = args.get(i) else { eprintln!("Error: --repo requires owner/name"); std::process::exit(2); };
                if !valid_repo(r) { eprintln!("Error: invalid repo '{r}'"); std::process::exit(2); }
                repo = r.clone();
            }
            "--help" | "-h" => {
                println!("Usage: agy-turbo update [--check] [--force] [--version vX.Y.Z] [--repo owner/name]");
                println!("Checks GitHub Releases (0 API rate limits) and applies SHA256-verified staged upgrades.");
                return;
            }
            other => {
                eprintln!("Unknown update option '{other}'. Run `agy-turbo update --help`.");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let current = env!("CARGO_PKG_VERSION");
    let target_tag = match version_override {
        Some(t) => t,
        None => match fetch_latest_tag(&repo) {
            Ok(t) => {
                write_cache(&UpdateCache { checked: now_unix(), latest: t.clone() });
                t
            }
            Err(e) => {
                eprintln!("[agy-turbo] Failed to check updates from {repo}: {e}");
                std::process::exit(1);
            }
        },
    };

    let newer = is_newer(&target_tag, current);
    if check_only {
        if newer {
            println!("Update available: agy-turbo v{current} -> {target_tag}");
            println!("Run `agy-turbo update` to install (SHA256 verified).");
        } else {
            println!("agy-turbo v{current} is up to date (latest: {target_tag}).");
        }
        return;
    }

    if !force && !newer {
        println!("agy-turbo v{current} is already up to date (latest: {target_tag}). Pass --force to reinstall.");
        return;
    }

    println!("[agy-turbo] Updating v{current} -> {target_tag} from https://github.com/{repo} ...");
    let exe_path = std::env::current_exe().ok();
    let plugin_root = exe_path.as_deref()
        .and_then(|p| p.parent())
        .filter(|d| d.file_name().is_some_and(|n| n.eq_ignore_ascii_case("bin")))
        .and_then(|d| d.parent())
        .filter(|r| r.join("plugin.json").exists())
        .map(PathBuf::from);
    let local_script = plugin_root.as_ref().map(|r| r.join("scripts").join("install.ps1")).filter(|p| p.exists());

    let status = if let Some(script) = local_script {
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .args(["-Repo", &repo, "-Version", &target_tag]);
        if let Some(ref dir) = plugin_root {
            cmd.arg("-PluginDir").arg(dir);
        }
        cmd.status()
    } else {
        let script_url = format!("https://raw.githubusercontent.com/{repo}/{target_tag}/scripts/install.ps1");
        let dir_arg = plugin_root
            .as_ref()
            .map(|d| format!(" -PluginDir '{}'", d.display().to_string().replace('\'', "''")))
            .unwrap_or_default();
        let ps = format!(
            "$ErrorActionPreference='Stop'; [Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12; \
             $t=Join-Path ([IO.Path]::GetTempPath()) ('agy-upd-' + [guid]::NewGuid().ToString('N') + '.ps1'); \
             try {{ Invoke-WebRequest -UseBasicParsing -Uri '{script_url}' -OutFile $t; & $t -Repo '{repo}' -Version '{target_tag}'{dir_arg} }} \
             finally {{ Remove-Item -Force $t -ErrorAction SilentlyContinue }}"
        );
        Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps])
            .status()
    };

    match status {
        Ok(s) if s.success() => {
            write_cache(&UpdateCache { checked: now_unix(), latest: target_tag });
        }
        Ok(s) => {
            eprintln!("[agy-turbo] Update failed (exit {}).", s.code().unwrap_or(1));
            std::process::exit(s.code().unwrap_or(1));
        }
        Err(e) => {
            eprintln!("[agy-turbo] Failed to launch updater: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semver_and_repo_validation() {
        assert_eq!(parse_semver("v0.1.1"), Some((0, 1, 1)));
        assert_eq!(parse_semver("1.2.3-rc.1"), Some((1, 2, 3)));
        assert_eq!(parse_semver("bad"), None);
        assert!(is_newer("v0.1.2", "0.1.1"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(!is_newer("v0.1.1", "0.1.1"));
        assert!(!is_newer("v0.1.0", "0.1.1"));
        assert!(valid_repo("SIgahoga1/agy-turbo"));
        assert!(!valid_repo("bad;rm -rf /"));
        assert!(!valid_repo("a/b/c"));
    }
}
