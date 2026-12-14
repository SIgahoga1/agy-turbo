<div align="center">

<picture>
  <img src="assets/banner.jpg" alt="agy-turbo — Native Rust MCP Engine for Antigravity 2.0" width="100%" />
</picture>

<br />

<img src="assets/logo.svg" alt="agy-turbo icon" width="72" height="72" />

<h1>agy-turbo</h1>

<p><strong>Zero-runtime native Rust MCP &amp; <code>SessionStart</code> engine for Antigravity 2.0</strong><br />
Direct Windows NT Native API (<code>ntdll.dll</code>) &middot; AVX2 SIMD two-byte search &middot; Lock-free atomic-LRU RAM cache</p>

<p>
  <img src="https://img.shields.io/badge/version-v0.1.0--preview-FF5E1A?style=for-the-badge" alt="Version v0.1.0-preview" />
  <img src="https://img.shields.io/badge/Rust-2021%20%2B%20AVX2-DEA584?style=for-the-badge&logo=rust&logoColor=white" alt="Rust + AVX2" />
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D6?style=for-the-badge&logo=windows&logoColor=white" alt="Windows 10/11 x64" />
  <img src="https://img.shields.io/badge/binary-655%20KB-22D3EE?style=for-the-badge" alt="655 KB Binary" />
  <img src="https://img.shields.io/badge/idle%20RAM-3.1%20MB-10B981?style=for-the-badge" alt="3.1 MB Idle RAM" />
  <img src="https://img.shields.io/badge/adversarial%20tests-15%2F15%20PASS-22C55E?style=for-the-badge" alt="15/15 Tests" />
  <img src="https://img.shields.io/badge/license-MIT-8B5CF6?style=for-the-badge" alt="MIT License" />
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
| **`5.04 ms`**<br><sub>`13.0×` faster than Node.js</sub> | **`0.60 MB`**<br><sub>`40.8×` less than Node.js</sub> | **`0.24 ms`**<br><sub>`32.4×` faster than Node.js</sub> | **`0.13 ms`**<br><sub>`458×` faster than Node.js</sub> |

</div>

> **Credit & Origin:** Inspired by [`agy-fast`](https://github.com/INK-Q/agy-fast) by [@inkwhite](https://github.com/INK-Q) (MIT).
> `agy-turbo` is written from scratch in pure Rust (`~1,950` LOC) — zero JavaScript, zero Node.js/Python runtime, direct `ntdll.dll` / `kernel32.dll` bindings, AVX2 SIMD scanning, Win32 Job Objects, and transactional rollback.

---

## Why `agy-turbo`?

In agentic IDEs, most perceived slowness comes from **tool-call overhead** (serial review per edit/MCP call + extra LLM round-trips) and **context-window bloat** (dumping entire files and noisy build logs):

- **Collapse 3–6 tool calls into 1:** `explore` walks + searches + outlines in a single call; `apply_edits` patches up to 50 files atomically and runs parallel `verifyCmds` inline.
- **Protect your context window & quota:** `quick_outline` and `read_slices` send compact symbol maps and targeted line slices instead of full 1,000-line files; `compactVerify` folds repetitive `Compiling ...` chatter.
- **Zero-overhead native execution:** no V8 startup or GC pauses; direct `NtQueryDirectoryFileEx`, `FILE_DISPOSITION_POSIX_SEMANTICS`, `CreateHardLinkW`, `GetFileAttributesExW`, `WaitForSingleObject`, and runtime-detected AVX2 SIMD.

---

## 📊 Benchmarks: `agy-fast` vs `agy-turbo`

Head-to-head comparison on the exact same machine, files, and inputs using the reproducible harness in [`benchmarks/compare_agy_fast.mjs`](benchmarks/compare_agy_fast.mjs).

> **Environment:** Windows 10 x64 (`10.0.19045`) &middot; Intel Core i3-10100 (4C/8T @ 3.60 GHz) &middot; Node.js `v24.16.0` &middot; `agy-fast v0.3.4` vs `agy-turbo v0.1.0` (`--profile dist`)

| Workload | `agy-fast v0.3.4` (Node.js) | `agy-turbo v0.1.0` (Rust) | Speedup / Savings |
| :--- | ---: | ---: | :--- |
| **Cold start** (`spawn → init → tools/list`, p50) | `65.52 ms` | **`5.04 ms`** | **`13.0×` faster** |
| **Idle RAM** (Working Set / Private) | `39.73 MB` / `24.49 MB` | **`3.10 MB` / `0.60 MB`** | **`12.8×` / `40.8×` less** |
| **Warm RAM** (after indexing 44 MB corpus) | `80.95 MB` / `93.37 MB` | **`42.30 MB` / `39.79 MB`** | **`2.35×` less private** |
| **`SessionStart` hook** (`p50` / `p95`) | `88.03 ms` / `102.30 ms` | **`6.63 ms` / `6.90 ms`** | **`13.3×` faster** |
| **`tools/list` IPC** (`p50`) | `190.4 µs` | **`50.6 µs`** | **`3.8×` faster** |
| **`apply_edits`** — 5k CRLF × 20 hunks (`dryRun`) | `7,663.7 µs` (`7.66 ms`) | **`236.8 µs` (`0.24 ms`)** | **`32.4×` faster** |
| **`apply_edits`** — 5k CRLF × 20 hunks (atomic write) | `9,893.8 µs` (`9.89 ms`) | **`1,576.2 µs` (`1.58 ms`)** | **`6.3×` faster** |
| **`apply_edits` + `verify`** (`git --version`) | `56.22 ms` | **`24.96 ms`** | **`2.3×` faster** |
| **`quick_outline`** — 6 Rust files (cold → warm) | `21.78 ms` → `7.53 ms` | **`1.02 ms` → `0.26 ms`** | **`21.4×` / `29.4×` faster** |
| **`read_slices`** — 4 files `lineRanges` (cold → warm) | `2.76 ms` → `1.00 ms` | **`0.28 ms` → `0.23 ms`** | **`10.0×` / `4.3×` faster** |
| **Search** — small folder (`src/`, 6 files, cold → warm) | `115.43 ms` → `59.58 ms` | **`0.34 ms` → `0.13 ms`** | **`339×` / `458×` faster** |
| **Search** — medium corpus (`957` files / `44 MB`, cold → warm) | `126.31 ms` → `97.19 ms` | **`29.60 ms` → `5.24 ms`** | **`4.3×` / `18.5×` faster** |
| **Distribution & runtime** | Node.js + `576 KB` ESM | **`655 KB` single `.exe`** | **0 external runtimes** |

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
| **`explore` + outlines (1 call)** | Parallel NT walk + AVX2 L1-tiled search + cached symbol outlines | **`5.59 ms`** warm across `957` files / `44 MB` |
| **`fast_fs scan`** | Zero-alloc callback `NtQueryDirectoryFileEx` | **`2.80 ms`** (`3.30 ms` IPC) on `2,110` files / `205` dirs (`100.3 MB`) |
| **`fast_fs clone`** | Zero-write NTFS hardlink (`CreateHardLinkW`) | **`27.3 ms`** vs `fs.cpSync` **`105.1 ms`** (`3.85×` faster, **`0 B`** SSD writes) |
| **`fast_fs rm`** | `FILE_DISPOSITION_POSIX_SEMANTICS` + hardened system & junction guard | **`12.3 ms`** vs `fs.rmSync` **`19.3 ms`** (`1.57×` faster) |
| **Process-tree timeout kill** | Win32 Job Object (`KILL_ON_JOB_CLOSE`) + `WaitForSingleObject` | Terminates `cmd.exe` + grandchild trees atomically — **zero pipe hangs** |
| **Strict multi-file rollback** | In-memory snapshot + reverse restore on commit error | Rolls back already-written files if file #N fails to commit |

---

## 🏗️ Architecture

```mermaid
flowchart LR
    Agent["AI Agent (Antigravity / MCP Client)"] -->|"1 batched JSON-RPC 2.0 call"| MCP["agy-turbo.exe (655 KB Rust)"]
    MCP --> Explore["explore / quick_outline / read_slices"]
    MCP --> Edits["apply_edits + parallel verifyCmds"]
    MCP --> FastFS["fast_fs (scan / rm / clone / stat)"]
    Explore --> Cache["Lock-Free Atomic-LRU FsCache (64 MiB)"]
    Explore --> SIMD["AVX2 Two-Byte SIMD + 16 KiB L1 Tiling"]
    Explore --> NT["ntdll.dll (NtQueryDirectoryFileEx)"]
    FastFS --> NT
    Edits --> Atomic["MoveFileExW + Strict Rollback"]
    Edits --> Job["Win32 JobGuard + WaitForSingleObject"]
```

<details>
<summary><strong>Module Breakdown &amp; Adversarial Verification (15/15 Tests)</strong></summary>

- [`src/nt.rs`](src/nt.rs) — Strictly checked `ntdll.dll` / `kernel32.dll` bindings (`#![deny(unsafe_op_in_unsafe_fn)]`): 8-byte aligned callback `for_each_dir_entry`, stack `[u16; 512]` UTF-16 converter, shared `walk_dirs_parallel`, `GetFileAttributesExW` single-syscall stat, `WaitForSingleObject`, and Win32 `JobGuard`.
- [`src/index.rs`](src/index.rs) — Runtime-detected AVX2 two-byte search + 16 KiB L1-tiled multi-pattern scanning + lazy AVX2 `popcnt` line counting, atomic-LRU `FsCache` (`64 MiB` with 25% partial eviction), O(1)-memory streaming `read_slices`, and deterministic `SessionStart` `snapshot`.
- [`src/edits.rs`](src/edits.rs) — Fused single-pass CRLF detector/normalizer, single-pass output writer, O(hunks) `hunk_diff`, atomic `MoveFileExW` replacement with strict rollback, and bounded concurrent stdout/stderr draining.
- [`src/fs_ops.rs`](src/fs_ops.rs) — Parallel `fast_scan_dir`, O(depth)-handle POSIX `turbo_delete` with hardened guard (blocks drive roots, `C:\Windows\*` except `Temp\*`, `Program Files`, `ProgramData`, `%USERPROFILE%` roots, `\\` & `//` UNC/device paths, and unlinks root junctions without descending), and self-containment-guarded `cas_clone_dir`.
- [`src/mcp.rs`](src/mcp.rs) — Pre-serialized `TOOLS_LIST_JSON`, zero-clone `Value::take()`, and streaming `serde_json::to_writer` responses.
- [`tests/adversarial.rs`](tests/adversarial.rs) — **15 end-to-end adversarial tests** driving the compiled binary:
  1. JSON-RPC resilience & `null` arguments
  2. >350 KB stdout+stderr pipe-deadlock immunity
  3. Atomic edits, duplicate path rejection, CRLF preservation & trailing newline bounds
  4. Same-size cache invalidation & dynamic display headers
  5. Cyrillic CI search, binary skip & short filename slice parsing (`a:2-3`)
  6. System32/drive-root delete guard & nested junction non-descent
  7. Deterministic `snapshot` hook & empty input safety
  8. Root-junction unlink (never deletes target) & `//./C:` forward-slash device block
  9. Self & descendant `clone` infinite-recursion block
  10. Win32 Job Object grandchild-tree timeout kill (zero pipe hang)
  11. Unicode/Cyrillic CI exact line numbers on CRLF files + `exts: []` normalization
  12. Strict multi-file rollback on read-only commit failure + per-hunk `diff` + dir/line-bound guards
  13. O(1)-memory large-file `read_slices` streaming + binary `quick_outline` guard
  14. `snapshot` manifest detection beyond 28 top-level directories
  15. AVX2 1-byte, repeated-char, 31/32/33 boundary & L1-tiled line-number verification

</details>

---

## 🛠️ Included Tools

| Tool | Purpose |
| :--- | :--- |
| **`explore`** | Compound 1-call codebase explorer: parallel NT walk + AVX2 multi-pattern (`a\|b`) search + cached symbol outlines. |
| **`quick_outline`** | Parallel RAM-cached outlines for up to 40 files (`Rust`, `TS/JS`, `Python`, `Go`, `C/C++/Java/C#/Kotlin/Swift`, `PowerShell`, `Markdown`, `JSON`, `YAML`, `TOML`, `CSS`). |
| **`read_slices`** | Batch outlines + targeted line ranges (`path:10-40,80-100`). Large files (`>512 KB`) stream in O(1) memory. |
| **`apply_edits`** | Atomic multi-file/multi-hunk editor (up to 50 files): CRLF preservation, per-hunk `diff`, `dryRun`, `bestEffort`, strict rollback, and parallel `verifyCmds` (`compactVerify` + Job Object timeout). |
| **`fast_fs`** | Native Windows NT API `scan` / `rm` / `clone` / `stat` with zero process spawn and hardened delete/clone guards. |
| **`snapshot` hook** | `SessionStart` hook injecting manifests, `git status --short --branch`, recent commits, and root layout in `~6.6 ms`. |

---

## 📦 Installation

### Option 1 — One-Line PowerShell Install (Windows 10/11 x64)

```powershell
irm https://raw.githubusercontent.com/SIgahoga1/agy-turbo/main/scripts/install.ps1 | iex
```

Downloads the signed-hash GitHub Release archive, verifies `SHA256`, installs into `%USERPROFILE%\.gemini\config\plugins\agy-turbo`, backs up & enables it in `config.json`. Restart Antigravity to activate.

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

- **Platform:** `agy-turbo v0.1.0` is **Windows 10/11 (x64) only** today (direct `ntdll.dll` / `kernel32.dll` bindings). Need macOS or Linux right now? Use [`agy-fast`](https://github.com/INK-Q/agy-fast).
- **Query types:** `agy-fast` supports full regex, glob, fuzzy, and git queries inside `batch_search` plus a standalone `run_checks` tool. `agy-turbo` focuses on ultra-fast multi-pattern literal/CI search (`a|b`) inside `explore` and parallel `verifyCmds` inside `apply_edits` (plus native `fast_fs`).
- **LLM generation speed:** No local plugin changes cloud LLM inference speed — `agy-turbo` cuts local tool latency, collapses multiple turns into one call, and keeps your context window clean.

---

<div align="center">
  <img src="assets/logo.svg" alt="agy-turbo" width="36" height="36" />
  <br />
  <sub>Built with Rust &amp; Win32 NT API &middot; <a href="LICENSE">MIT License</a></sub>
</div>
