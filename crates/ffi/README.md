# omp-ffi

C ABI for oh-my-pi's file, search, hashline-edit, and shell tool backends.

- `omp-xfs` supplies pi's grep dialect, glob dialect, gitignore-aware walk, and
  search limits.
- `omp-vfs` supplies the host filesystem used by read/write and search.
- `omp-edit` supplies the complete hashline edit engine (parser, engine,
  snapshot store, tag recovery, clipboard/no-op guard).
- `omp-ast` supplies ast-grep structural search, in-memory match, and rewrite.
- `omp-shell` supplies the embedded Bash engine and its in-process builtins.

Exported tool families: `grep`, `glob`, `bash`, `read`, `write`, `hashline`
(only edit mode), `ast_grep`, `ast_edit`, plus the shell-job subset needed to
build a `wait` tool in a C++ host. There is no separate `ls` tool in oh-my-pi;
directory listing is part of `read` (and is exported by `omp_read_file`).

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

oh-my-pi's tools are written across two layers: TypeScript tool classes in
`packages/coding-agent/src/tools/` and Rust native engines behind the N-API
addon (`@oh-my-pi/pi-natives`). `omp-ffi` exports the Rust engine layer, not
the TypeScript tool layer.

The C++ host owns everything the TypeScript tool layer normally provides:

- tool schema, prompts, output text, grouping/pagination/truncation policy,
  approval and plan/sandbox policy;
- Read/Write features that live only in TS (URL/internal-URL reads, archive
  members, PDF/SQLite/media handlers, LSP/ACP writethrough);
- cross-call/cross-process session policy, including EditStore persistence
  (the store is process-local in oh-my-pi too), shell state export/restore,
  and split stdout/stderr for persistent shell runs (oh-my-pi's Bash tool
  exposes merged output);
- job/session orchestration such as wait across subagents/services/MCP,
  task, todo, ask, memory, GitHub/GitLab/MCP tools, and OS-level sandboxing
  for external processes.

`omp-ffi` deliberately does not add engine capabilities beyond what the Rust
crates already provide. Useful host-side mappings with the existing ABI:

- **Grep -> hashline store**: group grep results by matched file and call
  `omp_edit_store_record_snapshot_file(store, absolute_path, seen_lines,
  seen_len)` with the line numbers actually shown to the model. This matches
  oh-my-pi's TS grep behavior without changing `omp-xfs` (it re-reads the
  matched files).
- **AST cwd**: resolve the host's cwd to an absolute path before calling
  `omp_ast_grep` / `omp_ast_edit`; `omp_ast_match_source` works on memory
  source.
- **Persistent shell state**: keep the same `omp_shell*` handle for the
  session. Cross-process state restore is host policy; the ABI provides the
  engine, not a serialization format.
- **Background jobs**: the shell-job subset is exported; the host's global
  job manager composes it with its own non-shell jobs and implements `wait`.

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
