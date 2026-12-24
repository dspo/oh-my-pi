# omp-ffi

C ABI for oh-my-pi's file, search, edit, and shell tool backends.

- `omp-xfs` supplies pi's grep dialect, glob dialect, gitignore-aware walk, and
  search limits.
- `omp-vfs` supplies the host filesystem used by read/write and both searches.
- `omp-edit` supplies the edit engine (`replace`/`patch`/`apply_patch`/
  `hashline`/`sloppy`).
- `omp-ast` supplies ast-grep structural search and rewrite.
- `omp-shell` supplies the embedded Bash engine and its in-process builtins.

Exported tool families: `grep`, `glob`, `bash`, `read`, `write`, `edit`,
`ast_grep`, `ast_edit`, plus the shell-job subset needed to build a `wait`
tool in a C++ host.

## Build and package layout

```sh
cargo build --release -p omp-ffi
```

The crate builds a static library (`libomp_tools.a` on Unix, `omp_tools.lib`
on Windows) with the header in `include/omp_tools.h`. Release archives contain:

```text
omp-tools-v<abi>-omp<upstream>/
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

- All strings are UTF-8; paths are host paths or `scheme://` URLs where the
  underlying crate accepts them.
- Functions taking `omp_error*` clear it on entry. A non-zero return carries a
  code (`OMP_ERR_*`) and, when an error pointer is supplied, an owned
  `message` released with `omp_error_free()`.
- Every result has a matching `*_free()` function. Free functions are safe to
  call on a zeroed structure and reset it afterwards.
- `omp_cancel*` is thread-safe. Pass one to long-running operations and abort
  it from the host to stop them; `timeout_ms == 0` means no timeout for every
  option struct that has the field.
- Callbacks are synchronous and receive borrowed pointers valid only for the
  call. Do not block in a callback: enqueue work to the host event loop.
- `extern "C"` entry points catch Rust panics at the ABI boundary; C++ code
  must not let exceptions unwind through callbacks.

## Binary size optimization (static linking)

`libomp_tools.a` is an archive containing all tool backends; the compressed
release archive (~30 MB) is not the size a host executable gains. What the host
gains depends on which objects/sections its linker pulls in and whether it
strips dead code.

Measured on a local macOS arm64 release build (`target/release/libomp_tools.a`
~82 MB raw; workspace profile uses `lto = "fat"`, `codegen-units = 1`):

| Host uses | Link mode | Final executable |
|---|---|---:|
| only `omp_tools_abi_version()` | plain link | ~63 MB |
| only `omp_tools_abi_version()` | `-Wl,-dead_strip` | ~17 KB |
| grep buffer search only | `-Wl,-dead_strip` | ~44 MB (39 MB stripped) |
| `omp_shell_new` + `omp_shell_run` | `-Wl,-dead_strip` | ~60 MB (51 MB stripped) |

Without dead-code elimination, linking any single symbol can pull the large
fat-LTO object (about 66 MB) into the host; always enable the platform linker
flags below in release builds, and strip the final executable.

### 1. Host linker flags (highest priority)

Add dead-code elimination and section GC to the imported target or host link
flags:

```cmake
if(APPLE)
  set(_OMP_TOOLS_LINK_OPTIONS "-Wl,-dead_strip")
elseif(MSVC)
  set(_OMP_TOOLS_LINK_OPTIONS "/OPT:REF" "/OPT:ICF")
else()
  set(_OMP_TOOLS_LINK_OPTIONS "-Wl,--gc-sections")
endif()

target_link_options(my_harness PRIVATE ${_OMP_TOOLS_LINK_OPTIONS})
# or set them on the imported target via INTERFACE_LINK_OPTIONS
```

Also:

- strip release executables (`-s` / `strip` on Unix, `/DEBUG:NONE` on MSVC);
- compile host translation units with `-ffunction-sections -fdata-sections`
  when the host itself has unused code;
- do not link with `--whole-archive` / `/WHOLEARCHIVE`.

### 2. Split static libraries or use Cargo features

The monolithic `omp-ffi` crate pulls `omp-xfs`, `omp-vfs`, `omp-edit`,
`omp-ast` (tree-sitter grammars), and `omp-shell`/`omp-builtins` into one
archive. Prefer splitting static libraries or gating dependencies with Cargo
features so a host links only the tools it uses:

```toml
[features]
default = ["grep", "glob", "read", "write", "edit"]
grep = ["dep:omp-xfs"]
glob = ["dep:omp-xfs"]
read = ["dep:omp-vfs"]
write = ["dep:omp-vfs"]
edit = ["dep:omp-edit"]
ast = ["dep:omp-ast"]
shell = ["dep:omp-shell"]
```

Suggested release artifacts:

```text
libomp_tools_core.a     grep / glob / read / write / edit
libomp_tools_ast.a      ast_grep / ast_edit
libomp_tools_shell.a    bash + background-job wait subset
```

Keep a full all-tools archive as an opt-in convenience if needed. A host that
only uses Grep should not link the shell/builtins or tree-sitter grammars.

### 3. Trim `omp-builtins` feature set for the Bash backend

`omp-shell` currently depends on `omp-builtins` with its default `utils`
feature, which includes coreutils ports, `rg`, `fd`, `grep`, `find`, `sed`,
`awk`, `jq`/jaq, tar, rsync, perl, and more. For a fork build that only needs a
smaller Bash command surface, change the dependency to
`default-features = false` and enable only the required `util.*` features
(for example cat/echo/grep/rg/fd/find/sed/awk/jq and the ones your tool
advertises). This removes large interpreters and archive/codec code that is
never called.

### 4. Dedicated FFI release profile

The workspace `release` profile uses `lto = "fat"` and `codegen-units = 1`,
which is optimized for one final application rather than a distributable
static library. Consider a dedicated profile for the FFI archive:

```toml
[profile.ffi-release]
inherits = "release"
opt-level = "s"       # test "s" / "z" against "3" for your workload
lto = "thin"          # finer object granularity than fat LTO
codegen-units = 16
strip = "symbols"
panic = "unwind"      # keep: FFI catch_unwind turns panics into omp_error
```

Build with `cargo build --profile ffi-release -p omp-ffi`. Measure
`opt-level = 3` / `"s"` / `"z"` and `lto = "fat"` / `"thin"` / `false` before
choosing; tool calls are mostly I/O and regex work, so code-size optimization
usually has little runtime cost. Do **not** use `panic = "abort"`: it would
abort the host instead of returning `OMP_ERR_PANIC` through the C ABI.

### 5. Track size in CI

For each platform, record and compare:

- static archive size;
- a minimal host linked against the archive with the platform dead-strip flag;
- a grep-only host and a shell-only host size;
- stripped final executable size.

Use `size`, `nm -S --size-sort`, or `llvm-size` to identify unexpected objects
that survive dead-code elimination. Improvements should be validated against
an actual host link, not just the compressed `.tar.gz` size.

## Host wiring per tool

The C++ harness owns the model-facing tool loop, approvals, truncation/display
formatting, and session state. `omp-ffi` owns the native work and returns
structured data.

### `read` / `write`

1. `omp_read_options_init`; set `path` and optional `offset`/`has_max_bytes`.
2. Call `omp_read_file(&opts, &result, &err)`.
3. Use `data`/`data_len`; check `file_size`, `truncated`, and `is_binary` for
   display policy. Free with `omp_read_result_free`.
4. `omp_write_options_init`; set `path`, `data`, `data_len`, `create_parents`.
   Call `omp_write_file(&opts, &err)`.

The host still decides file-size caps, line selectors, and how to render text
or attach binary content.

### `edit`

- `omp_edit_replace(path, old_text, new_text, replace_all, &result, &err)` is
  the common `old_string`/`new_string` path.
- `omp_edit_apply(mode, input, &result, &err)` accepts all engine modes:
  `replace` and `patch` take JSON tool arguments; `apply_patch`, `hashline`,
  and `sloppy` take their raw wire payload.
- `result.changed`/`files_changed` report the outcome; `result.text` is the
  model-facing summary and `result.diff` is the diff preview. Free with
  `omp_edit_result_free`.

### `grep` / `ast_grep`

1. Create an engine once with `omp_grep_engine_new(pattern, ignore_case,
   multiline, &err)` and reuse it for multiple searches.
2. Fill `omp_grep_options` (`omp_grep_options_init` sets recursive, hidden, and
   gitignore defaults) and call `omp_grep_path`. For in-memory buffers use
   `omp_grep_options`-free `omp_search_options_init` + `omp_grep_buffer`.
3. `omp_grep_result` carries flat matches with context, counts, limit state,
   oversized/binary notes, and `literal_fallback`.
4. For structural search fill `omp_ast_grep_options` and call `omp_ast_grep`.
   `omp_ast_edit_options` + `omp_ast_edit` preview (`dry_run=1`, default) or
   write (`dry_run=0`) AST rewrites.

The host owns pagination policy (`skip`), per-file caps, grouping, and output
formatting (the native result is flat).

### `glob`

`omp_glob_options_init` sets recursive/gitignore defaults. Call `omp_glob`;
results are sorted according to the options (`sort_by_mtime` or path order).
Use `exclude`, `file_type`, `hidden`, `cache`, and `max_results` as the host's
search policy requires.

### `bash` and the `wait` shell-job subset

Use a persistent shell for any workflow that may start background jobs:

1. `omp_shell_new` creates a session. Keep this handle alive for the whole
   session (or until every background job is settled and released).
2. `omp_shell_set_job_listener` registers one host callback. Events are
   **borrowed**; copy `token`, `kind`, exit state, and child job info into the
   host job registry before returning. Forward the event to your event loop
   rather than doing slow work inside it.
3. Run commands with `omp_shell_run`. Set `observe_jobs = 1` on the options
   object to capture background jobs started by that run. The returned
   `omp_shell_result.jobs[]` contains `token`, `command`, `pid`/`number` when
   known, `parent`, `detached`, and `started_at_ms`.
4. Register each job token in the host's job registry. A typical host record
   stores: host job id, tool/session id, shell handle, `token`, command,
   state (`running`/`settled`/`cancelled`), exit status, output cursor, and
   timestamps.
5. Deliver events:
   - `kind == 1` (`settled`): job finished; `exit.kind` is 1 exited / 2
     signaled / 3 cancelled / 4 lost, with `status`/`signal` and
     `children` still live.
   - `kind == 2` (`output`): stream watermark moved; update output tails or
     wake the host wait loop.
   Call `omp_shell_watch_job_output(shell, token, 1)` only for jobs whose
   output progress you want as events.
6. On a host `wait` call:
   - If you want a blocking wait for one job, call
     `omp_shell_job_wait(shell, token, timeout_ms, cancel, &exit, &err)`.
     It returns `OMP_ERR_TIMEOUT` or `OMP_ERR_CANCELLED` when the wait ends
     without settlement; otherwise `exit.settled == 1`.
   - For a non-blocking poll, call `omp_shell_job_get_exit`; `settled == 0`
     means the job is still live (or unknown to this shell).
   - Read output with `omp_shell_job_read_output(shell, token,
     stream_id=0, from_line=1, max_lines, newest=0, max_line_bytes, &lines,
     &err)`. `stream_id=0` is the job's own captured output; `newest=1`
     selects the last `max_lines`. Free with `omp_shell_job_lines_free`.
7. Candidate control:
   - `omp_shell_cancel_job(shell, token)` sends TERM then KILL to the whole
     job tree.
   - `omp_shell_release_job(shell, token)` frees the tombstone/streams after
     the host has consumed the result; call it only when done with the job.
   - `omp_shell_live_background_job_count(shell)` tells the host whether the
     shell still owns live background work and must be retained.
8. `omp_shell_execute` is one-shot and cannot be used for `wait`; it does not
   return a persistent shell handle. `omp_shell_fork` creates a new shell
   with its own job listener/state; re-register the listener if needed.

Minimal host wait flow (illustrative C++):

```cpp
struct HostJob {
  uint64_t host_id;
  omp_shell* shell;
  uint64_t token;
  std::string command;
  enum State { Running, Settled, Cancelled } state = Running;
  bool has_exit = false;
  int exit_status = 0;
  uint64_t output_line = 1;
};

// Event callback: copy and enqueue; do not block on the engine thread.
void on_job_event(const omp_shell_job_event* ev, void* user) {
  auto* host = static_cast<HostContext*>(user);
  HostJobEvent copy{};
  copy.token = ev->token;
  copy.kind = ev->kind;
  copy.settled = ev->exit.settled;
  copy.exit_kind = ev->exit.kind;
  copy.status = ev->exit.status;
  host->queue.push(copy);
}

// After omp_shell_run with observe_jobs = 1:
for (size_t i = 0; i < result.jobs_len; ++i) {
  const auto& job = result.jobs[i];
  host.register_shell_job(shell, job.token, job.command);
}
omp_shell_result_free(&result);

// In the host wait tool, for each shell-backed HostJob:
omp_shell_job_exit ex{};
omp_error err{};
int rc = omp_shell_job_wait(shell, token, remaining_ms, cancel, &ex, &err);
if (rc == 0 && ex.settled) {
  job.state = (ex.kind == 3) ? HostJob::Cancelled : HostJob::Settled;
  job.has_exit = true;
  job.exit_status = ex.status;
  omp_shell_job_lines lines{};
  if (omp_shell_job_read_output(shell, token, 0, job.output_line, 100,
                                0, 8192, &lines, &err) == 0) {
    // append lines.lines[] to the host transcript / tool result
    job.output_line = lines.total + 1;
    omp_shell_job_lines_free(&lines);
  }
  omp_shell_release_job(shell, token);
  omp_shell_job_exit_free(&ex);
} else {
  host.report_error_or_timeout(rc, &err);
}
```

The host owns the rest of the `wait` tool semantics: its global registry also
holds non-shell jobs (future subagents/services/MCP tasks), it chooses
wait-any/wait-all/idle windows, coalesces settle events, returns model-facing
text, wakes the agent loop, and cancels propagation on abort. The FFI only
makes shell jobs observable, waitable, cancellable, readable, and releasable.

## Not exported

`task`, `todo`, `ask`, `goal`, `retain`, `recall`, and `mcp` are agent/host
orchestration layers in the TypeScript coding-agent, not standalone Rust
crates. They belong in the C++ harness (or in a separate future Rust crate),
not in this ABI. `wait` is intentionally split: this crate exports the shell
job subset; the harness composes it with the rest of its job manager.
