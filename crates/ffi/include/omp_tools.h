#ifndef OMP_TOOLS_H
#define OMP_TOOLS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OMP_OK 0
#define OMP_ERR_INVALID_ARGUMENT 1
#define OMP_ERR_CANCELLED 2
#define OMP_ERR_TIMEOUT 3
#define OMP_ERR_PATTERN 4
#define OMP_ERR_IO 5
#define OMP_ERR_SHELL 6
#define OMP_ERR_PANIC 7
#define OMP_ERR_OTHER 100

#define OMP_GREP_MODE_CONTENT 0
#define OMP_GREP_MODE_COUNT 1
#define OMP_GREP_MODE_FILES_WITH_MATCHES 2

#define OMP_FILE_TYPE_ANY 0
#define OMP_FILE_TYPE_FILE 1
#define OMP_FILE_TYPE_DIR 2
#define OMP_FILE_TYPE_SYMLINK 3

/* All returned strings are UTF-8 and owned by the caller's result/error
 * structure; release them with the matching *_free function. */

typedef struct {
	int32_t code;
	char *message;
} omp_error;

typedef struct {
	const char *key;
	const char *value;
} omp_env_var;

/* ---------------------------------------------------------------- common */

typedef struct omp_cancel omp_cancel;

omp_cancel *omp_cancel_new(void);
void omp_cancel_abort(omp_cancel *cancel);
int32_t omp_cancel_is_aborted(const omp_cancel *cancel);
void omp_cancel_free(omp_cancel *cancel);

void omp_error_free(omp_error *error);

/* ------------------------------------------------------------------ grep */

typedef struct omp_grep_engine omp_grep_engine;

omp_grep_engine *omp_grep_engine_new(
	const char *pattern,
	uint8_t ignore_case,
	uint8_t multiline,
	omp_error *error);
void omp_grep_engine_free(omp_grep_engine *engine);

/* Borrowed pointer valid until the engine is freed; NULL when the pattern
 * compiled normally. */
const char *omp_grep_engine_literal_fallback(const omp_grep_engine *engine);

typedef struct {
	uint64_t line_number;
	char *line;
} omp_context_line;

typedef struct {
	char *path;
	uint64_t line_number;
	char *line;
	omp_context_line *context_before;
	size_t context_before_len;
	omp_context_line *context_after;
	size_t context_after_len;
	uint8_t truncated;
	uint8_t has_column;
	uint32_t column;
	uint8_t has_match_count;
	uint64_t match_count;
} omp_grep_match;

typedef struct {
	uint32_t mode;
	uint32_t before;
	uint32_t after;
	uint8_t has_max_columns;
	uint32_t max_columns;
	uint64_t offset;
	uint8_t has_max_count;
	uint64_t max_count;
} omp_search_options;

typedef struct {
	omp_grep_match *matches;
	size_t matches_len;
	uint64_t match_count;
	uint8_t limit_reached;
} omp_search_result;

void omp_search_options_init(omp_search_options *options);
void omp_search_result_free(omp_search_result *result);

int32_t omp_grep_buffer(
	const omp_grep_engine *engine,
	const uint8_t *content,
	size_t content_len,
	const omp_search_options *options,
	omp_search_result *result,
	omp_error *error);

typedef struct {
	const char *path;
	const char *glob;
	const char *const *exclude;
	size_t exclude_len;
	uint8_t recursive;
	const char *type;
	uint32_t mode;
	uint8_t hidden;
	uint8_t gitignore;
	uint8_t follow_links;
	uint32_t before;
	uint32_t after;
	uint8_t has_max_columns;
	uint32_t max_columns;
	uint64_t offset;
	uint8_t has_max_count;
	uint64_t max_count;
	uint8_t has_max_count_per_file;
	uint64_t max_count_per_file;
	uint32_t timeout_ms; /* 0 = no timeout */
} omp_grep_options;

typedef struct {
	omp_grep_match *matches;
	size_t matches_len;
	uint64_t total_matches;
	uint64_t files_with_matches;
	uint64_t files_searched;
	uint8_t limit_reached;
	uint64_t skipped_oversized;
	char **binary_matches;
	size_t binary_matches_len;
	char *literal_fallback;
} omp_grep_result;

void omp_grep_options_init(omp_grep_options *options);
void omp_grep_result_free(omp_grep_result *result);

int32_t omp_grep_path(
	const omp_grep_engine *engine,
	const omp_grep_options *options,
	const omp_cancel *cancel,
	omp_grep_result *result,
	omp_error *error);

/* ------------------------------------------------------------------ glob */

typedef struct {
	const char *pattern;
	const char *path;
	uint32_t file_type;
	uint8_t recursive;
	uint8_t follow_links;
	uint8_t hidden;
	uint8_t gitignore;
	uint8_t cache;
	uint8_t sort_by_mtime;
	int32_t include_node_modules; /* -1 auto, 0 off, 1 on */
	uint8_t has_max_results;
	uint64_t max_results;
	const char *const *exclude;
	size_t exclude_len;
	uint32_t timeout_ms; /* 0 = no timeout */
} omp_glob_options;

typedef struct {
	char *path;
	uint32_t file_type;
	uint8_t has_mtime;
	int64_t mtime_ns;
	uint8_t has_size;
	uint64_t size;
} omp_glob_match;

typedef struct {
	omp_glob_match *matches;
	size_t matches_len;
	uint64_t total_matches;
} omp_glob_result;

void omp_glob_options_init(omp_glob_options *options);
void omp_glob_result_free(omp_glob_result *result);

int32_t omp_glob(
	const omp_glob_options *options,
	const omp_cancel *cancel,
	omp_glob_result *result,
	omp_error *error);

/* ----------------------------------------------------------------- shell */

typedef struct omp_shell omp_shell;

typedef void (*omp_chunk_callback)(const char *data, size_t len, void *userdata);

typedef struct {
	const omp_env_var *session_env;
	size_t session_env_len;
	const char *snapshot_path;
} omp_shell_options;

typedef struct {
	const char *command;
	const char *cwd;
	const omp_env_var *env;
	size_t env_len;
	uint32_t timeout_ms; /* 0 = no timeout */
} omp_shell_run_options;

typedef struct {
	uint8_t has_exit_code;
	int32_t exit_code;
	uint8_t cancelled;
	uint8_t timed_out;
	uint8_t exited;
	uint8_t moved_cwd;
	uint8_t errexit;
	char *working_dir;
} omp_shell_result;

void omp_shell_options_init(omp_shell_options *options);
void omp_shell_run_options_init(omp_shell_run_options *options);
void omp_shell_result_free(omp_shell_result *result);

omp_shell *omp_shell_new(const omp_shell_options *options, omp_error *error);
void omp_shell_free(omp_shell *shell);
omp_shell *omp_shell_fork(const omp_shell *shell);
uint8_t omp_shell_adopt(omp_shell *shell, const omp_shell *fork);

int32_t omp_shell_run(
	omp_shell *shell,
	const omp_shell_run_options *options,
	omp_chunk_callback on_chunk,
	void *userdata,
	const omp_cancel *cancel,
	omp_shell_result *result,
	omp_error *error);

int32_t omp_shell_execute(
	const omp_shell_options *shell_options,
	const omp_shell_run_options *run_options,
	omp_chunk_callback on_chunk,
	void *userdata,
	const omp_cancel *cancel,
	omp_shell_result *result,
	omp_error *error);

int32_t omp_shell_abort(omp_shell *shell, omp_error *error);

#ifdef __cplusplus
}
#endif

#endif /* OMP_TOOLS_H */
