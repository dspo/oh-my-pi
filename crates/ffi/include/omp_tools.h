#ifndef OMP_TOOLS_H
#define OMP_TOOLS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OMP_TOOLS_ABI_VERSION "0.3.0"
#define OMP_TOOLS_UPSTREAM_VERSION "19.8.14"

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

/* Static null-terminated version strings, valid for the process lifetime. */
const char *omp_tools_abi_version(void);
const char *omp_tools_upstream_version(void);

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

/* ------------------------------------------------------------- file read/write */

typedef struct {
	const char *path;
	uint64_t offset;        /* byte offset into the file */
	uint8_t has_max_bytes;
	uint64_t max_bytes;
} omp_read_options;

typedef struct {
	uint8_t *data;
	size_t data_len;
	uint64_t file_size;
	uint8_t truncated;
	uint8_t is_binary;
} omp_read_result;

typedef struct {
	const char *path;
	const uint8_t *data;
	size_t data_len;
	uint8_t create_parents;
} omp_write_options;

void omp_read_options_init(omp_read_options *options);
void omp_read_result_free(omp_read_result *result);
int32_t omp_read_file(
	const omp_read_options *options,
	omp_read_result *result,
	omp_error *error);

void omp_write_options_init(omp_write_options *options);
int32_t omp_write_file(const omp_write_options *options, omp_error *error);

/* ------------------------------------------------------------------ edit */

typedef struct {
	char *text;
	char *diff;
	uint64_t files_changed;
	uint8_t changed;
} omp_edit_result;

void omp_edit_result_free(omp_edit_result *result);

/* mode: "replace" | "patch" | "apply_patch" | "hashline" | "sloppy".
 * replace/patch take JSON tool args; apply_patch/hashline/sloppy take their
 * raw wire payload. */
int32_t omp_edit_apply(
	const char *mode,
	const char *input,
	omp_edit_result *result,
	omp_error *error);

int32_t omp_edit_replace(
	const char *path,
	const char *old_text,
	const char *new_text,
	uint8_t replace_all,
	omp_edit_result *result,
	omp_error *error);

/* --------------------------------------------------------------- ast tools */

#define OMP_AST_STRICTNESS_CST 0
#define OMP_AST_STRICTNESS_SMART 1
#define OMP_AST_STRICTNESS_AST 2
#define OMP_AST_STRICTNESS_RELAXED 3
#define OMP_AST_STRICTNESS_SIGNATURE 4
#define OMP_AST_STRICTNESS_TEMPLATE 5

typedef struct {
	char *key;
	char *value;
} omp_ast_meta;

typedef struct {
	char *path;
	char *text;
	uint32_t byte_start;
	uint32_t byte_end;
	uint32_t start_line;
	uint32_t start_column;
	uint32_t end_line;
	uint32_t end_column;
	omp_ast_meta *meta;
	size_t meta_len;
} omp_ast_match;

typedef struct {
	const char *const *patterns;
	size_t patterns_len;
	const char *lang;
	const char *path;
	const char *glob;
	const char *selector;
	uint32_t strictness;
	uint32_t limit;
	uint32_t offset;
	uint8_t include_meta;
	uint32_t timeout_ms;
} omp_ast_grep_options;

typedef struct {
	omp_ast_match *matches;
	size_t matches_len;
	uint64_t total_matches;
	uint64_t files_with_matches;
	uint64_t files_searched;
	uint8_t limit_reached;
	char **parse_errors;
	size_t parse_errors_len;
	char **missing_grammars;
	size_t missing_grammars_len;
} omp_ast_grep_result;

void omp_ast_grep_options_init(omp_ast_grep_options *options);
void omp_ast_grep_result_free(omp_ast_grep_result *result);

int32_t omp_ast_grep(
	const omp_ast_grep_options *options,
	const omp_cancel *cancel,
	omp_ast_grep_result *result,
	omp_error *error);

typedef struct {
	const char *pattern;
	const char *replacement;
} omp_ast_rewrite;

typedef struct {
	const omp_ast_rewrite *rewrites;
	size_t rewrites_len;
	const char *lang;
	const char *path;
	const char *glob;
	const char *selector;
	uint32_t strictness;
	uint8_t dry_run;
	uint32_t max_replacements; /* 0 = unlimited */
	uint32_t max_files;        /* 0 = unlimited */
	uint8_t fail_on_parse_error;
	uint32_t timeout_ms;
} omp_ast_edit_options;

typedef struct {
	char *path;
	char *before;
	char *after;
	uint32_t byte_start;
	uint32_t byte_end;
	uint32_t deleted_length;
	uint32_t start_line;
	uint32_t start_column;
	uint32_t end_line;
	uint32_t end_column;
} omp_ast_replace_change;

typedef struct {
	char *path;
	uint64_t count;
} omp_ast_file_change;

typedef struct {
	omp_ast_replace_change *changes;
	size_t changes_len;
	omp_ast_file_change *file_changes;
	size_t file_changes_len;
	uint64_t total_replacements;
	uint64_t files_touched;
	uint64_t files_searched;
	uint8_t applied;
	uint8_t limit_reached;
	char **parse_errors;
	size_t parse_errors_len;
	char **missing_grammars;
	size_t missing_grammars_len;
} omp_ast_edit_result;

void omp_ast_edit_options_init(omp_ast_edit_options *options);
void omp_ast_edit_result_free(omp_ast_edit_result *result);

int32_t omp_ast_edit(
	const omp_ast_edit_options *options,
	const omp_cancel *cancel,
	omp_ast_edit_result *result,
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
	uint8_t observe_jobs; /* capture background jobs in omp_shell_result.jobs */
	uint32_t job_limit;   /* 0 = unlimited */
} omp_shell_run_options;

typedef struct {
	uint64_t token;
	uint8_t has_parent;
	uint64_t parent;
	char *command;
	uint8_t has_pid;
	uint32_t pid;
	uint8_t has_number;
	uint32_t number;
	uint8_t detached;
	int64_t started_at_ms;
} omp_shell_job_info;

typedef struct {
	uint8_t settled;
	/* 1 exited, 2 signaled, 3 cancelled, 4 lost; 0 when not settled. */
	uint8_t kind;
	uint8_t has_status;
	int32_t status;
	char *signal;
	int64_t ended_at_ms;
} omp_shell_job_exit;

typedef struct {
	uint64_t token;
	/* 1 settled, 2 output watermark changed. */
	uint32_t kind;
	omp_shell_job_exit exit;
	omp_shell_job_info *children;
	size_t children_len;
	uint32_t stream;
	uint64_t lines;
	int64_t modified_ms;
} omp_shell_job_event;

typedef struct {
	uint8_t found;
	uint32_t id;
	uint64_t from;
	char **lines;
	size_t lines_len;
	uint64_t *clipped;
	size_t clipped_len;
	uint64_t first_kept_line;
	uint64_t total;
	uint8_t partial;
	uint8_t open;
	uint8_t binary;
} omp_shell_job_lines;

typedef void (*omp_job_event_callback)(const omp_shell_job_event *event, void *userdata);

typedef struct {
	uint8_t has_exit_code;
	int32_t exit_code;
	uint8_t cancelled;
	uint8_t timed_out;
	uint8_t exited;
	uint8_t moved_cwd;
	uint8_t errexit;
	char *working_dir;
	omp_shell_job_info *jobs;
	size_t jobs_len;
} omp_shell_result;

void omp_shell_options_init(omp_shell_options *options);
void omp_shell_run_options_init(omp_shell_run_options *options);
void omp_shell_result_free(omp_shell_result *result);
void omp_shell_job_exit_free(omp_shell_job_exit *result);
void omp_shell_job_lines_free(omp_shell_job_lines *result);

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

/* Background-job observation/control. Requires a persistent omp_shell from
 * omp_shell_new/fork and observe_jobs=1 on the run that started the job.
 * Event pointers are borrowed for the callback duration only; copy what you
 * keep. Callbacks normally run on an engine thread, so enqueue to the host
 * event loop instead of blocking inside the callback. */

void omp_shell_set_job_listener(
	omp_shell *shell,
	omp_job_event_callback callback,
	void *userdata);
void omp_shell_watch_job_output(omp_shell *shell, uint64_t token, uint8_t on);
uint8_t omp_shell_cancel_job(omp_shell *shell, uint64_t token);
void omp_shell_release_job(omp_shell *shell, uint64_t token);
uint32_t omp_shell_live_background_job_count(const omp_shell *shell);

int32_t omp_shell_job_get_exit(
	omp_shell *shell,
	uint64_t token,
	omp_shell_job_exit *result,
	omp_error *error);

/* Blocks until the job settles, timeout_ms elapses (0 = no timeout), or
 * cancel aborts. Returns OMP_ERR_TIMEOUT / OMP_ERR_CANCELLED respectively. */
int32_t omp_shell_job_wait(
	omp_shell *shell,
	uint64_t token,
	uint32_t timeout_ms,
	const omp_cancel *cancel,
	omp_shell_job_exit *result,
	omp_error *error);

/* Complete lines from a job stream (stream_id=0 is the job's own output).
 * from_line is 1-based; newest=1 selects the last max_lines. */
int32_t omp_shell_job_read_output(
	omp_shell *shell,
	uint64_t token,
	uint32_t stream_id,
	uint64_t from_line,
	uint32_t max_lines,
	uint8_t newest,
	uint32_t max_line_bytes,
	omp_shell_job_lines *result,
	omp_error *error);

#ifdef __cplusplus
}
#endif

#endif /* OMP_TOOLS_H */
