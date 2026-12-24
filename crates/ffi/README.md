# omp-ffi

C ABI for oh-my-pi's `Grep`, `Glob`, and `Bash` tool backends.

- `omp-xfs` supplies pi's grep dialect, glob dialect, gitignore-aware walk, and
  search limits.
- `omp-shell` supplies the embedded Bash engine and its in-process builtins.
- `omp-vfs` supplies the host filesystem used by both.

The crate builds a static library (`libomp_tools.a` on Unix, `omp_tools.lib`
on Windows) and exports the declarations in `include/omp_tools.h`.

## Build

```sh
cargo build --release -p omp-ffi
```

Consumers link against the static library and include `omp_tools.h`. The
release archive contains:

```text
include/omp_tools.h
lib/libomp_tools.a
lib/cmake/omp_tools/omp_toolsConfig.cmake
share/licenses/...
```

With CMake:

```cmake
find_package(omp_tools CONFIG REQUIRED)
target_link_libraries(my_harness PRIVATE omp_tools::omp_tools)
```

## Lifetime rules

- Every `*_free` function releases the allocation named by its parameter and
  resets the structure, so calling it twice is safe.
- `omp_grep_engine_literal_fallback` returns a borrowed pointer valid until the
  engine is freed.
- Callbacks run synchronously on the calling thread. `data` is only valid for
  the duration of the callback.
- A non-null `omp_cancel*` may be aborted from another thread while an
  operation is running.

## CI

`.github/workflows/ffi-release.yml` builds the static library on Linux, macOS,
and Windows and attaches archives to GitHub Releases tagged `ffi-v*`. Manual
runs with `workflow_dispatch` build and upload workflow artifacts without
creating a release.
