<div align="center">

<picture>
  <img src="assets/banner.jpg" alt="agy-turbo — Native Rust MCP Engine for Antigravity 2.0" width="100%" />
</picture>

<br />

<img src="assets/logo.svg" alt="agy-turbo icon" width="72" height="72" />

<h1>agy-turbo</h1>

<p><strong>Zero-runtime native Rust MCP &amp; <code>SessionStart</code> engine for Antigravity 2.0</strong><br />
Direct Windows NT Native API (<code>ntdll.dll</code>) &middot; AVX2 SIMD search &middot; POSIX atomic replace &middot; Built-in self-update</p>

<p>
  <img src="https://img.shields.io/badge/version-v0.1.1-FF5E1A?style=for-the-badge" alt="Version v0.1.1" />
  <img src="https://img.shields.io/badge/Rust-2021%20%2B%20AVX2-DEA584?style=for-the-badge&logo=rust&logoColor=white" alt="Rust + AVX2" />
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D6?style=for-the-badge&logo=windows&logoColor=white" alt="Windows 10/11 x64" />
  <img src="https://img.shields.io/badge/binary-748%20KB%20(403%20KB%20ZIP)-22D3EE?style=for-the-badge" alt="748 KB Binary (403 KB ZIP)" />
  <img src="https://img.shields.io/badge/idle%20RAM-0.76%20MB%20priv-10B981?style=for-the-badge" alt="0.76 MB Idle Private RAM" />
  <img src="https://img.shields.io/badge/tests-27%2F27%20PASS-22C55E?style=for-the-badge" alt="27/27 Tests" />
  <img src="https://img.shields.io/badge/MCP-2025--03--26-8B5CF6?style=for-the-badge" alt="MCP 2025-03-26" />
</p>

<p>
  <a href="#-benchmarks-agy-fast-vs-agy-turbo"><strong>Benchmarks</strong></a> &middot;
  <a href="#-exclusive-native-capabilities"><strong>What's Extra</strong></a> &middot;
  <a href="#-architecture"><strong>Architecture</strong></a> &middot;
  <a href="#-included-tools"><strong>Tools</strong></a> &middot;
  <a href="#-installation"><strong>Install</strong></a> &middot;
  <a href="#-honest-trade-offs"><strong>Trade-offs</strong></a>
</p>

</div>

---

<div align="center">

| Cold Start | Idle Private RAM | 5k-Line CRLF Edit (`dryRun`) | Small Repo Search (warm) |
| :---: | :---: | :---: | :---: |
| **`4.52 ms`**<br><sub>`13.1×` faster than Node.js</sub> | **`0.76 MB`**<br><sub>`33.0×` less than Node.js</sub> | **`0.44 ms`**<br><sub>`16.5×` faster than Node.js</sub> | **`0.19 ms`**<br><sub>`311×` faster than Node.js</sub> |

</div>

> **Credit & Origin:** Inspired by [`agy-fast`](https://github.com/INK-Q/agy-fast) by [@inkwhite](https://github.com/INK-Q) (MIT).
> `agy-turbo` is written from scratch in pure Rust (zero JavaScript, zero Node.js/Python runtime, **only 2 crates: `serde` + `serde_json`**) with direct `ntdll.dll` / `kernel32.dll` / `winhttp.dll` bindings, AVX2 SIMD scanning, POSIX `FileRenameInformationEx`, Win32 Job Objects, lossless byte-exact rollback, and built-in GitHub Releases self-update.

---

## Why `agy-turbo`?

In agentic IDEs, most perceived slowness comes from **tool-call overhead** (serial review per edit/MCP call + extra LLM round-trips) and **context-window bloat** (dumping entire files and noisy build logs):

- **Collapse 3–6 tool calls into 1:** `explore` walks + searches + outlines in a single call; `apply_edits` patches up to 50 files atomically and runs parallel `verifyCmds` inline.
- **Protect your context window & quota:** `quick_outline` and `read_slices` send compact symbol maps and targeted line slices instead of full 1,000-line files; `compactVerify` folds repetitive `Compiling ...` chatter.
- **Zero-overhead native execution:** no V8 startup or GC pauses; direct `NtQueryDirectoryFileEx`, `NtQueryFullAttributesFile`, `FileRenameInformationEx` (POSIX replace), `FILE_DISPOSITION_POSIX_SEMANTICS`, `CreateHardLinkW`, `WaitForSingleObject`, `winhttp.dll`, and runtime-detected AVX2 SIMD.

---

## 📊 Benchmarks: `agy-fast` vs `agy-turbo`

Head-to-head comparison on the exact same machine, files, and inputs using the reproducible harness in [`benchmarks/compare_agy_fast.mjs`](benchmarks/compare_agy_fast.mjs).

> **Environment:** Windows 10 x64 (`10.0.19045`) &middot; Intel Core i3-10100 (4C/8T @ 3.60 GHz) &middot; Node.js `v24.16.0` &middot; `agy-fast v0.3.4` vs `agy-turbo v0.1.1` (`--profile dist`)

| Workload | `agy-fast v0.3.4` (Node.js) | `agy-turbo v0.1.1` (Rust) | Speedup / Savings |
| :--- | ---: | ---: | :--- |
| **Cold start** (`spawn → init → tools/list`, p50) | `59.43 ms` | **`4.52 ms`** | **`13.1×` faster** |
| **Idle RAM** (Working Set / Private) | `40.00 MB` / `25.08 MB` | **`3.97 MB` / `0.76 MB`** | **`10.1×` / `33.0×` less** |
| **Warm RAM** (after indexing 44 MB corpus) | `83.01 MB` / `94.79 MB` | **`42.50 MB` / `39.16 MB`** | **`2.42×` less private** |
| **`SessionStart` hook** (non-git / git repo p50) | `88.03 ms` / `119.47 ms` | **`6.30 ms` / `85.03 ms`** | **`14.0×` / `1.4×` faster** |
| **`tools/list` IPC** (`p50`) | `142.0 µs` | **`51.2 µs`** | **`2.8×` faster** |
| **`apply_edits`** — 5k CRLF × 20 hunks (`dryRun`) | `7,183.6 µs` (`7.18 ms`) | **`436.3 µs` (`0.44 ms`)** | **`16.5×` faster** |
| **`apply_edits`** — 5k CRLF × 20 hunks (POSIX atomic write) | `8,969.9 µs` (`8.97 ms`) | **`1,593.4 µs` (`1.59 ms`)** | **`5.6×` faster** |
| **`apply_edits` + `verify`** (`git --version`) | `47.01 ms` | **`37.21 ms`** | **`1.3×` faster** |
| **`quick_outline`** — 6 Rust files (cold → warm) | `27.07 ms` → `9.98 ms` | **`1.56 ms` → `0.31 ms`** | **`17.4×` / `32.1×` faster** |
| **`read_slices`** — 4 files `lineRanges` (cold → warm) | `2.25 ms` → `0.86 ms` | **`0.29 ms` → `0.24 ms`** | **`7.7×` / `3.6×` faster** |
| **Search** — small folder (`src/`, 7 files, cold → warm) | `105.03 ms` → `59.12 ms` | **`0.42 ms` → `0.19 ms`** | **`250×` / `311×` faster** |
| **Search** — medium corpus (`957+` files / `44 MB`, cold → warm) | `167.25 ms` → `88.96 ms` | **`35.59 ms` → `8.22 ms`** | **`4.7×` / `10.8×` faster** |
| **Distribution & runtime** | Node.js + `576 KB` ESM | **`748 KB` `.exe` (`403 KB` ZIP)** | **0 external runtimes** |

> **Honest note on `v0.1.1` vs `v0.1.0` numbers:** Cold start (`4.52 ms`, p95 `4.85 ms`), non-git `snapshot` (`6.30 ms`), `fast_fs scan` (`2.76 ms`), `fast_fs clone` (`24.72 ms`), and warm private RAM (`39.16 MB`) all improved or stayed flat. Warm medium search went from `5.24 ms` to `8.22 ms` and `dryRun` from `0.24 ms` to `0.44 ms` intentionally: `v0.1.1` no longer silently skips `512 KiB..4 MiB` files (now streamed via AVX2), ranks hits by distinct query-term coverage, and enforces UTF-16/BOM/32 MiB OOM + strict `deny_unknown_fields` guards.

<details>
<summary><strong>Reproduce these exact benchmarks locally</strong></summary>

```powershell
node benchmarks/compare_agy_fast.mjs "<path-to-agy-turbo.exe>" "<path-to-agy-fast-plugin>" "<small-dir>" "<medium-dir>"
```

</details>

---

## ⚡ Exclusive Native Capabilities

Features built into `agy-turbo` that do not exist in `agy-fast`:

| Capability | Under the Hood | Measured Result |
| :--- | :--- | :--- |
| **`explore` + outlines (1 call)** | Parallel NT walk + AVX2 L1-tiled search + `contextLines`/`pathFilter` + `512 KiB..4 MiB` streaming + cached outlines | **`7.79 ms`** warm across `957+` files / `44 MB` |
| **`fast_fs scan`** | Zero-alloc callback `NtQueryDirectoryFileEx` + zero-cost `EaSize` ReparseTag (OneDrive/ProjFS safe) | **`2.76 ms`** on `2,112` files / `206` dirs (`100.7 MB`) |
| **`fast_fs clone`** | Zero-write NTFS hardlink (`CreateHardLinkW`) with snapshot-safe re-clone & `..` guard | **`24.7 ms`** vs `fs.cpSync` **`84.8 ms`** (`3.4×` faster, **`0 B`** SSD writes) |
| **`fast_fs rm`** | `FILE_DISPOSITION_POSIX_SEMANTICS` + pinned TOCTOU-free handle + verbatim `\\?\` long-path guard | **`12.1 ms`** vs `fs.rmSync` **`17.6 ms`** (`1.45×` faster) |
| **POSIX atomic replace + rollback** | `FileRenameInformationEx` (succeeds while IDE/LSP/AV holds file open!) + lossless byte-exact rollback + BOM/CRLF | **0 sharing errors** on open files; restores non-UTF-8 bytes & cleans created dirs |
| **Process-tree timeout kill** | Suspended-attach Win32 Job Object (`KILL_ON_JOB_CLOSE`) + stdin isolation + head+tail ring-buffered ANSI-clean verify | Terminates `cmd /D /S /C` + detached grandchildren before pipe `join` — **zero pipe hangs** |
| **Built-in GitHub self-update** | Native `winhttp.dll` `HEAD /releases/latest` (0 API rate limits) + fail-closed SHA256 staged upgrade | `agy-turbo update --check` / `agy-turbo update` + passive 24h `SessionStart` notice |

---

## 🏗️ Architecture

```mermaid
flowchart LR
    Agent["AI Agent (Antigravity / MCP Client)"] -->|"1 batched JSON-RPC 2.0 call"| MCP["agy-turbo.exe (748 KB Rust)"]
    MCP --> Explore["explore / quick_outline / read_slices"]
    MCP --> Edits["apply_edits + parallel verifyCmds"]
    MCP --> FastFS["fast_fs (scan / rm / clone / stat)"]
    Explore --> Cache["Lock-Free Lazy-LRU FsCache (64 MiB)"]
    Explore --> SIMD["AVX2 Two-Byte SIMD + 16 KiB L1 Tiling"]
    Explore --> NT["ntdll.dll (NtQueryDirectoryFileEx + EaSize)"]
    FastFS --> NT
    Edits --> Atomic["POSIX FileRenameInformationEx + Lossless Rollback"]
    Edits --> Job["Suspended JobGuard + Head+Tail ANSI-Clean Verify"]
```

<details>
<summary><strong>Module Breakdown &amp; Adversarial Verification (27/27 Tests)</strong></summary>

- [`src/nt.rs`](src/nt.rs) — Strictly checked `ntdll.dll` / `kernel32.dll` bindings (`#![deny(unsafe_op_in_unsafe_fn)]`): 8-byte aligned callback `for_each_dir_entry` with zero-cost `EaSize` ReparseTag & `ChangeTime`, NUL-rejecting `try_with_wide`, POSIX `FileRenameInformationEx` atomic replace, `NtQueryFullAttributesFile` symlink-aware stat, `NtResumeProcess` suspended-attach `JobGuard`, and `SetErrorMode`.
- [`src/index.rs`](src/index.rs) — Runtime-detected AVX2 two-byte search + 16 KiB L1-tiled scanning + `512 KiB..4 MiB` streaming search, zero-copy `Arc<String>` lazy-LRU `FsCache` with unified Unicode keys, stateful multi-language outliner, match-centered `explore` with `contextLines`/`pathFilter`/`\|` escape, and OneDrive/ProjFS-safe `SessionStart` `snapshot`.
- [`src/edits.rs`](src/edits.rs) — Lossless byte-exact rollback (`RollbackPlan`), UTF-8 BOM & CRLF preservation, `32 MiB` OOM guard, stdin-isolated `cmd /D /S /C` runner, ring-buffered head+tail `drain_bounded`, and ANSI-clean failure-first `compactVerify` with dynamic `maxVerifyChars` redistribution.
- [`src/fs_ops.rs`](src/fs_ops.rs) — Parallel `fast_scan_dir`, TOCTOU-pinned verbatim `\\?\` `turbo_delete`, OneDrive/ProjFS-aware `is_name_surrogate()` traversal, and snapshot-safe `cas_clone_dir`.
- [`src/mcp.rs`](src/mcp.rs) — Strict `deny_unknown_fields` + `snake_case` aliases, MCP `2025-03-26` negotiation, static tool `annotations` & defaults, zero-clone `Value::take()`.
- [`src/update.rs`](src/update.rs) — Native `winhttp.dll` `HEAD /releases/latest` checker (0 API rate limits), 24h local cache for zero-latency `snapshot` banners, and fail-closed SHA256 staged updater.
- [`tests/adversarial.rs`](tests/adversarial.rs) + unit tests — **27 passing tests** (zero Node.js dependency) covering every security guard, POSIX replace under concurrent readers, lossless UTF-16 rollback, BOM/CRLF preservation, stdin isolation, detached-grandchild pipe-hang immunity, quoted `cmd /D /S /C`, OneDrive/ProjFS ReparseTags, `..` clone bypass, 3rd hardlink snapshot safety, long paths >270 chars, Cyrillic cache invalidation, `ChangeTime` preserved-mtime invalidation, stateful outliner, head+tail ANSI-clean verify, MCP `2025-03-26` + `deny_unknown_fields`, and self-update CLI/banner.

</details>

---

## 🛠️ Included Tools

| Tool | Purpose |
| :--- | :--- |
| **`explore`** | Compound 1-call explorer: parallel NT walk (OneDrive/ProjFS-safe) + AVX2 multi-pattern (`a\|b`, escape `\|`) search + match-centered snippets + `contextLines` (`0–4`) + `pathFilter` (`!`-exclusions) + `512 KiB..4 MiB` streaming + cached outlines. |
| **`quick_outline`** | Stateful RAM-cached outlines for up to 40 files (BOM/fence/comment-aware `Rust`, `TS/JS` classes, `Python`, `Go`, `C/C++/Java/C#/Kotlin/Swift`, `PowerShell`, `Markdown`, `JSON`, `YAML`, `TOML`, `CSS`). |
| **`read_slices`** | Batch outlines + targeted line ranges (`path:10-40,80-100`). Large files (`>512 KB`) stream in O(1) memory. |
| **`apply_edits`** | Atomic multi-file/multi-hunk editor (up to 50 files): POSIX `FileRenameInformationEx` replace (works on open files), UTF-8 BOM/CRLF preservation, lossless byte-exact rollback, `32 MiB` OOM guard, and parallel ANSI-clean head+tail `verifyCmds` with suspended Win32 Job Object kill. |
| **`fast_fs`** | Native Windows NT API `scan` / `rm` / `clone` / `stat` with zero process spawn, OneDrive/ProjFS `EaSize` ReparseTag handling, TOCTOU-pinned handles, verbatim `\\?\` long paths, and snapshot-safe hardlink re-clone. |
| **`snapshot` hook** | `SessionStart` hook injecting manifests, `git status --short --branch`, recent commits, root layout (`~6.3 ms` non-git / `~85 ms` git repo), and passive 24h GitHub update notice (`<0.05 ms`). |
| **`update` CLI** | Zero-dependency native `winhttp.dll` self-updater (`agy-turbo update --check` / `agy-turbo update`): 0 GitHub API rate limits, fail-closed SHA256 verification, staged live upgrade. |

---

## 📦 Installation

### Option 1 — One-Line PowerShell Install (Windows 10/11 x64)

```powershell
irm https://raw.githubusercontent.com/SIgahoga1/agy-turbo/main/scripts/install.ps1 | iex
```

Downloads the GitHub Release archive, verifies its `SHA256` against `SHA256SUMS.txt` (fail-closed), stages & smoke-tests the binary before touching your live plugin, installs into `%USERPROFILE%\.gemini\config\plugins\agy-turbo`, and enables `plugins."agy-turbo".enabled` in `config.json`. Restart Antigravity to activate.

### Self-Update (Built into `v0.1.1+`)

```powershell
# Check if a newer GitHub Release is available (0 GitHub API rate limits)
"%USERPROFILE%\.gemini\config\plugins\agy-turbo\bin\agy-turbo.exe" update --check

# Download, verify SHA256, and stage-upgrade in place (even while Antigravity is open)
"%USERPROFILE%\.gemini\config\plugins\agy-turbo\bin\agy-turbo.exe" update
```

`SessionStart` passively checks at most once every 24 hours via a detached background refresh (adding `<0.05 ms` to `snapshot`) and displays a 1-line notice when a newer release exists. Set `AGY_TURBO_NO_UPDATE_CHECK=1` to disable passive checks.

### Option 2 — Build & Install from Source (Requires Rust)

```powershell
git clone https://github.com/SIgahoga1/agy-turbo.git
cd agy-turbo
.\scripts\install.ps1 -FromSource
```

<details>
<summary><strong>Uninstall &amp; Standard MCP Config (Claude Code / Cursor / Codex)</strong></summary>

#### Uninstall

```powershell
irm https://raw.githubusercontent.com/SIgahoga1/agy-turbo/main/scripts/uninstall.ps1 | iex
```

#### Use with Claude Code / Cursor / Codex

`agy-turbo` speaks standard **JSON-RPC 2.0 over stdio**:

```json
{
  "mcpServers": {
    "agy-turbo": {
      "command": "C:\\path\\to\\agy-turbo.exe",
      "args": ["mcp"]
    }
  }
}
```

#### Local Dev Verification

```powershell
cargo clippy --all-targets -- -D warnings
cargo test
```

</details>

---

## ⚖️ Honest Trade-Offs

- **Platform:** `agy-turbo v0.1.1` is **Windows 10/11 (x64) only** today (direct `ntdll.dll` / `kernel32.dll` / `winhttp.dll` bindings). Need macOS or Linux right now? Use [`agy-fast`](https://github.com/INK-Q/agy-fast).
- **Query types:** `agy-fast` supports full regex, glob, fuzzy, and git queries inside `batch_search` plus a standalone `run_checks` tool. `agy-turbo` focuses on ultra-fast multi-pattern literal/CI search (`a|b`) inside `explore` and parallel `verifyCmds` inside `apply_edits` (plus native `fast_fs`).
- **LLM generation speed:** No local plugin changes cloud LLM inference speed — `agy-turbo` cuts local tool latency, collapses multiple turns into one call, and keeps your context window clean.

---

<div align="center">
  <img src="assets/logo.svg" alt="agy-turbo" width="36" height="36" />
  <br />
  <sub>Built with Rust &amp; Win32 NT API &middot; <a href="LICENSE">MIT License</a></sub>
</div>
