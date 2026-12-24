//! C ABI for oh-my-pi's file-search and embedded-shell tools.
//!
//! One layer above the workspace crates: `omp-xfs` owns grep/glob semantics,
//! `omp-shell` owns the embedded Bash engine and its in-process builtins, and
//! `omp-vfs` serves the host filesystem. Every returned allocation is owned by
//! the caller and released by the matching `_free` function.

#![allow(
	clippy::missing_const_for_fn,
	clippy::not_unsafe_ptr_arg_deref,
	clippy::undocumented_unsafe_blocks,
	reason = "C ABI entry points validate pointers and document ownership in include/omp_tools.h"
)]

use std::{
	any::Any,
	collections::HashMap,
	ffi::{CStr, CString, c_char, c_void},
	future::Future,
	mem,
	panic::{AssertUnwindSafe, catch_unwind},
	path::Path,
	ptr,
	sync::{
		Arc, Condvar, Mutex, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::Notify;

mod ast_tools;
mod edit_tools;
mod fs_tools;

/// Success status.
pub const OMP_OK: i32 = 0;
/// A required argument or pointer was null, malformed, or out of range.
pub const OMP_ERR_INVALID_ARGUMENT: i32 = 1;
/// The operation was cancelled through `omp_cancel`.
pub const OMP_ERR_CANCELLED: i32 = 2;
/// The operation exceeded its timeout.
pub const OMP_ERR_TIMEOUT: i32 = 3;
/// A glob, exclude, or regex pattern could not be compiled.
pub const OMP_ERR_PATTERN: i32 = 4;
/// Filesystem resolution, traversal, or access failed.
pub const OMP_ERR_IO: i32 = 5;
/// The embedded shell failed to create a session or run the command.
pub const OMP_ERR_SHELL: i32 = 6;
/// The native call panicked; the message was caught at the ABI boundary.
pub const OMP_ERR_PANIC: i32 = 7;
/// Any other native failure (for example a search engine error).
pub const OMP_ERR_OTHER: i32 = 100;

/// Error payload written by any function that accepts an `omp_error*`.
#[repr(C)]
#[derive(Debug)]
pub struct OmpError {
	pub code:    i32,
	pub message: *mut c_char,
}

/// One key/value environment entry.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpEnvVar {
	pub key:   *const c_char,
	pub value: *const c_char,
}

/// Cancellation flag shared with a running operation.
pub struct OmpCancel {
	state: Arc<CancelState>,
}

struct CancelState {
	aborted: AtomicBool,
	notify:  Notify,
}

impl CancelState {
	fn new() -> Arc<Self> {
		Arc::new(Self { aborted: AtomicBool::new(false), notify: Notify::new() })
	}

	fn abort(&self) {
		if !self.aborted.swap(true, Ordering::SeqCst) {
			self.notify.notify_waiters();
		}
	}

	fn is_aborted(&self) -> bool {
		self.aborted.load(Ordering::Acquire)
	}

	async fn wait(&self) {
		loop {
			let notified = self.notify.notified();
			tokio::pin!(notified);
			notified.as_mut().enable();
			if self.is_aborted() {
				return;
			}
			notified.await;
		}
	}
}

struct FfiError {
	code:    i32,
	message: String,
}

impl FfiError {
	fn new(code: i32, message: impl Into<String>) -> Self {
		Self { code, message: message.into() }
	}
}

fn invalid(message: impl Into<String>) -> FfiError {
	FfiError::new(OMP_ERR_INVALID_ARGUMENT, message)
}

fn runtime() -> &'static tokio::runtime::Runtime {
	static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
	RUNTIME.get_or_init(|| {
		tokio::runtime::Builder::new_multi_thread()
			.enable_all()
			.thread_name("omp-ffi")
			.build()
			.expect("failed to start the omp-ffi runtime")
	})
}

fn to_c_string(value: &str) -> *mut c_char {
	let clean = if value.as_bytes().contains(&0) {
		value.replace('\0', "\u{fffd}")
	} else {
		value.to_owned()
	};
	CString::new(clean).map_or(ptr::null_mut(), CString::into_raw)
}

fn free_c_string(ptr: *mut c_char) {
	if !ptr.is_null() {
		unsafe { drop(CString::from_raw(ptr)) };
	}
}

fn vec_into_raw<T>(value: Vec<T>) -> (*mut T, usize) {
	let len = value.len();
	if len == 0 {
		return (ptr::null_mut(), 0);
	}
	(Box::into_raw(value.into_boxed_slice()) as *mut T, len)
}

fn free_boxed_slice<T>(ptr: *mut T, len: usize) {
	if !ptr.is_null() && len > 0 {
		unsafe { drop(Box::from_raw(ptr::slice_from_raw_parts_mut(ptr, len))) };
	}
}

fn clear_error(out: *mut OmpError) {
	if !out.is_null() {
		unsafe { ptr::write(out, OmpError { code: 0, message: ptr::null_mut() }) };
	}
}

fn set_error(out: *mut OmpError, code: i32, message: &str) {
	if !out.is_null() {
		unsafe {
			ptr::write(out, OmpError { code, message: to_c_string(message) });
		}
	}
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
	if let Some(message) = payload.downcast_ref::<&str>() {
		(*message).to_owned()
	} else if let Some(message) = payload.downcast_ref::<String>() {
		message.clone()
	} else {
		"panic across omp-ffi boundary".to_owned()
	}
}

fn with_error<T>(
	out_err: *mut OmpError,
	f: impl FnOnce() -> Result<T, FfiError>,
) -> Result<T, i32> {
	clear_error(out_err);
	match catch_unwind(AssertUnwindSafe(f)) {
		Ok(Ok(value)) => Ok(value),
		Ok(Err(error)) => {
			let code = error.code;
			set_error(out_err, code, &error.message);
			Err(code)
		},
		Err(payload) => {
			let message = panic_message(payload.as_ref());
			set_error(out_err, OMP_ERR_PANIC, &message);
			Err(OMP_ERR_PANIC)
		},
	}
}

fn status(out_err: *mut OmpError, f: impl FnOnce() -> Result<(), FfiError>) -> i32 {
	with_error(out_err, f).map_or_else(|code| code, |()| OMP_OK)
}

fn parse_required_cstr(ptr: *const c_char, name: &str) -> Result<String, FfiError> {
	if ptr.is_null() {
		return Err(invalid(format!("{name} is null")));
	}
	let value = unsafe { CStr::from_ptr(ptr) };
	value
		.to_str()
		.map(str::to_owned)
		.map_err(|_| invalid(format!("{name} is not valid UTF-8")))
}

fn parse_optional_cstr(ptr: *const c_char, name: &str) -> Result<Option<String>, FfiError> {
	if ptr.is_null() {
		return Ok(None);
	}
	parse_required_cstr(ptr, name).map(Some)
}

fn parse_string_array(
	ptr: *const *const c_char,
	len: usize,
	name: &str,
) -> Result<Vec<String>, FfiError> {
	if len == 0 {
		return Ok(Vec::new());
	}
	if ptr.is_null() {
		return Err(invalid(format!("{name} is null but its length is {len}")));
	}
	let values = unsafe { std::slice::from_raw_parts(ptr, len) };
	values
		.iter()
		.enumerate()
		.map(|(index, &value)| parse_required_cstr(value, &format!("{name}[{index}]")))
		.collect()
}

fn parse_env(
	ptr: *const OmpEnvVar,
	len: usize,
) -> Result<Option<HashMap<String, String>>, FfiError> {
	if len == 0 {
		return Ok(None);
	}
	if ptr.is_null() {
		return Err(invalid(format!("env is null but its length is {len}")));
	}
	let entries = unsafe { std::slice::from_raw_parts(ptr, len) };
	let mut env = HashMap::with_capacity(len);
	for (index, entry) in entries.iter().enumerate() {
		let key = parse_required_cstr(entry.key, &format!("env[{index}].key"))?;
		let value = parse_required_cstr(entry.value, &format!("env[{index}].value"))?;
		env.insert(key, value);
	}
	Ok(Some(env))
}

fn cancel_state(cancel: *const OmpCancel) -> Option<Arc<CancelState>> {
	if cancel.is_null() {
		None
	} else {
		Some(unsafe { Arc::clone(&(*cancel).state) })
	}
}

async fn cancellable<T>(
	future: impl Future<Output = Result<T, FfiError>>,
	cancel: Option<Arc<CancelState>>,
	timeout_ms: u32,
) -> Result<T, FfiError> {
	let timeout = async move {
		if timeout_ms == 0 {
			std::future::pending::<()>().await;
		} else {
			tokio::time::sleep(Duration::from_millis(u64::from(timeout_ms))).await;
		}
	};
	let cancelled = async move {
		match cancel {
			Some(state) => state.wait().await,
			None => std::future::pending::<()>().await,
		}
	};
	tokio::select! {
		biased;
		() = cancelled => Err(FfiError::new(OMP_ERR_CANCELLED, "operation cancelled")),
		() = timeout => Err(FfiError::new(OMP_ERR_TIMEOUT, "operation timed out")),
		result = future => result,
	}
}

fn write_zeroed<T>(out: *mut T) -> Result<(), FfiError> {
	if out.is_null() {
		return Err(invalid("output pointer is null"));
	}
	unsafe { ptr::write(out, mem::zeroed()) };
	Ok(())
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

static ABI_VERSION_BYTES: &[u8] = concat!("0.3.0", "\0").as_bytes();
static UPSTREAM_VERSION_BYTES: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

#[unsafe(no_mangle)]
pub extern "C" fn omp_tools_abi_version() -> *const c_char {
	ABI_VERSION_BYTES.as_ptr().cast::<c_char>()
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_tools_upstream_version() -> *const c_char {
	UPSTREAM_VERSION_BYTES.as_ptr().cast::<c_char>()
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn omp_cancel_new() -> *mut OmpCancel {
	Box::into_raw(Box::new(OmpCancel { state: CancelState::new() }))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_cancel_abort(cancel: *mut OmpCancel) {
	if !cancel.is_null() {
		unsafe { (*cancel).state.abort() };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_cancel_is_aborted(cancel: *const OmpCancel) -> i32 {
	if cancel.is_null() {
		0
	} else {
		i32::from(unsafe { (*cancel).state.is_aborted() })
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_cancel_free(cancel: *mut OmpCancel) {
	if !cancel.is_null() {
		unsafe { drop(Box::from_raw(cancel)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_error_free(error: *mut OmpError) {
	if !error.is_null() {
		let error = unsafe { &mut *error };
		free_c_string(error.message);
		error.message = ptr::null_mut();
		error.code = 0;
	}
}

// ---------------------------------------------------------------------------
// Grep
// ---------------------------------------------------------------------------

pub struct OmpGrepEngine {
	engine:           Arc<omp_xfs::grep::Engine>,
	pattern:          String,
	ignore_case:      bool,
	multiline:        bool,
	literal_fallback: Option<CString>,
}

/// Output selection for grep operations.
pub const OMP_GREP_MODE_CONTENT: u32 = 0;
/// Emit per-file match counts.
pub const OMP_GREP_MODE_COUNT: u32 = 1;
/// Emit one entry per matching file.
pub const OMP_GREP_MODE_FILES_WITH_MATCHES: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpSearchOptions {
	pub mode:            u32,
	pub before:          u32,
	pub after:           u32,
	pub has_max_columns: u8,
	pub max_columns:     u32,
	pub offset:          u64,
	pub has_max_count:   u8,
	pub max_count:       u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGrepOptions {
	pub path:                   *const c_char,
	pub glob:                   *const c_char,
	pub exclude:                *const *const c_char,
	pub exclude_len:            usize,
	pub recursive:              u8,
	pub r#type:                 *const c_char,
	pub mode:                   u32,
	pub hidden:                 u8,
	pub gitignore:              u8,
	pub follow_links:           u8,
	pub before:                 u32,
	pub after:                  u32,
	pub has_max_columns:        u8,
	pub max_columns:            u32,
	pub offset:                 u64,
	pub has_max_count:          u8,
	pub max_count:              u64,
	pub has_max_count_per_file: u8,
	pub max_count_per_file:     u64,
	pub timeout_ms:             u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpContextLine {
	pub line_number: u64,
	pub line:        *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGrepMatch {
	pub path:               *mut c_char,
	pub line_number:        u64,
	pub line:               *mut c_char,
	pub context_before:     *mut OmpContextLine,
	pub context_before_len: usize,
	pub context_after:      *mut OmpContextLine,
	pub context_after_len:  usize,
	pub truncated:          u8,
	pub has_column:         u8,
	pub column:             u32,
	pub has_match_count:    u8,
	pub match_count:        u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGrepResult {
	pub matches:            *mut OmpGrepMatch,
	pub matches_len:        usize,
	pub total_matches:      u64,
	pub files_with_matches: u64,
	pub files_searched:     u64,
	pub limit_reached:      u8,
	pub skipped_oversized:  u64,
	pub binary_matches:     *mut *mut c_char,
	pub binary_matches_len: usize,
	pub literal_fallback:   *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpSearchResult {
	pub matches:       *mut OmpGrepMatch,
	pub matches_len:   usize,
	pub match_count:   u64,
	pub limit_reached: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_search_options_init(options: *mut OmpSearchOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_options_init(options: *mut OmpGrepOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.recursive = 1;
	options.hidden = 1;
	options.gitignore = 1;
	options.mode = OMP_GREP_MODE_CONTENT;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_engine_new(
	pattern: *const c_char,
	ignore_case: u8,
	multiline: u8,
	error: *mut OmpError,
) -> *mut OmpGrepEngine {
	let result = with_error(error, || {
		let pattern = parse_required_cstr(pattern, "pattern")?;
		let (engine, fallback) =
			omp_xfs::grep::Engine::compile_with_fallback(&pattern, ignore_case != 0, multiline != 0)
				.map_err(|message| FfiError::new(OMP_ERR_PATTERN, message))?;
		let fallback = fallback.map(|message| {
			CString::new(message.replace('\0', "\u{fffd}"))
				.unwrap_or_else(|_| CString::new("literal fallback").expect("static text has no NUL"))
		});
		Ok(Box::new(OmpGrepEngine {
			engine: Arc::new(engine),
			pattern,
			ignore_case: ignore_case != 0,
			multiline: multiline != 0,
			literal_fallback: fallback,
		}))
	});
	result.map_or(ptr::null_mut(), Box::into_raw)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_engine_free(engine: *mut OmpGrepEngine) {
	if !engine.is_null() {
		unsafe { drop(Box::from_raw(engine)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_engine_literal_fallback(engine: *const OmpGrepEngine) -> *const c_char {
	if engine.is_null() {
		return ptr::null();
	}
	unsafe {
		(*engine)
			.literal_fallback
			.as_ref()
			.map_or(ptr::null(), |message| message.as_ptr())
	}
}

fn parse_grep_mode(mode: u32) -> Result<omp_xfs::grep::Mode, FfiError> {
	match mode {
		OMP_GREP_MODE_CONTENT => Ok(omp_xfs::grep::Mode::Content),
		OMP_GREP_MODE_COUNT => Ok(omp_xfs::grep::Mode::Count),
		OMP_GREP_MODE_FILES_WITH_MATCHES => Ok(omp_xfs::grep::Mode::FilesWithMatches),
		other => Err(invalid(format!("unknown grep mode {other}"))),
	}
}

fn context_lines_to_raw(lines: Vec<omp_xfs::grep::ContextLine>) -> (*mut OmpContextLine, usize) {
	let converted = lines
		.into_iter()
		.map(|line| OmpContextLine { line_number: line.line, line: to_c_string(&line.text) })
		.collect();
	vec_into_raw(converted)
}

fn match_to_raw(matched: omp_xfs::grep::Match) -> OmpGrepMatch {
	let (context_before, context_before_len) = context_lines_to_raw(matched.before);
	let (context_after, context_after_len) = context_lines_to_raw(matched.after);
	OmpGrepMatch {
		path: to_c_string(&matched.path),
		line_number: matched.line,
		line: to_c_string(&matched.text),
		context_before,
		context_before_len,
		context_after,
		context_after_len,
		truncated: u8::from(matched.truncated),
		has_column: u8::from(matched.column.is_some()),
		column: matched.column.unwrap_or(0),
		has_match_count: u8::from(matched.count.is_some()),
		match_count: matched.count.unwrap_or(0),
	}
}

fn free_matches(ptr: *mut OmpGrepMatch, len: usize) {
	if ptr.is_null() || len == 0 {
		return;
	}
	let matches = unsafe { &mut *ptr::slice_from_raw_parts_mut(ptr, len) };
	for matched in matches {
		free_c_string(matched.path);
		free_c_string(matched.line);
		free_context_lines(matched.context_before, matched.context_before_len);
		free_context_lines(matched.context_after, matched.context_after_len);
	}
	free_boxed_slice(ptr, len);
}

fn free_context_lines(ptr: *mut OmpContextLine, len: usize) {
	if ptr.is_null() || len == 0 {
		return;
	}
	let lines = unsafe { &mut *ptr::slice_from_raw_parts_mut(ptr, len) };
	for line in lines {
		free_c_string(line.line);
	}
	free_boxed_slice(ptr, len);
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_search_result_free(result: *mut OmpSearchResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_matches(result.matches, result.matches_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_result_free(result: *mut OmpGrepResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_matches(result.matches, result.matches_len);
	if !result.binary_matches.is_null() && result.binary_matches_len > 0 {
		let entries = unsafe {
			&mut *ptr::slice_from_raw_parts_mut(result.binary_matches, result.binary_matches_len)
		};
		for entry in entries {
			free_c_string(*entry);
		}
		free_boxed_slice(result.binary_matches, result.binary_matches_len);
	}
	free_c_string(result.literal_fallback);
	unsafe { ptr::write(result, mem::zeroed()) };
}

fn parse_search_options(options: *const OmpSearchOptions) -> Result<OmpSearchOptions, FfiError> {
	if options.is_null() {
		return Err(invalid("options is null"));
	}
	Ok(unsafe { *options })
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_buffer(
	engine: *const OmpGrepEngine,
	content: *const u8,
	content_len: usize,
	options: *const OmpSearchOptions,
	result: *mut OmpSearchResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if engine.is_null() {
			return Err(invalid("engine is null"));
		}
		if content_len > 0 && content.is_null() {
			return Err(invalid("content is null"));
		}
		write_zeroed(result)?;
		let engine = unsafe { &*engine };
		let options = parse_search_options(options)?;
		let mode = parse_grep_mode(options.mode)?;
		let bytes = if content_len == 0 {
			&[][..]
		} else {
			unsafe { std::slice::from_raw_parts(content, content_len) }
		};
		let search_options = omp_xfs::grep::SearchOptions {
			multiline: engine.multiline,
			mode,
			before: options.before as usize,
			after: options.after as usize,
			max_columns: (options.has_max_columns != 0).then_some(options.max_columns as usize),
			offset: options.offset,
			max_count: (options.has_max_count != 0).then_some(options.max_count),
		};
		let found = omp_xfs::grep::search(&engine.engine, bytes, &search_options)
			.map_err(|message| FfiError::new(OMP_ERR_OTHER, format!("search failed: {message}")))?;
		let matches: Vec<OmpGrepMatch> = found.matches.into_iter().map(match_to_raw).collect();
		let (matches, matches_len) = vec_into_raw(matches);
		unsafe {
			ptr::write(result, OmpSearchResult {
				matches,
				matches_len,
				match_count: found.match_count,
				limit_reached: u8::from(found.limit_reached),
			});
		}
		Ok(())
	})
}

fn map_grep_error(error: omp_xfs::grep::GrepError) -> FfiError {
	use omp_xfs::grep::GrepError;
	let code = match error {
		GrepError::Glob(_) | GrepError::Exclude(_) => OMP_ERR_PATTERN,
		GrepError::NotFound(_) | GrepError::Walk(_) => OMP_ERR_IO,
		GrepError::StreamLimits => OMP_ERR_INVALID_ARGUMENT,
		GrepError::Sink(_) | GrepError::Search(_) => OMP_ERR_OTHER,
	};
	let message = match error {
		GrepError::Glob(error) => format!("invalid glob pattern: {error}"),
		GrepError::Exclude(error) => format!("invalid exclude pattern: {error}"),
		GrepError::StreamLimits => "streaming grep cannot combine offset or max_count".to_owned(),
		GrepError::NotFound(error) => format!("path not found: {error}"),
		GrepError::Walk(error) => error.to_string(),
		GrepError::Sink(error) => format!("grep sink failed: {error}"),
		GrepError::Search(error) => format!("search failed: {error}"),
	};
	FfiError::new(code, message)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_grep_path(
	engine: *const OmpGrepEngine,
	options: *const OmpGrepOptions,
	cancel: *const OmpCancel,
	result: *mut OmpGrepResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if engine.is_null() {
			return Err(invalid("engine is null"));
		}
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let engine = unsafe { &*engine };
		let options = unsafe { &*options };
		let path = parse_required_cstr(options.path, "path")?;
		let glob = parse_optional_cstr(options.glob, "glob")?;
		let exclude = parse_string_array(options.exclude, options.exclude_len, "exclude")?;
		let file_type = parse_optional_cstr(options.r#type, "type")?;
		let mode = parse_grep_mode(options.mode)?;
		let root = omp_xfs::fs::absolute(Path::new(&path))
			.map_err(|error| FfiError::new(OMP_ERR_IO, format!("failed to resolve path: {error}")))?;
		let vfs = omp_vfs::Fs::native();
		let fs = omp_xfs::Fs::new(&vfs, &root);
		let fallback = engine
			.literal_fallback
			.as_ref()
			.map(|message| message.to_string_lossy().into_owned());
		let source = Some(omp_xfs::grep::Source {
			pattern:          engine.pattern.clone(),
			ignore_case:      engine.ignore_case,
			literal_fallback: fallback,
		});
		let grep_options = omp_xfs::grep::GrepOptions {
			engine: Arc::clone(&engine.engine),
			source,
			multiline: engine.multiline,
			glob,
			recursive: options.recursive != 0,
			exclude,
			file_type,
			mode,
			before: options.before as usize,
			after: options.after as usize,
			max_columns: (options.has_max_columns != 0).then_some(options.max_columns as usize),
			offset: options.offset,
			max_count: (options.has_max_count != 0).then_some(options.max_count),
			max_count_per_file: (options.has_max_count_per_file != 0)
				.then_some(options.max_count_per_file),
			walk: omp_xfs::walk::Options {
				hidden: options.hidden != 0,
				gitignore: options.gitignore != 0,
				follow_links: options.follow_links != 0,
				..Default::default()
			},
			sink: None,
		};
		let cancel = cancel_state(cancel);
		let timeout_ms = options.timeout_ms;
		let found = runtime().block_on(cancellable(
			async move {
				omp_xfs::grep::grep(&fs, &root, grep_options)
					.await
					.map_err(map_grep_error)
			},
			cancel,
			timeout_ms,
		))?;
		let matches: Vec<OmpGrepMatch> = found.matches.into_iter().map(match_to_raw).collect();
		let (matches, matches_len) = vec_into_raw(matches);
		let binary_matches: Vec<*mut c_char> = found
			.binary_matches
			.iter()
			.map(|path| to_c_string(path))
			.collect();
		let (binary_matches, binary_matches_len) = vec_into_raw(binary_matches);
		unsafe {
			ptr::write(result, OmpGrepResult {
				matches,
				matches_len,
				total_matches: found.total_matches,
				files_with_matches: found.files_with_matches,
				files_searched: found.files_searched,
				limit_reached: u8::from(found.limit_reached),
				skipped_oversized: found.skipped_oversized,
				binary_matches,
				binary_matches_len,
				literal_fallback: engine
					.literal_fallback
					.as_ref()
					.map_or(ptr::null_mut(), |message| to_c_string(&message.to_string_lossy())),
			});
		}
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Glob
// ---------------------------------------------------------------------------

/// `file_type` value meaning "do not filter by entry kind".
pub const OMP_FILE_TYPE_ANY: u32 = 0;
/// Regular file.
pub const OMP_FILE_TYPE_FILE: u32 = 1;
/// Directory.
pub const OMP_FILE_TYPE_DIR: u32 = 2;
/// Symbolic link.
pub const OMP_FILE_TYPE_SYMLINK: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGlobOptions {
	pub pattern:              *const c_char,
	pub path:                 *const c_char,
	pub file_type:            u32,
	pub recursive:            u8,
	pub follow_links:         u8,
	pub hidden:               u8,
	pub gitignore:            u8,
	pub cache:                u8,
	pub sort_by_mtime:        u8,
	pub include_node_modules: i32,
	pub has_max_results:      u8,
	pub max_results:          u64,
	pub exclude:              *const *const c_char,
	pub exclude_len:          usize,
	pub timeout_ms:           u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGlobMatch {
	pub path:      *mut c_char,
	pub file_type: u32,
	pub has_mtime: u8,
	pub mtime_ns:  i64,
	pub has_size:  u8,
	pub size:      u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpGlobResult {
	pub matches:       *mut OmpGlobMatch,
	pub matches_len:   usize,
	pub total_matches: u64,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_glob_options_init(options: *mut OmpGlobOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.recursive = 1;
	options.gitignore = 1;
	options.include_node_modules = -1;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_glob_result_free(result: *mut OmpGlobResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if !result.matches.is_null() && result.matches_len > 0 {
		let matches =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.matches, result.matches_len) };
		for matched in matches {
			free_c_string(matched.path);
		}
		free_boxed_slice(result.matches, result.matches_len);
	}
	unsafe { ptr::write(result, mem::zeroed()) };
}

fn parse_file_type(value: u32) -> Result<Option<omp_xfs::FileType>, FfiError> {
	match value {
		OMP_FILE_TYPE_ANY => Ok(None),
		OMP_FILE_TYPE_FILE => Ok(Some(omp_xfs::FileType::File)),
		OMP_FILE_TYPE_DIR => Ok(Some(omp_xfs::FileType::Dir)),
		OMP_FILE_TYPE_SYMLINK => Ok(Some(omp_xfs::FileType::Symlink)),
		other => Err(invalid(format!("unknown file type {other}"))),
	}
}

fn file_type_to_u32(file_type: omp_xfs::FileType) -> u32 {
	match file_type {
		omp_xfs::FileType::File => OMP_FILE_TYPE_FILE,
		omp_xfs::FileType::Dir => OMP_FILE_TYPE_DIR,
		omp_xfs::FileType::Symlink => OMP_FILE_TYPE_SYMLINK,
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_glob(
	options: *const OmpGlobOptions,
	cancel: *const OmpCancel,
	result: *mut OmpGlobResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let pattern = parse_required_cstr(options.pattern, "pattern")?;
		let path = parse_required_cstr(options.path, "path")?;
		let exclude = parse_string_array(options.exclude, options.exclude_len, "exclude")?;
		let file_type = parse_file_type(options.file_type)?;
		let include_node_modules = match options.include_node_modules {
			-1 => None,
			0 => Some(false),
			1 => Some(true),
			other => {
				return Err(invalid(format!("include_node_modules must be -1, 0, or 1 (got {other})")));
			},
		};
		let glob_options = omp_xfs::glob::GlobOptions {
			pattern,
			recursive: options.recursive != 0,
			file_type,
			max_results: (options.has_max_results != 0).then_some(options.max_results as usize),
			sort_by_mtime: options.sort_by_mtime != 0,
			include_node_modules,
			exclude,
			walk: omp_xfs::walk::Options {
				hidden: options.hidden != 0,
				gitignore: options.gitignore != 0,
				follow_links: options.follow_links != 0,
				cache: options.cache != 0,
				..Default::default()
			},
		};
		let cancel = cancel_state(cancel);
		let timeout_ms = options.timeout_ms;
		let vfs = omp_vfs::Fs::native();
		let found = runtime().block_on(cancellable(
			async move {
				let root = omp_xfs::fs::resolve_dir(&vfs, Path::new(&path))
					.await
					.map_err(|error| {
						FfiError::new(OMP_ERR_IO, format!("failed to resolve path: {error}"))
					})?;
				let fs = omp_xfs::Fs::new(&vfs, &root);
				omp_xfs::glob::glob(&fs, &root, &glob_options)
					.await
					.map_err(|error| match error {
						omp_xfs::glob::GlobError::Pattern(error) => {
							FfiError::new(OMP_ERR_PATTERN, format!("invalid glob pattern: {error}"))
						},
						omp_xfs::glob::GlobError::Walk(error) => {
							FfiError::new(OMP_ERR_IO, error.to_string())
						},
					})
			},
			cancel,
			timeout_ms,
		))?;
		let total_matches = found.len() as u64;
		let matches: Vec<OmpGlobMatch> = found
			.into_iter()
			.map(|matched| OmpGlobMatch {
				path:      to_c_string(&matched.path),
				file_type: file_type_to_u32(matched.file_type),
				has_mtime: u8::from(matched.mtime.is_some()),
				mtime_ns:  matched.mtime.unwrap_or(0),
				has_size:  u8::from(matched.size.is_some()),
				size:      matched.size.unwrap_or(0),
			})
			.collect();
		let (matches, matches_len) = vec_into_raw(matches);
		unsafe {
			ptr::write(result, OmpGlobResult { matches, matches_len, total_matches });
		}
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

struct JobState {
	lock:     Mutex<()>,
	cv:       Condvar,
	listener: Mutex<Option<JobListenerSlot>>,
}

impl Default for JobState {
	fn default() -> Self {
		Self { lock: Mutex::new(()), cv: Condvar::new(), listener: Mutex::new(None) }
	}
}

#[derive(Clone, Copy)]
struct JobListenerSlot {
	callback: extern "C" fn(*const OmpShellJobEvent, *mut c_void),
	userdata: usize,
}

impl JobState {
	fn set_listener(&self, slot: Option<JobListenerSlot>) {
		let mut listener = self
			.listener
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		*listener = slot;
	}

	fn listener(&self) -> Option<JobListenerSlot> {
		*self
			.listener
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	fn notify(&self) {
		let _guard = self
			.lock
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		self.cv.notify_all();
	}
}

pub struct OmpShell {
	inner: omp_shell::Shell,
	jobs:  Arc<JobState>,
}

/// Called for each streamed output chunk. `data` is UTF-8 bytes, valid only
/// for the duration of the callback.
pub type OmpChunkCallback =
	Option<extern "C" fn(data: *const c_char, len: usize, userdata: *mut c_void)>;

/// Called for each shell job event. Pointers in `event` are valid only for
/// the duration of the callback.
pub type OmpJobEventCallback =
	Option<extern "C" fn(event: *const OmpShellJobEvent, userdata: *mut c_void)>;

/// One observed shell background job.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellJobInfo {
	pub token:         u64,
	pub has_parent:    u8,
	pub parent:        u64,
	pub command:       *mut c_char,
	pub has_pid:       u8,
	pub pid:           u32,
	pub has_number:    u8,
	pub number:        u32,
	pub detached:      u8,
	pub started_at_ms: i64,
}

/// Terminal state of a tracked shell job.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellJobExit {
	pub settled:     u8,
	/// 1 exited, 2 signaled, 3 cancelled, 4 lost; 0 when not settled.
	pub kind:        u8,
	pub has_status:  u8,
	pub status:      i32,
	pub signal:      *mut c_char,
	pub ended_at_ms: i64,
}

/// One job event delivered to `omp_shell_set_job_listener`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellJobEvent {
	pub token:        u64,
	/// 1 settled, 2 output watermark changed.
	pub kind:         u32,
	pub exit:         OmpShellJobExit,
	pub children:     *mut OmpShellJobInfo,
	pub children_len: usize,
	pub stream:       u32,
	pub lines:        u64,
	pub modified_ms:  i64,
}

/// Complete output lines read from a tracked job's stream.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellJobLines {
	pub found:           u8,
	pub id:              u32,
	pub from:            u64,
	pub lines:           *mut *mut c_char,
	pub lines_len:       usize,
	pub clipped:         *mut u64,
	pub clipped_len:     usize,
	pub first_kept_line: u64,
	pub total:           u64,
	pub partial:         u8,
	pub open:            u8,
	pub binary:          u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellOptions {
	pub session_env:     *const OmpEnvVar,
	pub session_env_len: usize,
	pub snapshot_path:   *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellRunOptions {
	pub command:      *const c_char,
	pub cwd:          *const c_char,
	pub env:          *const OmpEnvVar,
	pub env_len:      usize,
	pub timeout_ms:   u32,
	pub observe_jobs: u8,
	pub job_limit:    u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellResult {
	pub has_exit_code: u8,
	pub exit_code:     i32,
	pub cancelled:     u8,
	pub timed_out:     u8,
	pub exited:        u8,
	pub moved_cwd:     u8,
	pub errexit:       u8,
	pub working_dir:   *mut c_char,
	pub jobs:          *mut OmpShellJobInfo,
	pub jobs_len:      usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_options_init(options: *mut OmpShellOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_run_options_init(options: *mut OmpShellRunOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_result_free(result: *mut OmpShellResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_job_infos(result.jobs, result.jobs_len);
	free_c_string(result.working_dir);
	unsafe { ptr::write(result, mem::zeroed()) };
}

fn free_job_infos(infos: *mut OmpShellJobInfo, len: usize) {
	if infos.is_null() || len == 0 {
		return;
	}
	let entries = unsafe { &mut *ptr::slice_from_raw_parts_mut(infos, len) };
	for entry in entries {
		free_c_string(entry.command);
	}
	free_boxed_slice(infos, len);
}

fn free_job_exit_fields(exit: &mut OmpShellJobExit) {
	free_c_string(exit.signal);
	exit.signal = ptr::null_mut();
}

fn system_time_to_ms(time: SystemTime) -> i64 {
	match time.duration_since(UNIX_EPOCH) {
		Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
		Err(error) => -i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX),
	}
}

fn job_infos_to_raw(infos: Vec<omp_shell::units::UnitInfo>) -> (*mut OmpShellJobInfo, usize) {
	let converted = infos
		.into_iter()
		.map(|info| OmpShellJobInfo {
			token:         info.token.0,
			has_parent:    u8::from(info.parent.is_some()),
			parent:        info.parent.map_or(0, |token| token.0),
			command:       to_c_string(&info.command),
			has_pid:       u8::from(info.pid.is_some()),
			pid:           info.pid.unwrap_or(0),
			has_number:    u8::from(info.number.is_some()),
			number:        info.number.unwrap_or(0),
			detached:      u8::from(info.detached),
			started_at_ms: system_time_to_ms(info.started_at),
		})
		.collect();
	vec_into_raw(converted)
}

fn empty_job_exit() -> OmpShellJobExit {
	OmpShellJobExit {
		settled:     0,
		kind:        0,
		has_status:  0,
		status:      0,
		signal:      ptr::null_mut(),
		ended_at_ms: 0,
	}
}

fn unit_exit_to_raw(exit: &omp_shell::units::UnitExit) -> OmpShellJobExit {
	use omp_shell::units::UnitExitKind;
	OmpShellJobExit {
		settled:     1,
		kind:        match exit.kind {
			UnitExitKind::Exited => 1,
			UnitExitKind::Signaled => 2,
			UnitExitKind::Cancelled => 3,
			UnitExitKind::Lost => 4,
		},
		has_status:  u8::from(exit.status.is_some()),
		status:      exit.status.unwrap_or(0),
		signal:      exit
			.signal
			.as_ref()
			.map_or(ptr::null_mut(), |signal| to_c_string(&signal.to_string())),
		ended_at_ms: system_time_to_ms(exit.ended_at),
	}
}

fn deliver_job_event(event: omp_shell::units::UnitEvent, slot: JobListenerSlot) {
	use omp_shell::units::UnitEvent;
	let userdata = slot.userdata as *mut c_void;
	match event {
		UnitEvent::Settled { token, exit, children } => {
			let mut exit_raw = unit_exit_to_raw(&exit);
			let (children_ptr, children_len) = job_infos_to_raw(children);
			let event = OmpShellJobEvent {
				token: token.0,
				kind: 1,
				exit: exit_raw,
				children: children_ptr,
				children_len,
				stream: 0,
				lines: 0,
				modified_ms: 0,
			};
			(slot.callback)(&event, userdata);
			free_job_exit_fields(&mut exit_raw);
			free_job_infos(children_ptr, children_len);
		},
		UnitEvent::Output { token, stream, lines, modified } => {
			let event = OmpShellJobEvent {
				token: token.0,
				kind: 2,
				exit: empty_job_exit(),
				children: ptr::null_mut(),
				children_len: 0,
				stream,
				lines,
				modified_ms: system_time_to_ms(modified),
			};
			(slot.callback)(&event, userdata);
		},
	}
}

fn wrap_shell(inner: omp_shell::Shell) -> OmpShell {
	let jobs = Arc::new(JobState::default());
	let listener_jobs = Arc::clone(&jobs);
	inner.set_job_listener(Some(Arc::new(move |event| {
		if let Some(slot) = listener_jobs.listener() {
			deliver_job_event(event, slot);
		}
		listener_jobs.notify();
	})));
	OmpShell { inner, jobs }
}

fn parse_shell_options(
	options: *const OmpShellOptions,
) -> Result<omp_shell::ShellOptions, FfiError> {
	let (session_env, snapshot_path) = if options.is_null() {
		(None, None)
	} else {
		let options = unsafe { &*options };
		let session_env = parse_env(options.session_env, options.session_env_len)?;
		let snapshot_path = parse_optional_cstr(options.snapshot_path, "snapshot_path")?;
		(session_env, snapshot_path)
	};
	Ok(omp_shell::ShellOptions {
		session_env,
		snapshot_path,
		minimizer: None,
		filesystem: omp_vfs::Fs::native(),
		extras: None,
	})
}

struct ParsedShellRun {
	command:      String,
	cwd:          Option<String>,
	env:          Option<HashMap<String, String>>,
	timeout_ms:   Option<u32>,
	observe_jobs: bool,
	job_limit:    Option<u32>,
}

fn parse_shell_run_options(options: *const OmpShellRunOptions) -> Result<ParsedShellRun, FfiError> {
	if options.is_null() {
		return Err(invalid("run options is null"));
	}
	let options = unsafe { &*options };
	let command = parse_required_cstr(options.command, "command")?;
	let cwd = parse_optional_cstr(options.cwd, "cwd")?;
	let env = parse_env(options.env, options.env_len)?;
	let timeout_ms = (options.timeout_ms != 0).then_some(options.timeout_ms);
	let job_limit = (options.job_limit != 0).then_some(options.job_limit);
	Ok(ParsedShellRun {
		command,
		cwd,
		env,
		timeout_ms,
		observe_jobs: options.observe_jobs != 0,
		job_limit,
	})
}

fn shell_result_to_raw(result: omp_shell::ShellRunResult) -> OmpShellResult {
	let (jobs, jobs_len) = job_infos_to_raw(result.jobs);
	OmpShellResult {
		has_exit_code: u8::from(result.exit_code.is_some()),
		exit_code: result.exit_code.unwrap_or(0),
		cancelled: u8::from(result.cancelled),
		timed_out: u8::from(result.timed_out),
		exited: u8::from(result.exited),
		moved_cwd: u8::from(result.moved_cwd),
		errexit: u8::from(result.errexit),
		working_dir: result
			.working_dir
			.as_deref()
			.map_or(ptr::null_mut(), to_c_string),
		jobs,
		jobs_len,
	}
}

async fn forward_shell_output<F>(
	run_future: F,
	rx: flume::Receiver<String>,
	on_chunk: OmpChunkCallback,
	userdata: *mut c_void,
) -> anyhow::Result<omp_shell::ShellRunResult>
where
	F: Future<Output = anyhow::Result<omp_shell::ShellRunResult>>,
{
	let forward = async {
		while let Ok(chunk) = rx.recv_async().await {
			if let Some(callback) = on_chunk {
				callback(chunk.as_ptr().cast::<c_char>(), chunk.len(), userdata);
			}
		}
	};
	let (result, ()) = tokio::join!(run_future, forward);
	result
}

fn spawn_cancel_watcher(
	cancel: Option<Arc<CancelState>>,
	abort: omp_shell::cancel::AbortToken,
) -> Option<tokio::task::JoinHandle<()>> {
	let cancel = cancel?;
	Some(tokio::spawn(async move {
		cancel.wait().await;
		abort.abort(omp_shell::cancel::AbortReason::User);
	}))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_new(
	options: *const OmpShellOptions,
	error: *mut OmpError,
) -> *mut OmpShell {
	let result = with_error(error, || {
		let options = parse_shell_options(options)?;
		Ok(Box::new(wrap_shell(omp_shell::Shell::new(Some(options)))))
	});
	result.map_or(ptr::null_mut(), Box::into_raw)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_free(shell: *mut OmpShell) {
	if !shell.is_null() {
		unsafe { drop(Box::from_raw(shell)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_fork(shell: *const OmpShell) -> *mut OmpShell {
	if shell.is_null() {
		return ptr::null_mut();
	}
	let fork = unsafe { (*shell).inner.fork() };
	Box::into_raw(Box::new(wrap_shell(fork)))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_adopt(shell: *mut OmpShell, fork: *const OmpShell) -> u8 {
	if shell.is_null() || fork.is_null() {
		return 0;
	}
	u8::from(unsafe { (*shell).inner.adopt(&(*fork).inner) })
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_run(
	shell: *mut OmpShell,
	options: *const OmpShellRunOptions,
	on_chunk: OmpChunkCallback,
	userdata: *mut c_void,
	cancel: *const OmpCancel,
	result: *mut OmpShellResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		write_zeroed(result)?;
		let parsed = parse_shell_run_options(options)?;
		let shell = unsafe { &(*shell).inner };
		let cancel = cancel_state(cancel);
		let run_result = runtime().block_on(async move {
			let (tx, rx) = flume::bounded::<String>(64);
			let mut cancel_token = omp_shell::cancel::CancelToken::new(parsed.timeout_ms);
			let abort_token = cancel_token.emplace_abort_token();
			let watcher = spawn_cancel_watcher(cancel, abort_token);
			let run_options = omp_shell::ShellRunOptions {
				observe_jobs: parsed.observe_jobs,
				job_limit:    parsed.job_limit,
				command:      parsed.command,
				cwd:          parsed.cwd,
				env:          parsed.env,
				timeout_ms:   parsed.timeout_ms,
				filesystem:   None,
				pipe_taps:    None,
				trace:        None,
				speech:       None,
				commands:     None,
			};
			let run_future = shell.run(run_options, Some(tx), cancel_token);
			let outcome = forward_shell_output(run_future, rx, on_chunk, userdata).await;
			if let Some(watcher) = watcher {
				watcher.abort();
			}
			outcome
		});
		let run_result =
			run_result.map_err(|error| FfiError::new(OMP_ERR_SHELL, error.to_string()))?;
		let converted = shell_result_to_raw(run_result);
		unsafe { ptr::write(result, converted) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_execute(
	shell_options: *const OmpShellOptions,
	run_options: *const OmpShellRunOptions,
	on_chunk: OmpChunkCallback,
	userdata: *mut c_void,
	cancel: *const OmpCancel,
	result: *mut OmpShellResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let shell_options = parse_shell_options(shell_options)?;
		let parsed = parse_shell_run_options(run_options)?;
		let cancel = cancel_state(cancel);
		let run_result = runtime().block_on(async move {
			let (tx, rx) = flume::bounded::<String>(64);
			let mut cancel_token = omp_shell::cancel::CancelToken::new(parsed.timeout_ms);
			let abort_token = cancel_token.emplace_abort_token();
			let watcher = spawn_cancel_watcher(cancel, abort_token);
			let options = omp_shell::ShellExecuteOptions {
				command:       parsed.command,
				cwd:           parsed.cwd,
				env:           parsed.env,
				session_env:   shell_options.session_env,
				timeout_ms:    parsed.timeout_ms,
				snapshot_path: shell_options.snapshot_path,
				minimizer:     None,
				filesystem:    shell_options.filesystem,
				extras:        Some(tokio::runtime::Handle::current()),
			};
			let run_future = omp_shell::execute_shell(options, Some(tx), cancel_token);
			let outcome = forward_shell_output(run_future, rx, on_chunk, userdata).await;
			if let Some(watcher) = watcher {
				watcher.abort();
			}
			outcome
		});
		let run_result =
			run_result.map_err(|error| FfiError::new(OMP_ERR_SHELL, error.to_string()))?;
		let converted = shell_result_to_raw(run_result);
		unsafe { ptr::write(result, converted) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_abort(shell: *mut OmpShell, error: *mut OmpError) -> i32 {
	status(error, || {
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		let shell = unsafe { &(*shell).inner };
		runtime().block_on(shell.abort());
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Shell background jobs (`wait` backing subset)
// ---------------------------------------------------------------------------

fn to_c_string_array(values: Vec<String>) -> (*mut *mut c_char, usize) {
	let converted = values.iter().map(|value| to_c_string(value)).collect();
	vec_into_raw(converted)
}

fn free_c_string_array(ptr: *mut *mut c_char, len: usize) {
	if ptr.is_null() || len == 0 {
		return;
	}
	let entries = unsafe { &mut *ptr::slice_from_raw_parts_mut(ptr, len) };
	for entry in entries {
		free_c_string(*entry);
	}
	free_boxed_slice(ptr, len);
}

fn job_token(token: u64) -> omp_shell::bash::JobToken {
	omp_shell::bash::JobToken(token)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_set_job_listener(
	shell: *mut OmpShell,
	callback: OmpJobEventCallback,
	userdata: *mut c_void,
) {
	if shell.is_null() {
		return;
	}
	let jobs = unsafe { &(*shell).jobs };
	jobs.set_listener(
		callback.map(|callback| JobListenerSlot { callback, userdata: userdata as usize }),
	);
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_watch_job_output(shell: *mut OmpShell, token: u64, on: u8) {
	if shell.is_null() {
		return;
	}
	unsafe { (*shell).inner.watch_job_output(job_token(token), on != 0) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_cancel_job(shell: *mut OmpShell, token: u64) -> u8 {
	if shell.is_null() {
		return 0;
	}
	u8::from(unsafe { (*shell).inner.cancel_job(job_token(token)) })
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_release_job(shell: *mut OmpShell, token: u64) {
	if shell.is_null() {
		return;
	}
	unsafe { (*shell).inner.release_job(job_token(token)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_live_background_job_count(shell: *const OmpShell) -> u32 {
	if shell.is_null() {
		return 0;
	}
	runtime().block_on(unsafe { (*shell).inner.live_background_job_count() })
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_exit_free(result: *mut OmpShellJobExit) {
	if result.is_null() {
		return;
	}
	let mut exit = unsafe { *result };
	free_job_exit_fields(&mut exit);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_get_exit(
	shell: *mut OmpShell,
	token: u64,
	result: *mut OmpShellJobExit,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		write_zeroed(result)?;
		let shell = unsafe { &(*shell).inner };
		if let Some(exit) = shell.job_exit(job_token(token)) {
			unsafe { ptr::write(result, unit_exit_to_raw(&exit)) };
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_wait(
	shell: *mut OmpShell,
	token: u64,
	timeout_ms: u32,
	cancel: *const OmpCancel,
	result: *mut OmpShellJobExit,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		write_zeroed(result)?;
		let shell = unsafe { &*shell };
		let cancel = cancel_state(cancel);
		let deadline =
			(timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(u64::from(timeout_ms)));
		loop {
			let guard = shell
				.jobs
				.lock
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if let Some(exit) = shell.inner.job_exit(job_token(token)) {
				unsafe { ptr::write(result, unit_exit_to_raw(&exit)) };
				return Ok(());
			}
			if cancel.as_ref().is_some_and(|state| state.is_aborted()) {
				return Err(FfiError::new(OMP_ERR_CANCELLED, "job wait cancelled"));
			}
			let now = Instant::now();
			let wait = match deadline {
				Some(deadline) => {
					if now >= deadline {
						return Err(FfiError::new(OMP_ERR_TIMEOUT, "job wait timed out"));
					}
					deadline
						.saturating_duration_since(now)
						.min(Duration::from_millis(25))
				},
				None => Duration::from_millis(25),
			};
			let _ = shell
				.jobs
				.cv
				.wait_timeout(guard, wait)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_lines_free(result: *mut OmpShellJobLines) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_c_string_array(result.lines, result.lines_len);
	free_boxed_slice(result.clipped, result.clipped_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_read_output(
	shell: *mut OmpShell,
	token: u64,
	stream_id: u32,
	from_line: u64,
	max_lines: u32,
	newest: u8,
	max_line_bytes: u32,
	result: *mut OmpShellJobLines,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		write_zeroed(result)?;
		let shell = unsafe { &(*shell).inner };
		let Some(taps) = shell.job_streams(job_token(token)) else {
			return Ok(());
		};
		let Some(lines) =
			taps.read_lines(stream_id, from_line, max_lines, newest != 0, max_line_bytes)
		else {
			return Ok(());
		};
		let id = lines.id;
		let from = lines.from;
		let first_kept_line = lines.first_kept_line;
		let total = lines.total;
		let partial = lines.partial;
		let open = lines.open;
		let binary = lines.binary;
		let (lines_ptr, lines_len) = to_c_string_array(lines.lines);
		let (clipped_ptr, clipped_len) = vec_into_raw(lines.clipped);
		unsafe {
			ptr::write(result, OmpShellJobLines {
				found: 1,
				id,
				from,
				lines: lines_ptr,
				lines_len,
				clipped: clipped_ptr,
				clipped_len,
				first_kept_line,
				total,
				partial: u8::from(partial),
				open: u8::from(open),
				binary: u8::from(binary),
			});
		}
		Ok(())
	})
}
