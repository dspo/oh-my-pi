//! Grep tool backends over `omp-xfs`.

use std::{ffi::c_char, mem, path::Path, ptr, sync::Arc};

use super::*;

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
