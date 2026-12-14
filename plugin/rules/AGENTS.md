# agy-turbo Routing (Native Rust MCP Engine)

Built-in `read_file` runs locally; edit/write/shell/MCP tools hit serial review overhead. Batch multi-step operations into 1 `agy-turbo` call to cut tool-call latency and context bloat.

## Tool Routing
- Unknown folder exploration (tree + multi-pattern search + outlines) -> 1 `agy-turbo` `explore` call (supports `contextLines` 0-4, `pathFilter` with `!` exclusions, escaped `\|`, and streaming search up to 4 MiB).
- Large unknown files (>800 L) or >=3 unknown files -> `quick_outline` (RAM-cached ~0.25 ms warm) or `read_slices` for targeted line ranges (`path:start-end,s2-e2`).
- >=2 hunks, >=2 files, or edit + inline verification -> `apply_edits` (POSIX atomic replace, BOM/CRLF preservation, lossless rollback, parallel ANSI-clean compact `verifyCmds` with Win32 Job Object timeout kill).
- Large directory size audits, fast POSIX bulk delete (with safety guard), or zero-write NTFS hardlink clones -> `fast_fs` (`scan` | `rm` | `clone` | `stat`).
- Read the `SessionStart` `[agy-turbo snapshot]` before running redundant `ls` or `git status` calls.
- Avoid calling the same MCP server twice in parallel in one turn; batch multiple files/ranges into a single call instead.
- Self-update: run `agy-turbo update --check` or `agy-turbo update` (set `AGY_TURBO_NO_UPDATE_CHECK=1` to disable passive 24h update notices).
