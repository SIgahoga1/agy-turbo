# agy-turbo

**Native Rust MCP & `SessionStart` engine for Antigravity 2.0 (and any stdio MCP client) — powered by Windows NT Native API (`ntdll.dll`), AVX2 SIMD search, and a lock-free atomic-LRU RAM cache.**

- **Single `655 KB` native `.exe`** — zero Node.js / Python / external runtime dependencies
- **`3.1 MB` idle RAM (`0.6 MB` private)** and **`5.0 ms` cold start**
- **5 eager MCP tools + `6.6 ms` `SessionStart` snapshot hook**
- **Hardened with `15/15` end-to-end adversarial tests** and `0` Clippy warnings (`-D warnings`)

> **Credit & Origin:** Inspired by [`agy-fast`](https://github.com/INK-Q/agy-fast) by [@inkwhite](https://github.com/INK-Q) (MIT). `agy-turbo` is written from scratch in pure Rust with direct Windows NT Native API bindings, AVX2 SIMD two-byte scanning, Win32 Job Objects, and transactional rollback.

---

## Why `agy-turbo` Exists

In agentic IDEs, most wall-clock latency comes from **tool-call overhead** (serial review per edit/MCP call + extra LLM turns) and **context bloat** (reading entire files and noisy build logs):

1. **Collapse 3–6 tool calls into 1:** `explore` walks + searches + outlines in a single call; `apply_edits` edits up to 50 files atomically and runs parallel `verifyCmds` inline.
2. **Keep the context window lean:** `quick_outline` and `read_slices` send compact symbol maps and targeted line ranges instead of dumping 1,000-line files; `compactVerify` strips `Compiling ...` chatter.
3. **Eliminate runtime & OS bottlenecks:** no Node/V8 startup or GC pauses; direct `NtQueryDirectoryFileEx`, `FILE_DISPOSITION_POSIX_SEMANTICS`, `CreateHardLinkW`, `GetFileAttributesExW`, and AVX2 SIMD search.

---

## Benchmarks: `agy-fast` (Node.js) vs `agy-turbo` (Rust)

Measured head-to-head on the same machine, same files, same inputs using the reproducible harness in [`benchmarks/compare_agy_fast.mjs`](benchmarks/compare_agy_fast.mjs).

**Test environment:** Windows 10 x64 (`10.0.19045`), Intel Core i3-10100 (4C/8T @ 3.60 GHz), Node.js `v24.16.0`, `agy-fast v0.3.4` vs `agy-turbo v0.1.0` (`--profile dist`).

| Benchmark | `agy-fast v0.3.4` (Node.js) | `agy-turbo v0.1.0` (Rust) | Result |
| :--- | ---: | ---: | :--- |
| **Cold start** (`spawn → initialize → tools/list`, p50) | `65.52 ms` | **`5.04 ms`** | **`13.0×` faster** |
| **Idle RAM** (Working Set / Private) | `39.73 MB` / `24.49 MB` | **`3.10 MB` / `0.60 MB`** | **`12.8×` less WS / `40.8×` less private** |
| **Warm RAM** (after indexing 44 MB corpus) | `80.95 MB` / `93.37 MB` | **`42.30 MB` / `39.79 MB`** | **`2.35×` less private RAM** |
| **`SessionStart` hook** (p50 / p95) | `88.03 ms` / `102.30 ms` | **`6.63 ms` / `6.90 ms`** | **`13.3×` faster** |
| **`tools/list` IPC** (p50) | `190.4 µs` | **`50.6 µs`** | **`3.8×` faster** |
| **`apply_edits`** — 5k-line CRLF × 20 hunks (`dryRun`) | `7,663.7 µs` (`7.66 ms`) | **`236.8 µs` (`0.24 ms`)** | **`32.4×` faster** |
| **`apply_edits`** — 5k-line CRLF × 20 hunks (atomic write) | `9,893.8 µs` (`9.89 ms`) | **`1,576.2 µs` (`1.58 ms`)** | **`6.3×` faster** |
| **`apply_edits` + `verify`** (`git --version`) | `56.22 ms` | **`24.96 ms`** | **`2.3×` faster** |
| **`quick_outline`** — 6 Rust files (cold → warm) | `21.78 ms` → `7.53 ms` | **`1.02 ms` → `0.26 ms`** | **`21.4×` cold / `29.4×` warm** |
| **`read_slices`** — 4 files `lineRanges` (cold → warm) | `2.76 ms` → `1.00 ms` | **`0.28 ms` → `0.23 ms`** | **`10.0×` cold / `4.3×` warm** |
| **Search** — small folder (`src/`, 6 files, cold → warm) | `115.43 ms` → `59.58 ms` | **`0.34 ms` → `0.13 ms`** | **`339×` cold / `458×` warm** |
| **Search** — medium corpus (`957` files / `44 MB`, cold → warm) | `126.31 ms` → `97.19 ms` | **`29.60 ms` → `5.24 ms`** | **`4.3×` cold / `18.5×` warm** |
| **Distribution & runtime** | Node.js + `576 KB` ESM | **`655 KB` single `.exe`** | **0 external runtimes** |

### Extra Capabilities in `agy-turbo` (Not in `agy-fast`)

| Capability | Engine | Measured Result |
| :--- | :--- | :--- |
| **`explore` with outlines** | Parallel NT walk + AVX2 L1-tiled search + RAM outlines in 1 call | **`5.59 ms`** warm across `957` files / `44 MB` |
| **`fast_fs scan`** | Zero-alloc callback `NtQueryDirectoryFileEx` | **`2.80 ms`** (`3.30 ms` IPC) on `2,110` files / `205` dirs (`100.3 MB`) |
| **`fast_fs clone`** | Zero-write NTFS hardlink (`CreateHardLinkW`) | **`27.3 ms`** vs `fs.cpSync` **`105.1 ms`** (`3.85×` faster, `0 B` SSD writes) |
| **`fast_fs rm`** | `FILE_DISPOSITION_POSIX_SEMANTICS` + hardened system/junction guard | **`12.3 ms`** vs `fs.rmSync` **`19.3 ms`** (`1.57×` faster) |
| **Process-tree timeout kill** | Win32 Job Object (`KILL_ON_JOB_CLOSE`) + `WaitForSingleObject` | Kills `cmd.exe` + grandchild trees atomically — **zero pipe hangs** |
| **Strict multi-file rollback** | Snapshot backup + reverse restore on commit failure | Restores already-written files if file #N fails to commit |

### Honest Trade-Offs (When to Use What)

- **Platform:** `agy-turbo v0.1.0` is **Windows 10/11 (x64) only** today (direct `ntdll.dll` / `kernel32.dll` bindings). If you need macOS or Linux right now, use `agy-fast`.
- **Search query types:** `agy-fast` supports full regex, glob, fuzzy, and git queries inside `batch_search` plus a standalone `run_checks` tool. `agy-turbo` focuses on ultra-fast multi-pattern literal/case-insensitive search (`a|b`) inside `explore` and parallel `verifyCmds` inside `apply_edits` (plus native `fast_fs`).
- **LLM thinking time:** Neither plugin speeds up cloud LLM token generation — `agy-turbo` eliminates local tool latency, cuts round-trip count via batching, and reduces context-window pressure.

### Reproduce the Benchmark Yourself

```powershell
node benchmarks/compare_agy_fast.mjs "<path-to-agy-turbo.exe>" "<path-to-agy-fast-plugin>" "<small-dir>" "<medium-dir>"
```

---

## Tools Included

| Tool | Description |
| :--- | :--- |
| **`explore`** | 1-call codebase explorer: parallel `NtQueryDirectoryFileEx` walk + AVX2 multi-pattern (`a\|b`) search + cached symbol outlines. |
| **`quick_outline`** | Parallel RAM-cached symbol/section outlines for up to 40 files (`Rust`, `TS/JS`, `Python`, `Go`, `C/C++/Java/C#/Kotlin/Swift`, `PowerShell`, `Markdown`, `JSON`, `YAML`, `TOML`, `CSS`). |
| **`read_slices`** | Batch outlines + targeted line ranges (`path:10-40,80-100`). Files `>512 KB` stream in O(1) memory via `BufReader` without thrashing the cache. |
| **`apply_edits`** | Atomic multi-file/multi-hunk editor (up to 50 files): fused single-pass CRLF preservation, per-hunk `diff`, `dryRun`, `bestEffort`, strict transactional rollback, and parallel `verifyCmds` with `compactVerify` + Win32 Job Object timeout kill. |
| **`fast_fs`** | Native Windows NT filesystem ops (`scan`, `rm`, `clone`, `stat`) with zero process spawn and hardened safety guard (blocks drive roots, `C:\Windows\*` except `Temp\*`, `Program Files`, `ProgramData`, `%USERPROFILE%` roots, UNC/device paths `\\` and `//`, and unlinks root junctions without descending). |
| **`snapshot` hook** | `SessionStart` hook injecting workspace manifests, `git status --short --branch`, recent commits, and top-level layout in `~6.6 ms`. |

---

## Installation (Windows 10/11 x64)

### Option 1 — One-Line PowerShell Install (from GitHub Releases)

```powershell
irm https://raw.githubusercontent.com/SIgahoga1/agy-turbo/main/scripts/install.ps1 | iex
```

Downloads `agy-turbo-windows-x64.zip`, verifies `SHA256`, installs into `%USERPROFILE%\.gemini\config\plugins\agy-turbo`, backs up & enables it in `config.json`. Restart Antigravity to activate.

### Option 2 — Build & Install from Source (Requires Rust)

```powershell
git clone https://github.com/SIgahoga1/agy-turbo.git
cd agy-turbo
.\scripts\install.ps1 -FromSource
```

### Uninstall

```powershell
irm https://raw.githubusercontent.com/SIgahoga1/agy-turbo/main/scripts/uninstall.ps1 | iex
```

### Using with Claude Code / Cursor / Codex (Standard MCP)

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

---

## Architecture & Verification

- [`src/nt.rs`](src/nt.rs) — Checked `ntdll.dll` / `kernel32.dll` FFI: 8-byte aligned callback `for_each_dir_entry`, stack `[u16; 512]` wide-string conversion, shared `walk_dirs_parallel`, `GetFileAttributesExW` single-syscall stat, `WaitForSingleObject`, and Win32 `JobGuard`.
- [`src/index.rs`](src/index.rs) — Runtime-detected AVX2 two-byte SIMD search + L1-tiled scanning + lazy AVX2 `popcnt` line counting, lock-free atomic-LRU `FsCache` (`64 MiB` cap with partial 25% eviction), streaming `read_slices`, and `SessionStart` `snapshot`.
- [`src/edits.rs`](src/edits.rs) — Fused CRLF detection/normalization, single-pass output writer, O(hunks) `hunk_diff`, atomic `MoveFileExW` replacement with strict rollback, and bounded concurrent stdout/stderr draining.
- [`src/fs_ops.rs`](src/fs_ops.rs) — Parallel `fast_scan_dir`, O(depth)-handle POSIX `turbo_delete` with hardened path/junction guard, and self-containment-guarded zero-write `cas_clone_dir`.
- [`src/mcp.rs`](src/mcp.rs) — Pre-serialized `TOOLS_LIST_JSON`, zero-clone `Value::take()`, and streaming `serde_json::to_writer` responses.
- [`tests/adversarial.rs`](tests/adversarial.rs) — **15 end-to-end adversarial tests** driving the compiled binary (JSON-RPC resilience, >350 KB pipe-deadlock immunity, Job Object grandchild-tree timeout kill, strict multi-file rollback, Unicode/Cyrillic CI on CRLF, AVX2 boundary & L1-tiled line numbers, root-junction unlink safety, `//./C:` block, self-clone block, large-file O(1) streaming, and >28-dir snapshot manifest detection).

```powershell
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[MIT](LICENSE)
