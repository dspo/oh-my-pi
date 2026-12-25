#ifndef OMP_TOOLS_H
#define OMP_TOOLS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OMP_TOOLS_ABI_VERSION "0.6.0"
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
typedef struct omp_edit_store omp_edit_store;

typedef struct {
	char **items;
	size_t len;
} omp_string_list;

typedef struct {
	uint32_t *items;
	size_t len;
	uint8_t found;
} omp_u32_list;

omp_cancel *omp_cancel_new(void);
void omp_cancel_abort(omp_cancel *cancel);
int32_t omp_cancel_is_aborted(const omp_cancel *cancel);
void omp_cancel_free(omp_cancel *cancel);

void omp_error_free(omp_error *error);
void omp_string_free(char *value);
void omp_string_list_free(omp_string_list *list);
void omp_u32_list_free(omp_u32_list *list);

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
	const char *path; /* path plus optional :selector (:raw, :N, :N-M, :N+K, :-N, raw:N-M) */
	const char *cwd;
	omp_edit_store *store; /* optional: records snapshot + seen lines for hashline */
	uint64_t max_lines;    /* 0 -> default 3000 */
	uint64_t max_bytes;    /* 0 -> default 51200 */
	uint8_t hashline;      /* default 1: emit [path#TAG] + N:line rows */
	uint8_t line_numbers;  /* when hashline=0, prefix N:line numbers */
	const char *display_path;
} omp_read_options;

typedef struct {
	char *text;
	char *resolved_path;
	char *display_path;
	char *tag; /* 4-hex snapshot tag or NULL */
	uint8_t is_directory;
	uint8_t truncated;
	uint8_t truncated_by; /* 0 none, 1 line limit, 2 byte limit */
	uint64_t total_lines;
	uint64_t returned_lines;
	uint64_t total_bytes;
} omp_read_result;

typedef struct {
	const char *path;
	const uint8_t *data;
	size_t data_len;
	const char *cwd;
	omp_edit_store *store; /* optional: records written snapshot and returns tag */
	uint8_t create_parents;          /* default 1 */
	uint8_t strip_hashline_prefixes; /* default 1 */
} omp_write_options;

typedef struct {
	uint64_t bytes_written;
	uint8_t created;
	uint8_t stripped_prefixes;
	char *tag;
	char *resolved_path;
} omp_write_result;

void omp_read_options_init(omp_read_options *options);
void omp_read_result_free(omp_read_result *result);
int32_t omp_read_file(
	const omp_read_options *options,
	omp_read_result *result,
	omp_error *error);

void omp_write_options_init(omp_write_options *options);
void omp_write_result_free(omp_write_result *result);
int32_t omp_write_file(
	const omp_write_options *options,
	omp_write_result *result,
	omp_error *error);

/* --------------------------------------------------------------- hashline */

omp_edit_store *omp_edit_store_new(void);
omp_edit_store *omp_edit_store_new_with_limits(
	size_t max_paths,
	size_t max_versions,
	size_t max_total_bytes);
void omp_edit_store_free(omp_edit_store *store);

char *omp_edit_store_record_snapshot(
	omp_edit_store *store,
	const char *absolute_path,
	const char *text,
	const uint32_t *seen_lines,
	size_t seen_lines_len);
char *omp_edit_store_record_snapshot_file(
	omp_edit_store *store,
	const char *absolute_path,
	const uint32_t *seen_lines,
	size_t seen_lines_len);
void omp_edit_store_record_seen_lines(
	omp_edit_store *store,
	const char *absolute_path,
	const char *tag,
	const uint32_t *lines,
	size_t lines_len);
void omp_edit_store_record_seen_lines_from_body(
	omp_edit_store *store,
	const char *absolute_path,
	const char *tag,
	const char *body);
char *omp_edit_store_head_text(omp_edit_store *store, const char *absolute_path);
char *omp_edit_store_head_hash(omp_edit_store *store, const char *absolute_path);
char *omp_edit_store_by_hash_text(
	omp_edit_store *store,
	const char *absolute_path,
	const char *hash);
int32_t omp_edit_store_seen_lines(
	omp_edit_store *store,
	const char *absolute_path,
	const char *hash,
	omp_u32_list *result,
	omp_error *error);
void omp_edit_store_invalidate(omp_edit_store *store, const char *absolute_path);
void omp_edit_store_relocate(omp_edit_store *store, const char *from, const char *to);
void omp_edit_store_clear(omp_edit_store *store);
void omp_edit_store_close(omp_edit_store *store);

char *omp_hashline_file_hash(const char *text);
char *omp_hashline_format_header(const char *path, const char *tag);
char *omp_hashline_format_numbered_lines(const char *text, uint32_t start_line);
char *omp_hashline_strip_one_prefix(const char *line);
int32_t omp_hashline_strip_prefixes(
	const char *const *lines,
	size_t lines_len,
	omp_string_list *result,
	omp_error *error);
int32_t omp_hashline_strip_new_line_prefixes(
	const char *const *lines,
	size_t lines_len,
	omp_string_list *result,
	omp_error *error);
int32_t omp_hashline_split_addressable_lines(
	const char *text,
	omp_string_list *result,
	omp_error *error);
uint8_t omp_hashline_is_read_truncation_notice(const char *line);

typedef struct {
	char *label;
	uint64_t count;
} omp_hashline_op_count;

typedef struct {
	omp_hashline_op_count *items;
	size_t len;
} omp_hashline_op_count_list;

int32_t omp_hashline_count_ops(
	const char *input,
	omp_hashline_op_count_list *result,
	omp_error *error);
void omp_hashline_op_count_list_free(omp_hashline_op_count_list *list);

typedef struct {
	const char *cwd;
	const char *home_dir;
	uint8_t enforce_seen_lines;
	uint32_t max_columns;
	uint8_t block_auto_generated;
	uint8_t plan_active;
	const char *const *plan_writable_roots;
	size_t plan_writable_roots_len;
} omp_hashline_options;

typedef struct {
	char *path;
	char *diff;
	uint8_t has_first_changed_line;
	uint32_t first_changed_line;
	char *error;
	char *op;
	char *rename;
} omp_hashline_preview_file;

typedef struct {
	omp_hashline_preview_file *files;
	size_t len;
} omp_hashline_preview_result;

typedef struct {
	char *path;
	char *display_path;
	char *op;
	char *move_to;
	char *diff;
	uint8_t has_first_changed_line;
	uint32_t first_changed_line;
	char *old_text;
	char *new_text;
	uint8_t snapshots_pruned;
	char *diagnostics_json;
	omp_string_list warnings;
	char *text;
	uint8_t parse_regressed;
	char *rejection;
} omp_hashline_file_outcome;

typedef struct {
	char *text;
	uint8_t is_error;
	char *error_kind;
	omp_hashline_file_outcome *files;
	size_t files_len;
} omp_hashline_apply_result;

void omp_hashline_options_init(omp_hashline_options *options);
void omp_hashline_preview_result_free(omp_hashline_preview_result *result);
void omp_hashline_apply_result_free(omp_hashline_apply_result *result);

/* Preview a hashline payload against the store without writing. */
int32_t omp_hashline_preview(
	omp_edit_store *store,
	const omp_hashline_options *options,
	const char *payload,
	omp_hashline_preview_result *result,
	omp_error *error);

/* Apply a hashline payload. Invalid arguments return a non-zero status; edit
 * rejections return 0 with result->is_error=1, error_kind and text. */
int32_t omp_hashline_apply(
	omp_edit_store *store,
	const omp_hashline_options *options,
	const char *payload,
	omp_hashline_apply_result *result,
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
	const char *source;
	const char *lang;
	const char *const *patterns;
	size_t patterns_len;
	const char *selector;
	uint32_t strictness;
	uint32_t limit;
	uint32_t offset;
	uint8_t include_meta;
	uint32_t timeout_ms;
} omp_ast_match_options;

typedef struct {
	omp_ast_match *matches;
	size_t matches_len;
	uint64_t total_matches;
	uint8_t limit_reached;
	char **parse_errors;
	size_t parse_errors_len;
} omp_ast_match_result;

void omp_ast_match_options_init(omp_ast_match_options *options);
void omp_ast_match_result_free(omp_ast_match_result *result);
int32_t omp_ast_match_source(
	const omp_ast_match_options *options,
	const omp_cancel *cancel,
	omp_ast_match_result *result,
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

/* ------------------------------------------------------- edit inspection */

typedef struct {
	char *path;
	char *digest;
} omp_edit_matcher_entry;

typedef struct {
	char *kind; /* "delete" or "move" */
	char *path;
	char *to;   /* destination for move, NULL for delete */
} omp_edit_file_op_intent;

typedef struct {
	omp_string_list paths;
	omp_edit_matcher_entry *entries;
	size_t entries_len;
	omp_edit_file_op_intent *file_ops;
	size_t file_ops_len;
} omp_edit_inspection;

void omp_edit_inspection_free(omp_edit_inspection *result);
int32_t omp_edit_inspect(
	const char *mode,
	const char *args_json,
	omp_edit_inspection *result,
	omp_error *error);
char *omp_edit_auto_generated_message(
	const char *absolute_path,
	const char *display_path);

/* ------------------------------------------------------------------- pty */

/* Host-independent PTY engine primitives (Unix PTY, Windows ConPTY).
 *
 * The engine owns PTY creation, raw byte output, input/resize, termination,
 * and child/process-tree cleanup. Terminal emulation, keyboard encoding,
 * rendering, service lifecycle, and the host UI event loop remain host code.
 *
 * Raw bytes are delivered unchanged through OUTPUT events: no UTF-8 decode,
 * newline normalization, ANSI stripping, or escape sanitizing. The data
 * pointer is borrowed for the callback duration only. Callbacks for one handle
 * are serialized and ordered STARTED -> OUTPUT* -> EXIT (at most one of each).
 * A callback may run on an engine worker thread and may start before
 * omp_pty_start returns. Callbacks must not block indefinitely, and must not
 * call omp_pty_free or a blocking omp_pty_wait on the same handle.
 *
 * omp_pty_start launches the child and returns without waiting for its exit.
 * Spawn/setup failures are returned synchronously (OMP_ERR_IO / invalid args /
 * OMP_ERR_CANCELLED); a child's non-zero exit is reported through EXIT/wait,
 * not as a start error. One handle runs at most one child.
 *
 * argv is passed directly to the executable (host assembles any shell argv);
 * no shell, rc file, direnv, or $SHELL policy is applied. cwd NULL inherits
 * the host working directory; a non-directory cwd fails start. env entries
 * override the inherited host environment (empty env_len inherits it whole).
 * cols/rows of 0 use 120x40; dimensions are clamped to 20..400 x 5..200.
 * timeout_ms > 0 starts a run deadline measured from successful spawn: expiry
 * terminates the tree and reports timed_out=1.
 *
 * omp_pty_write takes raw bytes and is thread-safe; it fails when the handle
 * is not running. omp_pty_resize is a no-op when not running. terminate sends
 * a polite TERM/HUP wave then KILL after about 1s; kill force-terminates the
 * process tree immediately. Both are idempotent and thread-safe. Cancelling a
 * run (via omp_cancel passed to start or wait, or terminate/kill/free) marks
 * the exit cancelled=1; start deadline expiry marks timed_out=1. The first
 * termination cause wins.
 *
 * omp_pty_get_exit is non-blocking: an unfinished handle leaves the zeroed
 * result with settled=0 and returns OMP_OK; a finished handle writes an EXIT
 * event with settled=1. The same EXIT fields are delivered to the callback
 * and returned by omp_pty_wait. omp_pty_wait with timeout_ms=0 waits forever;
 * a wait timeout returns OMP_ERR_TIMEOUT without terminating the child. An
 * aborted wait cancels the run, returns OMP_ERR_CANCELLED, and the eventual
 * EXIT reports cancelled=1. Exit signalling is platform-specific: Unix
 * reports has_exit_code/exit_code or signal; Windows reports the process exit
 * code and signal=0. Non-zero child exit codes are not ABI errors.
 *
 * omp_pty_free on a running handle terminates/reaps the child tree, waits for
 * active callbacks to return, and guarantees no callbacks after it returns.
 * It blocks while a callback is running; never call it from a callback. The
 * pointer is invalid after free. omp_pty_pid returns <= 0 when not running;
 * omp_pty_is_running returns 1 until the root child exits or is terminated.
 * omp_pty_awaits_input is a tri-state hint: 1 waits for input, 0 does not,
 * -1 unknown/unsupported. It is heuristic (Linux foreground/termios probe;
 * macOS echo-off probe; Windows always -1) and must not be used as the sole
 * readiness check. */

#define OMP_PTY_EVENT_STARTED 1
#define OMP_PTY_EVENT_OUTPUT  2
#define OMP_PTY_EVENT_EXIT    3

typedef struct omp_pty omp_pty;

typedef struct {
	uint32_t kind;          /* OMP_PTY_EVENT_* */
	int32_t pid;            /* STARTED */
	const uint8_t *data;    /* OUTPUT: borrowed raw bytes, callback only */
	size_t data_len;        /* OUTPUT */
	uint8_t settled;        /* EXIT: 1; unfinished get_exit leaves 0 */
	uint8_t cancelled;      /* EXIT: cancelled/terminated/killed */
	uint8_t timed_out;      /* EXIT: start deadline expired */
	uint8_t has_exit_code;  /* EXIT: exit_code is valid */
	int32_t exit_code;      /* EXIT when has_exit_code != 0 */
	int32_t signal;         /* EXIT: Unix signal number, or 0 */
} omp_pty_event;

typedef void (*omp_pty_event_callback)(
	const omp_pty_event *event,
	void *userdata);

typedef struct {
	const char *application;       /* executable path or name */
	const char *const *args;       /* argv[1..], args_len entries */
	size_t args_len;
	const char *cwd;               /* NULL inherits host cwd */
	const omp_env_var *env;        /* overrides inherited environment */
	size_t env_len;
	uint16_t cols;                 /* 0 -> 120 */
	uint16_t rows;                 /* 0 -> 40 */
	uint32_t timeout_ms;           /* 0 = no run deadline */
	omp_pty_event_callback callback; /* optional event sink */
	void *userdata;
} omp_pty_start_options;

omp_pty *omp_pty_new(omp_error *error);
void omp_pty_free(omp_pty *pty);
void omp_pty_start_options_init(omp_pty_start_options *options);

int32_t omp_pty_start(
	omp_pty *pty,
	const omp_pty_start_options *options,
	const omp_cancel *cancel,
	omp_error *error);

/* Thread-safe controls. write expects raw bytes; resize clamps dimensions and
 * is a no-op when not running; terminate/kill are idempotent. */
int32_t omp_pty_write(
	omp_pty *pty,
	const uint8_t *data,
	size_t len,
	omp_error *error);
int32_t omp_pty_resize(
	omp_pty *pty,
	uint16_t cols,
	uint16_t rows,
	omp_error *error);
int32_t omp_pty_terminate(omp_pty *pty, omp_error *error);
int32_t omp_pty_kill(omp_pty *pty, omp_error *error);

int32_t omp_pty_pid(const omp_pty *pty);
uint8_t omp_pty_is_running(const omp_pty *pty);
int32_t omp_pty_awaits_input(const omp_pty *pty);

int32_t omp_pty_get_exit(
	omp_pty *pty,
	omp_pty_event *result,
	omp_error *error);
int32_t omp_pty_wait(
	omp_pty *pty,
	uint32_t timeout_ms,
	const omp_cancel *cancel,
	omp_pty_event *result,
	omp_error *error);

/* ----------------------------------------------------------------- shell */

typedef struct omp_shell omp_shell;

typedef void (*omp_chunk_callback)(const char *data, size_t len, void *userdata);

typedef struct omp_pipe_streams omp_pipe_streams;
typedef struct omp_shell_commands omp_shell_commands;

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
	omp_pipe_streams *streams;          /* optional PipeStreams taps for this run */
	const omp_shell_commands *commands; /* optional host commands for this run */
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

/* ------------------------------------------------ shell command injection */

typedef struct {
	const char *name;
	uint32_t pid;
} omp_shell_command_job;

typedef struct {
	const char *name;
	const char *const *argv;
	size_t argv_len;
	const char *cwd;
	const uint8_t *stdin;
	size_t stdin_len;
	const omp_shell_command_job *jobs;
	size_t jobs_len;
} omp_shell_command_request;

typedef struct {
	const char *stdout;
	size_t stdout_len;
	const char *stderr;
	size_t stderr_len;
	int32_t exit_code;
	uint8_t failed;
	const char *error;
	size_t error_len;
} omp_shell_command_response;

typedef void (*omp_shell_command_handler)(
	const omp_shell_command_request *request,
	omp_shell_command_response *response,
	void *userdata);

struct omp_shell_commands {
	const char *const *names;
	size_t names_len;
	omp_shell_command_handler handler;
	void *userdata;
};

/* ------------------------------------------- approval / heredoc / process */

typedef struct {
	char *text;
	char *without_assigns_text;
	omp_string_list assign_names;
	omp_string_list argv;
	omp_u32_list glob_word_indices;
	uint8_t expansion_free;
	uint8_t strictly_literal;
} omp_approval_simple_command;

typedef struct {
	char *text;
	uint8_t has_simple;
	omp_approval_simple_command simple;
	uint8_t syntactically_stateful;
	omp_string_list *stage_commands;
	size_t stage_commands_len;
	omp_string_list restriction_segments;
} omp_approval_and_clause;

typedef struct {
	uint8_t valid;
	uint8_t has_control_chars;
	uint8_t has_comment;
	uint8_t has_single;
	omp_approval_simple_command single;
	uint8_t has_and_chain;
	omp_approval_and_clause *and_chain;
	size_t and_chain_len;
	omp_string_list restriction_segments;
	uint8_t restriction_incomplete;
} omp_bash_approval_analysis;

void omp_bash_approval_analysis_free(omp_bash_approval_analysis *result);
int32_t omp_shell_analyze_approval(
	const char *command,
	const char *dialect, /* "bash" or "zsh"; NULL = "bash" */
	omp_bash_approval_analysis *result,
	omp_error *error);

/* On success *result is an owned repaired script, or NULL when no repair
 * applies; free with omp_string_free. */
int32_t omp_shell_repair_heredoc_continuations(
	const char *script,
	char **result,
	omp_error *error);

typedef struct {
	int32_t *items;
	size_t len;
} omp_i32_list;

typedef struct {
	int32_t pid;
	uint8_t detached;
	uint8_t has_job;
	uint64_t job;
} omp_shell_held_process;

typedef struct {
	omp_shell_held_process *items;
	size_t len;
} omp_shell_held_process_list;

void omp_i32_list_free(omp_i32_list *list);
void omp_shell_held_process_list_free(omp_shell_held_process_list *list);
int32_t omp_shell_pids(
	const omp_shell *shell,
	omp_i32_list *result,
	omp_error *error);
int32_t omp_shell_held_processes(
	const omp_shell *shell,
	omp_shell_held_process_list *result,
	omp_error *error);

/* ----------------------------------------------------------- PipeStreams */

typedef struct {
	uint32_t id;
	char *kind; /* "output" | "pipe" | "file" */
	char *producer;
	char *consumer;
	uint64_t total;
	uint8_t open;
	int64_t modified_ms;
	uint64_t lines;
	uint8_t partial;
	uint64_t first_kept_line;
	uint8_t binary;
	uint8_t has_replaced_by;
	uint32_t replaced_by;
} omp_pipe_stream_info;

typedef struct {
	omp_pipe_stream_info *items;
	size_t len;
} omp_pipe_stream_info_list;

typedef struct {
	uint8_t found;
	uint64_t start;
	uint64_t end;
	uint8_t *data;
	size_t data_len;
	uint8_t open;
} omp_pipe_stream_chunk;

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
} omp_pipe_stream_lines;

omp_pipe_streams *omp_pipe_streams_new(void);
void omp_pipe_streams_free(omp_pipe_streams *streams);
void omp_pipe_stream_info_list_free(omp_pipe_stream_info_list *list);
void omp_pipe_stream_chunk_free(omp_pipe_stream_chunk *chunk);
void omp_pipe_stream_lines_free(omp_pipe_stream_lines *lines);
int32_t omp_pipe_streams_list(
	const omp_pipe_streams *streams,
	omp_pipe_stream_info_list *result,
	omp_error *error);
int32_t omp_pipe_streams_scan(
	const omp_pipe_streams *streams,
	omp_pipe_stream_info_list *result,
	omp_error *error);
int32_t omp_pipe_streams_read(
	const omp_pipe_streams *streams,
	uint32_t id,
	uint64_t from,
	uint8_t has_from,
	omp_pipe_stream_chunk *result,
	omp_error *error);
int32_t omp_pipe_streams_read_lines(
	const omp_pipe_streams *streams,
	uint32_t id,
	uint64_t from_line,
	uint32_t max_lines,
	uint8_t newest,
	uint32_t max_line_bytes,
	omp_pipe_stream_lines *result,
	omp_error *error);
omp_pipe_streams *omp_shell_job_streams(omp_shell *shell, uint64_t token);

#ifdef __cplusplus
}
#endif

#endif /* OMP_TOOLS_H */
