# omp-ffi

C ABI for oh-my-pi's file, search, hashline-edit, shell, and PTY engine backends.

- `omp-xfs` supplies pi's grep dialect, glob dialect, gitignore-aware walk, and
  search limits.
- `omp-vfs` supplies the host filesystem used by read/write and search.
- `omp-edit` supplies the complete hashline edit engine (parser, engine,
  snapshot store, tag recovery, clipboard/no-op guard).
- `omp-ast` supplies ast-grep structural search, in-memory match, and rewrite.
- `omp-shell` supplies the embedded Bash engine, its in-process builtins, and the Unix PTY/proctree primitives used by the PTY engine.

Exported tool families: `grep`, `glob`, `bash`, `read`, `write`, `hashline`
(only edit mode), `ast_grep`, `ast_edit`, plus the shell-job subset needed to
build a `wait` tool in a C++ host, and host-independent PTY engine primitives
(`omp_pty_*`) for interactive console/service paths. There is no separate `ls`
tool in oh-my-pi; directory listing is part of `read` (and is exported by
`omp_read_file`).

## Build and package layout

```sh
cargo build --release --locked -p omp-ffi
```

The crate builds a static library (`libomp_tools.a` on Unix, `omp_tools.lib`
on Windows) with the header in `include/omp_tools.h`. Release archives are
published per feature variant (`full`, `core`, `core-ast`, `core-shell`); each
archive contains:

```text
omp-tools-v<abi>-omp<upstream>[-<variant>]/
├── include/omp_tools.h
├── lib/libomp_tools.a              # lib/omp_tools.lib on Windows
├── lib/cmake/omp_tools/omp_toolsConfig.cmake
└── share/licenses/...
```

With CMake:

```cmake
find_package(omp_tools CONFIG REQUIRED)
target_link_libraries(my_harness PRIVATE omp_tools::omp_tools)
```

`OMP_TOOLS_ABI_VERSION` and `OMP_TOOLS_UPSTREAM_VERSION` in the header mirror
`omp_tools_abi_version()` and `omp_tools_upstream_version()`. Release tags are
`omp-tools-v<abi>-omp<upstream>`; `.github/workflows/omp-tools-release.yml`
builds Linux x86_64, macOS arm64, and Windows x86_64 and verifies the tag
against the workspace version.

## ABI conventions

- All strings are UTF-8; paths are host paths (relative paths resolve against
  each call's `cwd` option, or the process cwd when omitted).
- Functions taking `omp_error*` clear it on entry. A non-zero return carries a
  code (`OMP_ERR_*`) and, when an error pointer is supplied, an owned
  `message` released with `omp_error_free()`.
- Every result has a matching `*_free()` function. Free functions are safe to
  call on a zeroed structure and reset it afterwards. Strings returned by
  helpers are released with `omp_string_free()`, string lists with
  `omp_string_list_free()`, and `u32` lists with `omp_u32_list_free()`.
- `omp_cancel*` is thread-safe. Pass one to long-running operations and abort
  it from the host to stop them; `timeout_ms == 0` means no timeout for every
  option struct that has the field.
- Callbacks are synchronous and receive borrowed pointers valid only for the
  call. Do not block in a callback: enqueue work to the host event loop.
- `extern "C"` entry points catch Rust panics at the ABI boundary; C++ code
  must not let exceptions unwind through callbacks.

## Integration boundary: Rust engine primitives only

oh-my-pi's tools are written across two layers:

- **TypeScript tool classes** in `packages/coding-agent/src/tools/` own the
  model-facing tool contract and host policy (schema, prompts, approvals,
  formatting, grouping/pagination, session state, routing to URLs/media/
  archives, orchestration).
- **Rust native engines** behind the N-API addon (`@oh-my-pi/pi-natives`, built
  from `crates/natives` plus `omp-xfs`, `omp-vfs`, `omp-edit`, `omp-ast`,
  `omp-shell`, `omp-builtins`) own the deterministic native work.

`omp-ffi` exports **only the Rust engine layer**. It is not a drop-in port of
oh-my-pi's TypeScript tools. The C++ host must implement the tool semantics
that omp's TypeScript tool layer normally provides. `omp-ffi` does not add
engine capabilities beyond the Rust crates (no TS-layer port, no persistent
EditStore blob, no host write fence, no shell state serialization, no split
stdout/stderr for persistent runs, no task/MCP orchestration).

### Exported engine capabilities

| Area | Exported C ABI capability |
|---|---|
| Common | `omp_error`, `omp_cancel`, version strings, string/list/u32 helpers |
| Read | `omp_read_file`: local host file bytes + UTF-8/BOM/LF handling; inline selectors (`:N`, `:N-M`, `:N+K`, `:N-`, `:-N`, comma ranges, `:raw`, `:raw:N-M`); hashline `[path#TAG]` + `N:line` output; recursive directory listing (depth 2, 12 children/dir, uncapped root); `max_lines`/`max_bytes` truncation; optional store snapshot + seen-lines recording; `cwd`/`display_path` |
| Write | `omp_write_file`: atomic sibling-temp + rename write, permission preservation, optional parent creation, hashline prefix stripping, optional store snapshot + tag |
| Hashline edit | helper APIs (`omp_hashline_file_hash`, header/numbered-lines formatting, prefix stripping/splitting, truncation notice, op counting); in-memory `omp_edit_store` (snapshot/tag/seen-lines/history/relocate/clear); `omp_hashline_preview` and `omp_hashline_apply` over hashline payloads with per-file diff/outcome, unique-suffix recovery, atomic writes, and `block_auto_generated`/`plan_*` policy knobs |
| Grep | compiled pi regex engine (literal fallback), in-memory buffer search, native filesystem search with glob/type/exclude/recursive/hidden/gitignore/follow-links/mode/context/caps; flat results + counts |
| Glob | native filesystem glob walk with pi glob dialect, type/recursive/hidden/gitignore/cache/mtime/node_modules/exclude/limit options |
| AST | path-based `omp_ast_grep`, `omp_ast_edit` (dry-run or write), in-memory `omp_ast_match_source`; linked grammars, selector/strictness/meta/limits, parse errors + `missing_grammars`; a rewrite template naming a `$NAME` its pattern never binds is rejected (`Error::Invalid`, not silent empty text); a `.h` inferred as C retries as C++ when the C parse has error nodes and the C++ parse is clean (an explicit `lang` pins the language) |
| Shell | persistent embedded Bash session (`new`/`run`/`execute`/`abort`/`fork`/`adopt`), cwd/env/session_env/snapshot_path (startup script), timeout/cancel, merged output chunk callback, in-process `omp-builtins` (`rg`/`grep`/`fd`/`find`/`sed`/`awk`/`jq`/...); shell background-job subset (observe_jobs, job listener, get_exit/wait/read_output/watch_output/cancel/release, live count); `omp_shell_analyze_approval`; `omp_shell_repair_heredoc_continuations`; `omp_shell_pids` / `omp_shell_held_processes`; per-run host commands (`omp_shell_commands`); PipeStreams taps (`omp_pipe_streams_*`, `omp_shell_run_options.streams`, `omp_shell_job_streams`) |
| PTY | `omp_pty_new/start/free`, raw-byte event callback (`STARTED`/`OUTPUT`/`EXIT`), raw `omp_pty_write`, `omp_pty_resize`, `omp_pty_terminate`/`kill`, `omp_pty_pid`/`is_running`, non-blocking `omp_pty_get_exit`, `omp_pty_wait` (timeout/cancel), `omp_pty_awaits_input`; Unix PTY + session/controlling tty, Windows ConPTY + Job Object; linked in the `shell` feature variants |
| Edit helpers | `omp_edit_inspect` (payload paths/digests/file intents) and `omp_edit_auto_generated_message` in addition to the hashline helpers/store/preview/apply |

### What omp's TypeScript tool layer adds — host responsibilities

The host must reimplement the following tool semantics when replacing omp:

| Tool | TS tool-layer work (host must implement unless FFI already covers it) |
|---|---|
| **Read** | URL/internal-URL routing and fetching, archive members, PDF/SQLite/media/notebook readers, special selectors (`:conflicts`, `:img`, `?q=`), special-file rejection/policies, line-selector format details/bracket context metadata, suffix/path recovery hints, approval tiers/exclusions, output details/notices, artifact-spill policies. FFI only covers local files/directories and the subset above. |
| **Write** | archive/notebook/SQLite writers, LSP format-on-write + ACP bridge, file lock/write ordering, plan-mode/auto-generated/approval policy, selector-misfire guards, snapshot/conflict handling, writethrough diagnostics, host path policy. FFI writes native files atomically and optionally strips prefixes/records store. |
| **Hashline edit** | tool schema/prompt/description, streamed-arguments/preview UX, approval and plan/sandbox policy, URL-resolution callbacks, LSP/ACP writethrough, multi-file host policy, session persistence of the store (process-local in omp too), rendering the tool result to the model. FFI provides store, preview, apply, recovery and atomic native writes. |
| **Grep** | path/range filtering (`selectorLineRanges`), archive/URL search adapters, file grouping/output formatting, pagination (`skip`), per-file/global match caps, approval/exclusion policy, no-match hints, **seen-lines registration**: after grep, call `omp_edit_store_record_snapshot_file(store, abs_path, shown_line_numbers, n)` per matched file (omp's `grep.ts` does the equivalent via `recordSnapshotTags` + `recordFullySeenRows`). FFI returns flat matches; it does not record provenance during grep. |
| **Glob** | root normalization/validation, approval policy, session ignore/exclude policy, grouped path output, result limits and hints, custom backend operations. FFI runs the configured native walk and returns matches. |
| **Ast grep/edit** | schema/ops conversion, resolve session `cwd` to an absolute path before calling FFI (FFI uses the path it is given), approval policy, recording snapshots into the edit store after results, result formatting/warnings. FFI performs matching/rewriting/source matching; non-dry-run `omp_ast_edit` writes directly (no TS host writer/fence). |
| **Bash** | approval analysis/interception, tool-command dispatch, user-shell snapshot creation for `snapshot_path` (omp's `shell-snapshot.ts` builds a startup rc snapshot; not runtime state export), output sanitization/truncation/spill/formatting, notice text, background-job promotion and async job manager, PTY/interactive terminal UI, keyboard encoding and service lifecycle, command policy/blocklists, persistent-state restore policy, external-process sandboxing. FFI provides the embedded shell, builtins, merged chunks, timeouts/cancel, shell-job observation/wait operations, and raw PTY engine primitives (`omp_pty_*`). |
| **Wait** | global job registry across shell jobs + host-built subagent/service/MCP tasks, wait-any/all discovery, idle/cache windows, settle-event coalescing, model-facing result text, agent-loop wakeups and cancellation propagation. FFI provides the shell job subset only. |
| **Not exported at all** | `find` semantic search, `todo`, `ask`, `task`, `checkpoint`/`rewind`, `context_notes`, `new_context`, `memory_*`/`retain`/`recall`/`reflect`/`learn`, `manage_skill`, `lsp`, `debug`, `github`/`gitlab`, `web_search`, `security_scan`, `eval`, `computer`, browser/media/TTS/video tools, MCP/extension tools. These are host/agent-layer tools or need future Rust engine crates. |

### Useful host mappings with the existing ABI

- **Grep -> hashline store**: group grep matches by file and call
  `omp_edit_store_record_snapshot_file(store, absolute_path, seen_lines,
  seen_lines_len)` with only the line numbers actually shown to the model. This
  matches oh-my-pi's TS grep behavior without changing `omp-xfs` (it re-reads
  matched files).
- **AST cwd**: resolve the host cwd to an absolute path before calling
  `omp_ast_grep` / `omp_ast_edit`; `omp_ast_match_source` works on memory
  source.
- **Persistent shell state**: keep the same `omp_shell*` handle for the
  session. Cross-process state restore is host policy; the ABI provides the
  engine, not a serialization format.
- **Background jobs**: the shell-job subset is exported; the host's global
  job manager composes it with its own non-shell jobs and implements `wait`.
- **Parity checklist for every host tool**: schema/prompt + path resolution +
  approval/sandbox policy + output formatting/truncation + store/provenance
  updates + session persistence + error/notice mapping + orchestration.

## Explicitly out of scope (v0.6.1)

The following omp/TS-layer or UX-only capabilities are intentionally **not**
exported; the host implements or omits them:

- custom `FileSystem` provider / `ShellFilesystem` callback ABI;
- notebook helpers (`notebookToEditableText` and notebook serialization);
- EditStore export/import/cross-process persistence;
- AST wasm dynamic grammar loading / `__ompSetGrammarDir` (only linked
  grammars: Bash, C, C++, CSS, Diff, Go, HTML, Java, JavaScript, JSON,
  Markdown, Python, Regex, Rust, TOML, TypeScript, YAML);
- media/PDF/image helpers (`renderPdfPage`, `rasterizeSvg`, audio/video/image
  native modules);
- streaming `EditSession` incremental argument previews
  (`push`/`set_args_json`/`finish`/preview callbacks);
- `editDescription` / `editGrammar` prompt strings;
- `parseCodeStatus`, `extractInlineSloppyRegions`, edit auto-repair/magic
  workflows;
- block/summary helpers: `blockRangeAt`, `nodeChainAt`,
  `enclosingBlockBoundaries`, `warmBlockParse`, `summarizeCode` /
  `summarizeCodeAsync`;
- generic diff helpers (`diffLines`, `diffWords`, `diffLineRuns`,
  `editDiffString`, `editDiffPreview`);
- Grep/Glob streaming callbacks (`onMatches`/`onMatch`) and memory
  `has_match`;
- `isCredentialFileName`, `shellBuiltins`, `shellReservedCommandNames`;
- `ShellSpeech` / minimizer / `RunTrace` / `ShellVisualization`;
- `ShellAccess` / `FileChangePrivacy` / shell file-change reporting;
- `ShellDeadline` pause/resume, one-shot split `executeShellStreams`;
- `PipeStreams` is exported for run/job pipe taps, but run trace nodes and
  shell visualization are not.
- terminal emulation, ANSI/VT rendering, keyboard protocol encoding
  (kitty/modifyOtherKeys), clipboard, accessibility, readiness probes, service
  managers, log persistence, and host UI/event-loop indirection for PTY
  sessions; `omp_pty` only exports raw byte output and input bytes;
- `omp_pty_adopt` / external PTY FD injection; the engine owns PTY creation
  (if a host cannot create child processes in its environment, run the engine
  on the other side of that boundary rather than injecting a foreign PTY).

These are deliberate cuts to keep `omp-ffi` on the Rust engine boundary and
avoid modifying upstream oh-my-pi crates.

## Binary size optimization (static linking)

The release pipeline produces feature-gated static libraries and builds each
variant with a suitable profile:

| Variant | Features | CI profile | C ABI functions |
|---|---|---|---|
| `core` | grep, glob, read, write, hashline | `ffi-release` | no AST/shell |
| `core-ast` | core + ast | `ffi-release` | no shell |
| `core-shell` | core + shell | `release` | no ast tools |
| `full` | core + ast + shell | `release` | everything |

`ffi-release` is defined in the workspace `Cargo.toml` as a thin-LTO,
`codegen-units = 16` profile; shell-containing variants stay on the workspace
`release` profile because its fat LTO currently gives the smaller final
dead-stripped executable.

### What the repository already does for size

- **Feature gating** (`crates/ffi/Cargo.toml`): `omp-xfs`, `omp-vfs`,
  `omp-edit`, `omp-ast`, and `omp-shell` are optional dependencies selected by
  `grep`, `glob`, `read`, `write`, `hashline`, `ast`, and `shell` features.
- **Release variants** (`.github/workflows/omp-tools-release.yml`): CI builds
  and publishes `core`, `core-ast`, `core-shell`, and `full` archives per
  platform. Each archive is self-contained (`libomp_tools.a` or
  `omp_tools.lib`); link one variant matching the tools the host actually
  uses.
- **CMake link options** (`cmake/omp_toolsConfig.cmake`): the imported
  `omp_tools::omp_tools` target carries `-Wl,-dead_strip` on Apple,
  `-Wl,--gc-sections` on Linux, and `/OPT:REF /OPT:ICF` on MSVC through
  `INTERFACE_LINK_OPTIONS`, plus the required system libraries.
- **Measured result** (local macOS arm64, release build, host linked with
  dead stripping and stripped):

  | Host uses | Before optimization | Current `core`/`core-ast` |
  |---|---:|---:|
  | only `omp_tools_abi_version()` | ~63 MB (no dead strip) / 17 KB | ~17 KB |
  | grep buffer search only | ~39 MB stripped | ~2.5 MB stripped |
  | shell (`omp_shell_new` + run) | ~51 MB stripped | ~51 MB stripped (`core-shell`/`full`) |

  Raw archive sizes are ~34 MB for `core` and ~81 MB for shell variants (the
  compressed `.tar.gz` is smaller); the host executable is what matters and
  depends on the linked variant plus linker flags.

### Optional host-side optimizations

- **Choose the smallest release variant**:
  - no AST, no Bash: use `core`;
  - AST tools only: use `core-ast`;
  - Bash/wait but no AST: use `core-shell`;
  - only use `full` when both AST and Bash tools are linked.
- **Use the CMake target** (`find_package(omp_tools CONFIG REQUIRED)`), which
  applies the platform dead-strip flags automatically. For a custom build
  system add them yourself: `-Wl,-dead_strip` (Apple), `-Wl,--gc-sections`
  (Linux), `/OPT:REF /OPT:ICF` (MSVC).
- **Strip and optimize the final host**: `-s`/`strip` on Unix,
  `/DEBUG:NONE` on MSVC, `-Os`/`-ffunction-sections -fdata-sections` where
  useful, and host-side LTO if available. Never link the archive with
  `--whole-archive` / `/WHOLEARCHIVE`.
- **Build a custom subset from source** when needed:

  ```sh
  # example: grep/glob/read/write only (includes hashline store support for read)
  cargo build --profile ffi-release --locked -p omp-ffi \
    --no-default-features --features grep,glob,read,write
  ```

  Available features: `grep`, `glob`, `read`, `write`, `hashline`, `ast`,
  `shell`, and the `core` convenience group. Link at most one static library
  variant per host: common C ABI symbols (`omp_error_free`, cancellation,
  version functions) would collide if two variants were linked together.
- **Optional further source-level trimming**: `omp-shell` currently enables
  `omp-builtins`'s full `utils` feature set (uutils ports, `jq`/jaq, tar,
  rsync, perl, ast-grep, etc.). A custom fork build can switch that dependency
  to `default-features = false` and enable only the required `util.*`
  features (keeping at least `util.procs` for the shell host) to shrink the
  shell variants further. This is not enabled by default because it changes
  the Bash tool's builtin command surface.
- **Avoid unused references in the host**: do not eagerly register tables of
  all tool function pointers; call only the C ABI functions the host uses so
  dead stripping can drop the rest.
- **Measure on real links**: compare the host executable with `size`/`strip`,
  not just `.tar.gz` size, when evaluating changes.

## Host wiring per tool

The C++ harness owns the model-facing tool loop, approvals, truncation/display
formatting, and session state. `omp-ffi` owns the native work and returns
structured data.

### Hashline editing (only edit mode)

Hashline is the sole exported edit protocol. The workflow is stateful: a
persistent `omp_edit_store` records file snapshots and which lines the model
actually saw, so tags and unseen-line guards validate across calls.

1. Create a store for the session:

   ```c
   omp_edit_store* store = omp_edit_store_new();
   ```

   `omp_edit_store_new_with_limits(max_paths, max_versions, max_total_bytes)`
   sets explicit retention limits. Free with `omp_edit_store_free`.

2. Read files with that store. `omp_read_file` with `hashline = 1` emits
   `[path#TAG]` plus `N:line` rows, records the snapshot and the displayed
   line numbers, and returns the 4-hex `tag` in `omp_read_result.tag`.
   Directory reads list entries recursively (depth 2, 12 children per
   directory, root uncapped) and honor line selectors.

3. Format helper APIs are exported for host-side composition and UI:
   - `omp_hashline_file_hash(text)`
   - `omp_hashline_format_header(path, tag)`
   - `omp_hashline_format_numbered_lines(text, start_line)`
   - `omp_hashline_strip_one_prefix(line)`
   - `omp_hashline_strip_prefixes(lines, len, &list, &err)`
   - `omp_hashline_strip_new_line_prefixes(lines, len, &list, &err)`
   - `omp_hashline_split_addressable_lines(text, &list, &err)`
   - `omp_hashline_is_read_truncation_notice(line)`
   - `omp_hashline_count_ops(input, &list, &err)`

   Store APIs mirror the oh-my-pi edit store:
   - `omp_edit_store_record_snapshot` /
     `omp_edit_store_record_snapshot_file`
   - `omp_edit_store_record_seen_lines` /
     `omp_edit_store_record_seen_lines_from_body`
   - `omp_edit_store_head_text` / `omp_edit_store_head_hash` /
     `omp_edit_store_by_hash_text` / `omp_edit_store_seen_lines`
   - `omp_edit_store_invalidate` / `omp_edit_store_relocate` /
     `omp_edit_store_clear` / `omp_edit_store_close`
   - `omp_edit_inspect(mode, args_json, &inspection, &err)` projects target
     paths, matcher digests and delete/move intents before execution
   - `omp_edit_auto_generated_message(absolute_path, display_path)` returns
     the generated-file guard message or NULL

4. Preview a hashline payload without writing:

   ```c
   omp_hashline_options opts;
   omp_hashline_options_init(&opts);
   opts.cwd = session_cwd;
   opts.enforce_seen_lines = 1;   // enforce read provenance
   opts.max_columns = 512;        // display cap used for truncated-line checks
   omp_hashline_preview_result preview = {0};
   omp_hashline_preview(store, &opts, payload, &preview, &err);
   ```

   Each preview file has `path`, `diff` or `error`, optional
   `first_changed_line`, `op`, and `rename`. Free with
   `omp_hashline_preview_result_free`.

5. Apply the payload:

   ```c
   omp_hashline_apply_result applied = {0};
   int rc = omp_hashline_apply(store, &opts, payload, &applied, &err);
   if (rc != 0) { /* invalid arguments / ABI error */ }
   else if (applied.is_error) { /* edit rejected: show applied.text */ }
   else { /* applied.text + per-file outcomes */ }
   ```

   Edit rejections return `rc == 0` with `applied.is_error == 1`, `error_kind`,
   and a model-facing `applied.text`. Per-file outcomes include `path`,
   `display_path`, `op`, `move_to`, `diff`, `old_text`, `new_text`,
   `snapshots_pruned`, `diagnostics_json`, `warnings`, `text`,
   `parse_regressed`, and `rejection`. Free with
   `omp_hashline_apply_result_free`.

   Apply writes atomically through a sibling temp file and preserves existing
   permissions. Missing target paths get the same unique suffix recovery walk
   as the oh-my-pi edit tool. `block_auto_generated` defaults to 1; set
   `plan_active` / `plan_writable_roots` to enforce plan-mode write policy.
   Internal URL schemes are not exposed by this ABI; payloads targeting
   `scheme://` URLs are returned as unresolved.

### `read` / `write`

`omp_read_options_init` sets `max_lines = 3000`, `max_bytes = 51200`,
`hashline = 1`. Set:

- `path`: path plus inline selector:
  - `:N`, `:N-M`, `:N+K`, `:N-` (onward), `:-N` (last N lines)
  - comma-separated range lists (`:5-16,960-973`)
  - `:raw`, or a range combined with raw (`:raw:50-100`)
  - literal existing paths win over selector parsing
- `cwd`, optional `display_path`
- `store`: record snapshot + seen lines for hashline edits
- `max_lines`, `max_bytes`, `hashline`, `line_numbers`

`omp_read_file` returns formatted `text`, `resolved_path`, `display_path`,
`tag`, `is_directory`, `truncated`/`truncated_by`, and line/byte counts.
Normal file reads: BOM-stripped, LF-normalized, binary (NUL) and invalid
UTF-8 rejected; hashline view prepends `[display#TAG]`, preserves original line
numbers across ranges/gaps, appends a truncation notice when capped; directory
reads list entries and honor selectors/truncation. Free with
`omp_read_result_free`.

`omp_write_options_init` sets `create_parents = 1` and
`strip_hashline_prefixes = 1`. `omp_write_file` optionally strips a consistent
hashline line-number prefix scheme from UTF-8 content, writes atomically via a
sibling temp file + rename preserving existing permissions, and (when `store`
is set) records the written snapshot and returns its tag. Result fields:
`bytes_written`, `created`, `stripped_prefixes`, `tag`, `resolved_path`; free
with `omp_write_result_free`.

Current read/write scope: local host files and directories. Remote/internal
URLs, archive members, PDFs, SQLite, images/audio/video, and selectors such as
`:conflicts` / `:img` are not exported by this ABI yet.

### `grep` / `glob` / AST

- Grep:
  1. `omp_grep_engine_new(pattern, ignore_case, multiline, &err)` compiles the
     pi regex dialect once (with literal fallback).
  2. Fill `omp_grep_options` via `omp_grep_options_init` and call
     `omp_grep_path`, or use `omp_search_options_init` + `omp_grep_buffer` for
     in-memory content.
  3. Results carry flat matches with context, counts, limit/oversize/binary
     state, and `literal_fallback`.
- Glob: `omp_glob_options_init` sets recursive/gitignore defaults; call
  `omp_glob`. Use `exclude`, `file_type`, `hidden`, `cache`, `sort_by_mtime`,
  `include_node_modules`, `max_results`, `timeout_ms`, `cancel`.
- AST: `omp_ast_grep`, `omp_ast_edit` (preview/write via `dry_run`), and the
  in-memory `omp_ast_match_source(options, cancel, result, error)`.
  `omp-ast` is built without the `wasm` feature, so linked grammars are
  available and other languages are reported in `missing_grammars`.

The host owns tool-level pagination/grouping/approval policy.

### PTY interactive engine (`omp_pty_*`)

`omp_pty*` is a host-independent PTY engine for interactive shells, full-screen
tools, named services, and embedded console panels. It is included in the
`shell` feature (`core-shell`/`full`), not in `core`/`core-ast`. The same C ABI
runs on Unix (PTY) and Windows (ConPTY).

```c
static void on_pty_event(const omp_pty_event *ev, void *userdata) {
    // Copy ev->data during the callback (raw bytes, borrowed), enqueue to the
    // host UI/event loop, and never block here.
    if (ev->kind == OMP_PTY_EVENT_EXIT) {
        // ev->settled, cancelled, timed_out, has_exit_code, exit_code, signal
    }
}

omp_pty *pty = omp_pty_new(&err);
omp_pty_start_options opts;
omp_pty_start_options_init(&opts);
opts.application = "/bin/bash"; // argv[0]
opts.args = bash_args;          // argv[1..]
opts.args_len = bash_args_len;
opts.cwd = session_cwd;          // NULL inherits host cwd
opts.cols = 120; opts.rows = 40; // 0,0 also defaults to 120x40
opts.callback = on_pty_event;
opts.userdata = host_context;
if (omp_pty_start(pty, &opts, cancel, &err) != OMP_OK) { /* spawn/setup error */ }
// ... later: omp_pty_write(pty, bytes, len, &err);
//            omp_pty_resize(pty, cols, rows, &err);
//            omp_pty_terminate(pty, &err); // TERM/HUP then KILL after ~1s
//            omp_pty_kill(pty, &err);     // immediate tree kill
//            omp_pty_free(pty);           // kills/reaps and waits for callbacks
```

Contract details:

- **Raw bytes**: `OUTPUT` callbacks receive the exact bytes read from the PTY
  master (no UTF-8 decode, newline normalization, ANSI stripping, or escape
  rewriting). Terminal line-discipline settings (for example `stty -opost` or
  application modes) belong to the child/host; the engine does not rewrite
  the bytes. Input is raw bytes as well.
- **Threading**: callbacks run on one engine worker thread per handle, serial
  and ordered `STARTED -> OUTPUT* -> EXIT`. They may fire before
  `omp_pty_start` returns. Copy `data` during the callback; enqueue to your UI
  loop and return promptly. Do not call `omp_pty_free` or a blocking
  `omp_pty_wait` from inside a callback. `write/resize/terminate/kill` and
  `get_exit` are thread-safe.
- **Start/argv/cwd/env**: `application` + `args` are passed directly to the OS
  executable; the engine applies no shell/rc/direnv/`$SHELL` policy. `argv[0]`
  is `application` (`args` are `argv[1..]`). `cwd == NULL` inherits the host
  process cwd; a non-directory `cwd` fails `omp_pty_start`. `env` entries
  override the inherited host environment; `env_len == 0` inherits it whole.
  Dimensions default to 120x40 and clamp to 20..400 columns by 5..200 rows.
- **Lifecycle/errors**: one handle runs one child; a second successful start
  on the same handle is rejected. Spawn/setup failures return
  `OMP_ERR_IO` (or `OMP_ERR_INVALID_ARGUMENT`/`OMP_ERR_CANCELLED`) with
  `omp_error`; a non-zero child exit is reported through `EXIT`/`wait`, not as
  a start error. `omp_pty_get_exit` is non-blocking: unfinished leaves the
  zeroed result (`settled == 0`) and returns `OMP_OK`; finished writes the same
  `EXIT` fields as the callback and `wait`. `omp_pty_wait` with `timeout_ms=0`
  waits forever; a wait timeout returns `OMP_ERR_TIMEOUT` without killing the
  child. An aborted wait triggers termination and returns `OMP_ERR_CANCELLED`;
  the eventual `EXIT` reports `cancelled == 1`.
- **Termination/cancellation**: `omp_pty_start` accepts an `omp_cancel*` (the
  cancel state is retained for the run); aborting it terminates the tree and
  marks `cancelled`. `timeout_ms > 0` on start is a run deadline measured from
  spawn; expiry terminates the tree and marks `timed_out` (`cancelled=0`).
  `omp_pty_terminate` sends TERM + HUP (Unix) then escalates to KILL after
  about 1s; Windows has no polite terminal signal, so it terminates the tree
  immediately. `omp_pty_kill` kills the tree immediately. All are idempotent;
  the first termination cause wins. Exit status is exposed as
  `has_exit_code`/`exit_code` or `signal` on Unix; Windows reports the process
  exit code and `signal=0`.
- **Cleanup/ownership**: `omp_pty_free` on a running handle kills/reaps the
  process tree (Unix pinned descendants/group; Windows Job Object with
  kill-on-close plus proctree fallback), waits for active callbacks to return,
  and guarantees no callback runs after it returns. It blocks while a callback
  is running; never call it from a callback and never use the handle after
  free. `omp_pty_pid` returns `<= 0` once the root child has exited or is not
  running; `omp_pty_is_running` is `1` while the root child runs.
- **Input-wait hint**: `omp_pty_awaits_input` is tri-state (`1` waiting, `0`
  not waiting, `-1` unknown). It is heuristic: Linux checks terminal echo-off
  and `/proc` foreground syscall state; macOS only detects echo-off and
  returns unknown for echoing prompts; Windows always returns `-1`. Treat it
  as an optional UI hint, not a service-ready probe.
- **Platform coverage**: macOS arm64, Linux x86_64 (Unix PTY; session leader +
  controlling tty; `setsid`/`TIOCSCTTY`), Windows x86_64 (ConPTY, cursor
  handshake, UTF-16 argv/env, Job Object). The engine owns PTY creation and
  does not install process-global signal handlers or reap unrelated children.
  The engine is the single PTY implementation for all hosts linked to
  `omp-ffi`; hosts only implement terminal rendering/input encoding/event-loop
  delivery (and should share one such adapter in `dspo/thinking`).

### `bash` and the `wait` shell-job subset

Use a persistent shell for any workflow that may start background jobs:

1. `omp_shell_new` creates a session. Keep this handle alive for the whole
   session (or until every background job is settled and released).
2. `omp_shell_set_job_listener` registers one host callback. Events are
   **borrowed**; copy fields and enqueue to your event loop.
3. Run commands with `omp_shell_run` and `observe_jobs = 1`. The returned
   `omp_shell_result.jobs[]` contains `token`, `command`, `pid`/`number`,
   `parent`, `detached`, and `started_at_ms`.
4. Register tokens in the host job registry. Deliver `settled` (`kind == 1`)
   and `output` (`kind == 2`) events; call
   `omp_shell_watch_job_output(shell, token, 1)` for output watermarks.
5. On a host `wait` call use `omp_shell_job_wait` (blocking with timeout +
   cancel), `omp_shell_job_get_exit` (poll), and
   `omp_shell_job_read_output` (stream `0` is the job's own output). Release
   consumed jobs with `omp_shell_release_job`; cancel with
   `omp_shell_cancel_job`.

Additional engine APIs:

- `omp_shell_analyze_approval(command, dialect, &analysis, &err)` returns the
  parsed approval analysis (`valid`, control/comment flags, single command,
  and-chain, restriction segments). `omp_bash_approval_analysis_free` releases
  it. This is the Rust parser used by omp's Bash approval policy.
- `omp_shell_repair_heredoc_continuations(script, &fixed, &err)` returns an
  owned repaired script or NULL when no repair applies.
- `omp_shell_pids(shell, &pids, &err)` and
  `omp_shell_held_processes(shell, &held, &err)` expose live children/held
  external processes (with detached/job metadata).
- `omp_shell_run_options.commands` points to an `omp_shell_commands` table
  (`names`, `handler`, `userdata`): the callback runs on a blocking worker
  thread for one run and receives `omp_shell_command_request` (name, argv,
  cwd, optional stdin, job-spec pids); it fills borrowed response strings.
  Host commands are not accepted by `omp_shell_execute`.
- Pipe taps: create `omp_pipe_streams_new()`, assign it to
  `omp_shell_run_options.streams`, then after/while the run call
  `omp_pipe_streams_list`/`scan`, `omp_pipe_streams_read` (raw retained bytes)
  or `omp_pipe_streams_read_lines`; for tracked jobs use
  `omp_shell_job_streams(shell, token)` which returns a new `omp_pipe_streams`
  handle. Free handles with `omp_pipe_streams_free` and each result array with
  its matching `_free`.

`omp_shell_execute` is one-shot and cannot be used for `wait`. The host owns
the full wait semantics (global registry across shell/subagent/service/MCP
jobs, wait-any/all, idle windows, result text, agent-loop wakeups).

The default shell build includes `omp-builtins`'s full `utils` set, so Bash
commands resolve `rg`, `grep`, `fd`, `find`, `sed`, `awk`, `jq`, etc.
in-process before PATH.

## Not exported

`task`, `todo`, `ask`, `goal`, `retain`, `recall`, and `mcp` are agent/host
orchestration layers in the TypeScript coding-agent, not standalone Rust
crates. They belong in the C++ harness (or a separate future Rust crate).
Read/write advanced content handlers (URLs, archives, PDFs, SQLite, media),
LSP/ACP writethrough, EditStore serialization, persistent-shell stream split
and state export, host writable-root fences, and external-process sandboxing
are likewise TS/host responsibilities, not `omp-ffi` engine features.
