//! ast-grep structural search/rewrite over `omp-ast`.

use std::{ffi::c_char, mem, path::Path, ptr};

use omp_ast::{
	ops,
	search::{self, MatchStrictness},
};
use omp_xfs::glob::Selector;

use super::{
	FfiError, OMP_ERR_IO, OMP_ERR_OTHER, OmpCancel, OmpError, cancel_state, cancellable,
	free_boxed_slice, free_c_string, invalid, parse_optional_cstr, parse_required_cstr,
	parse_string_array, runtime, status, to_c_string, vec_into_raw, write_zeroed,
};

/// One meta-variable capture (`$NAME` or `$$$NAME`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstMeta {
	pub key:   *mut c_char,
	pub value: *mut c_char,
}

/// One AST match.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstMatch {
	pub path:         *mut c_char,
	pub text:         *mut c_char,
	pub byte_start:   u32,
	pub byte_end:     u32,
	pub start_line:   u32,
	pub start_column: u32,
	pub end_line:     u32,
	pub end_column:   u32,
	pub meta:         *mut OmpAstMeta,
	pub meta_len:     usize,
}

/// Options for `omp_ast_grep`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstGrepOptions {
	pub patterns:     *const *const c_char,
	pub patterns_len: usize,
	pub lang:         *const c_char,
	pub path:         *const c_char,
	pub glob:         *const c_char,
	pub selector:     *const c_char,
	pub strictness:   u32,
	pub limit:        u32,
	pub offset:       u32,
	pub include_meta: u8,
	pub timeout_ms:   u32,
}

/// Result of `omp_ast_grep`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstGrepResult {
	pub matches:              *mut OmpAstMatch,
	pub matches_len:          usize,
	pub total_matches:        u64,
	pub files_with_matches:   u64,
	pub files_searched:       u64,
	pub limit_reached:        u8,
	pub parse_errors:         *mut *mut c_char,
	pub parse_errors_len:     usize,
	pub missing_grammars:     *mut *mut c_char,
	pub missing_grammars_len: usize,
}

/// One pattern -> replacement rule.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstRewrite {
	pub pattern:     *const c_char,
	pub replacement: *const c_char,
}

/// Options for `omp_ast_edit`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstEditOptions {
	pub rewrites:            *const OmpAstRewrite,
	pub rewrites_len:        usize,
	pub lang:                *const c_char,
	pub path:                *const c_char,
	pub glob:                *const c_char,
	pub selector:            *const c_char,
	pub strictness:          u32,
	pub dry_run:             u8,
	pub max_replacements:    u32,
	pub max_files:           u32,
	pub fail_on_parse_error: u8,
	pub timeout_ms:          u32,
}

/// One textual replacement applied to a file.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstReplaceChange {
	pub path:           *mut c_char,
	pub before:         *mut c_char,
	pub after:          *mut c_char,
	pub byte_start:     u32,
	pub byte_end:       u32,
	pub deleted_length: u32,
	pub start_line:     u32,
	pub start_column:   u32,
	pub end_line:       u32,
	pub end_column:     u32,
}

/// Replacement count per file.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstFileChange {
	pub path:  *mut c_char,
	pub count: u64,
}

/// Result of `omp_ast_edit`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstEditResult {
	pub changes:              *mut OmpAstReplaceChange,
	pub changes_len:          usize,
	pub file_changes:         *mut OmpAstFileChange,
	pub file_changes_len:     usize,
	pub total_replacements:   u64,
	pub files_touched:        u64,
	pub files_searched:       u64,
	pub applied:              u8,
	pub limit_reached:        u8,
	pub parse_errors:         *mut *mut c_char,
	pub parse_errors_len:     usize,
	pub missing_grammars:     *mut *mut c_char,
	pub missing_grammars_len: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_grep_options_init(options: *mut OmpAstGrepOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.strictness = 1;
	options.limit = 50;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_edit_options_init(options: *mut OmpAstEditOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.strictness = 1;
	options.dry_run = 1;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_grep_result_free(result: *mut OmpAstGrepResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if !result.matches.is_null() && result.matches_len > 0 {
		let matches =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.matches, result.matches_len) };
		for matched in matches {
			free_c_string(matched.path);
			free_c_string(matched.text);
			free_ast_meta(matched.meta, matched.meta_len);
		}
		free_boxed_slice(result.matches, result.matches_len);
	}
	free_raw_strings(result.parse_errors, result.parse_errors_len);
	free_raw_strings(result.missing_grammars, result.missing_grammars_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_edit_result_free(result: *mut OmpAstEditResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if !result.changes.is_null() && result.changes_len > 0 {
		let changes =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.changes, result.changes_len) };
		for change in changes {
			free_c_string(change.path);
			free_c_string(change.before);
			free_c_string(change.after);
		}
		free_boxed_slice(result.changes, result.changes_len);
	}
	if !result.file_changes.is_null() && result.file_changes_len > 0 {
		let file_changes = unsafe {
			&mut *ptr::slice_from_raw_parts_mut(result.file_changes, result.file_changes_len)
		};
		for change in file_changes {
			free_c_string(change.path);
		}
		free_boxed_slice(result.file_changes, result.file_changes_len);
	}
	free_raw_strings(result.parse_errors, result.parse_errors_len);
	free_raw_strings(result.missing_grammars, result.missing_grammars_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

fn free_ast_meta(meta: *mut OmpAstMeta, len: usize) {
	if meta.is_null() || len == 0 {
		return;
	}
	let entries = unsafe { &mut *ptr::slice_from_raw_parts_mut(meta, len) };
	for entry in entries {
		free_c_string(entry.key);
		free_c_string(entry.value);
	}
	free_boxed_slice(meta, len);
}

fn free_raw_strings(ptr: *mut *mut c_char, len: usize) {
	if ptr.is_null() || len == 0 {
		return;
	}
	let entries = unsafe { &mut *ptr::slice_from_raw_parts_mut(ptr, len) };
	for entry in entries {
		free_c_string(*entry);
	}
	free_boxed_slice(ptr, len);
}

fn raw_strings(values: Vec<String>) -> (*mut *mut c_char, usize) {
	let converted = values.iter().map(|value| to_c_string(value)).collect();
	vec_into_raw(converted)
}

fn parse_strictness(value: u32) -> Result<MatchStrictness, FfiError> {
	match value {
		0 => Ok(MatchStrictness::Cst),
		1 => Ok(MatchStrictness::Smart),
		2 => Ok(MatchStrictness::Ast),
		3 => Ok(MatchStrictness::Relaxed),
		4 => Ok(MatchStrictness::Signature),
		5 => Ok(MatchStrictness::Template),
		other => Err(invalid(format!("unknown ast strictness {other}"))),
	}
}

fn map_ast_error(error: search::Error) -> FfiError {
	match error {
		search::Error::Stopped => FfiError::new(OMP_ERR_OTHER, "ast search stopped"),
		search::Error::Root { path, error } => {
			FfiError::new(OMP_ERR_IO, format!("{}: {error}", path.display()))
		},
		search::Error::Invalid(reason) => FfiError::new(OMP_ERR_OTHER, reason),
	}
}

fn normalize_patterns(patterns: Vec<String>) -> Result<Vec<String>, FfiError> {
	let mut normalized = Vec::new();
	for raw in patterns {
		let pattern = raw.trim();
		if pattern.is_empty() || normalized.iter().any(|known: &String| known == pattern) {
			continue;
		}
		normalized.push(pattern.to_owned());
	}
	if normalized.is_empty() {
		return Err(invalid("patterns must include at least one non-empty pattern"));
	}
	Ok(normalized)
}

fn ast_match_to_raw(display: &str, matched: search::Match) -> OmpAstMatch {
	let search::Match { span, text, captures } = matched;
	let mut meta = Vec::new();
	if let Some(captures) = captures {
		for (key, capture) in captures.single {
			meta.push(OmpAstMeta { key: to_c_string(&key), value: to_c_string(&capture.text) });
		}
		for (key, captures) in captures.multi {
			let texts: Vec<_> = captures.into_iter().map(|capture| capture.text).collect();
			meta.push(OmpAstMeta {
				key:   to_c_string(&key),
				value: to_c_string(&format!("[{}]", texts.join(", "))),
			});
		}
	}
	let (meta, meta_len) = vec_into_raw(meta);
	OmpAstMatch {
		path: to_c_string(display),
		text: to_c_string(&text),
		byte_start: u32::try_from(span.start).unwrap_or(u32::MAX),
		byte_end: u32::try_from(span.end).unwrap_or(u32::MAX),
		start_line: u32::try_from(span.start_pos.line.saturating_add(1)).unwrap_or(u32::MAX),
		start_column: u32::try_from(span.start_pos.column.saturating_add(1)).unwrap_or(u32::MAX),
		end_line: u32::try_from(span.end_pos.line.saturating_add(1)).unwrap_or(u32::MAX),
		end_column: u32::try_from(span.end_pos.column.saturating_add(1)).unwrap_or(u32::MAX),
		meta,
		meta_len,
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_grep(
	options: *const OmpAstGrepOptions,
	cancel: *const OmpCancel,
	result: *mut OmpAstGrepResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let patterns = normalize_patterns(parse_string_array(
			options.patterns,
			options.patterns_len,
			"patterns",
		)?)?;
		let lang = parse_optional_cstr(options.lang, "lang")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let path = parse_optional_cstr(options.path, "path")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty())
			.unwrap_or_else(|| ".".to_owned());
		let glob = parse_optional_cstr(options.glob, "glob")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let selector = parse_optional_cstr(options.selector, "selector")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let strictness = parse_strictness(options.strictness)?;
		let limit = usize::try_from(if options.limit == 0 {
			50
		} else {
			options.limit
		})
		.unwrap_or(50);
		let offset = usize::try_from(options.offset).unwrap_or(usize::MAX);
		let include_meta = options.include_meta != 0;
		let root = omp_xfs::fs::absolute(Path::new(&path))
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("failed to resolve path: {err}")))?;
		let include = glob
			.as_deref()
			.map(|glob| Selector::scope(glob, false))
			.transpose()
			.map_err(|err| {
				FfiError::new(super::OMP_ERR_PATTERN, format!("invalid glob pattern: {err}"))
			})?;
		let resolved_lang = lang
			.as_deref()
			.map(ops::resolve_supported_lang)
			.transpose()
			.map_err(|err| FfiError::new(OMP_ERR_OTHER, err.to_string()))?;
		let discover = search::Discover {
			node_modules: include
				.as_ref()
				.is_some_and(Selector::mentions_node_modules),
			include,
			hidden: true,
			gitignore: true,
			lang: resolved_lang,
			..Default::default()
		};
		let cancel = cancel_state(cancel);
		let timeout_ms = options.timeout_ms;
		let vfs = omp_vfs::Fs::native();
		let found = runtime().block_on(cancellable(
			async move {
				let candidates = search::discover(&vfs, &root, &discover)
					.await
					.map_err(map_ast_error)?;
				let query = search::Query {
					patterns: &patterns,
					lang: lang.as_deref(),
					selector: selector.as_deref(),
					strictness,
					captures: include_meta,
				};
				search::find_page(&vfs, candidates, &query, search::Page { offset, limit })
					.await
					.map_err(map_ast_error)
			},
			cancel,
			timeout_ms,
		))?;
		let total_matches = found.total_matches as u64;
		let files_with_matches = found.files_with_matches as u64;
		let files_searched = found.report.files_searched as u64;
		let limit_reached = found.limit_reached;
		let mut matches: Vec<OmpAstMatch> = found
			.hits
			.into_iter()
			.map(|hit| ast_match_to_raw(&hit.display, hit.matched))
			.collect();
		let parse_errors = found.report.warnings;
		let missing: Vec<String> = found
			.report
			.missing_grammars
			.into_iter()
			.map(str::to_owned)
			.collect();
		let (matches_ptr, matches_len) = {
			let m = std::mem::take(&mut matches);
			vec_into_raw(m)
		};
		let (parse_errors, parse_errors_len) = raw_strings(parse_errors);
		let (missing_grammars, missing_grammars_len) = raw_strings(missing);
		unsafe {
			ptr::write(result, OmpAstGrepResult {
				matches: matches_ptr,
				matches_len,
				total_matches,
				files_with_matches,
				files_searched,
				limit_reached: u8::from(limit_reached),
				parse_errors,
				parse_errors_len,
				missing_grammars,
				missing_grammars_len,
			});
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_edit(
	options: *const OmpAstEditOptions,
	cancel: *const OmpCancel,
	result: *mut OmpAstEditResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		if options.rewrites_len == 0 {
			return Err(invalid("rewrites must include at least one pattern->replacement rule"));
		}
		if options.rewrites.is_null() {
			return Err(invalid("rewrites is null"));
		}
		let entries = unsafe { std::slice::from_raw_parts(options.rewrites, options.rewrites_len) };
		let mut rules = Vec::with_capacity(entries.len());
		for (index, entry) in entries.iter().enumerate() {
			let pattern = parse_required_cstr(entry.pattern, &format!("rewrites[{index}].pattern"))?;
			if pattern.is_empty() {
				return Err(invalid(format!("rewrites[{index}].pattern must not be empty")));
			}
			let replacement =
				parse_required_cstr(entry.replacement, &format!("rewrites[{index}].replacement"))?;
			rules.push((pattern, replacement));
		}
		rules.sort_by(|left, right| left.0.cmp(&right.0));
		let lang = parse_optional_cstr(options.lang, "lang")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let path = parse_optional_cstr(options.path, "path")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty())
			.unwrap_or_else(|| ".".to_owned());
		let glob = parse_optional_cstr(options.glob, "glob")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let selector = parse_optional_cstr(options.selector, "selector")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let strictness = parse_strictness(options.strictness)?;
		let dry_run = options.dry_run != 0;
		let max_replacements = if options.max_replacements == 0 {
			usize::MAX
		} else {
			options.max_replacements as usize
		};
		let max_files = if options.max_files == 0 {
			usize::MAX
		} else {
			options.max_files as usize
		};
		let fail_on_parse_error = options.fail_on_parse_error != 0;
		let root = omp_xfs::fs::absolute(Path::new(&path))
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("failed to resolve path: {err}")))?;
		let include = glob
			.as_deref()
			.map(|glob| Selector::scope(glob, false))
			.transpose()
			.map_err(|err| {
				FfiError::new(super::OMP_ERR_PATTERN, format!("invalid glob pattern: {err}"))
			})?;
		let resolved_lang = lang
			.as_deref()
			.map(ops::resolve_supported_lang)
			.transpose()
			.map_err(|err| FfiError::new(OMP_ERR_OTHER, err.to_string()))?;
		let discover = search::Discover {
			node_modules: include
				.as_ref()
				.is_some_and(Selector::mentions_node_modules),
			include,
			hidden: true,
			gitignore: true,
			lang: resolved_lang,
			..Default::default()
		};
		let cancel = cancel_state(cancel);
		let timeout_ms = options.timeout_ms;
		let vfs = omp_vfs::Fs::native();
		let edited = runtime().block_on(cancellable(
			async move {
				let candidates = search::discover(&vfs, &root, &discover)
					.await
					.map_err(map_ast_error)?;
				if resolved_lang.is_none() && candidates.is_empty() {
					return Err(FfiError::new(
						OMP_ERR_OTHER,
						"ast_edit found no supported source files for the given path/glob",
					));
				}
				let rewrite = search::Rewrite {
					rules: &rules,
					lang: lang.as_deref(),
					selector: selector.as_deref(),
					strictness,
					max_replacements,
					max_files,
					fail_on_parse_error,
					skip_overlaps: false,
					mode: if dry_run {
						search::Mode::Preview
					} else {
						search::Mode::Write
					},
				};
				search::rewrite(&vfs, candidates, &rewrite)
					.await
					.map_err(map_ast_error)
			},
			cancel,
			timeout_ms,
		))?;
		let mut changes = Vec::new();
		let mut file_changes = Vec::new();
		for file in edited.files {
			file_changes.push(OmpAstFileChange {
				path:  to_c_string(&file.display),
				count: file.changes.len() as u64,
			});
			for change in file.changes {
				changes.push(OmpAstReplaceChange {
					path:           to_c_string(&file.display),
					before:         to_c_string(&change.before),
					after:          to_c_string(&change.after),
					byte_start:     u32::try_from(change.span.start).unwrap_or(u32::MAX),
					byte_end:       u32::try_from(change.span.end).unwrap_or(u32::MAX),
					deleted_length: u32::try_from(change.deleted_length).unwrap_or(u32::MAX),
					start_line:     u32::try_from(change.span.start_pos.line.saturating_add(1))
						.unwrap_or(u32::MAX),
					start_column:   u32::try_from(change.span.start_pos.column.saturating_add(1))
						.unwrap_or(u32::MAX),
					end_line:       u32::try_from(change.span.end_pos.line.saturating_add(1))
						.unwrap_or(u32::MAX),
					end_column:     u32::try_from(change.span.end_pos.column.saturating_add(1))
						.unwrap_or(u32::MAX),
				});
			}
		}
		let total_replacements = changes.len() as u64;
		let files_touched = file_changes.len() as u64;
		let files_searched = edited.report.files_searched as u64;
		let limit_reached = edited.limit_reached;
		let parse_errors = edited.report.warnings;
		let missing: Vec<String> = edited
			.report
			.missing_grammars
			.into_iter()
			.map(str::to_owned)
			.collect();
		let (changes_ptr, changes_len) = vec_into_raw(changes);
		let (file_changes_ptr, file_changes_len) = vec_into_raw(file_changes);
		let (parse_errors, parse_errors_len) = raw_strings(parse_errors);
		let (missing_grammars, missing_grammars_len) = raw_strings(missing);
		unsafe {
			ptr::write(result, OmpAstEditResult {
				changes: changes_ptr,
				changes_len,
				file_changes: file_changes_ptr,
				file_changes_len,
				total_replacements,
				files_touched,
				files_searched,
				applied: u8::from(!dry_run),
				limit_reached: u8::from(limit_reached),
				parse_errors,
				parse_errors_len,
				missing_grammars,
				missing_grammars_len,
			});
		}
		Ok(())
	})
}

/// Options for the in-memory `omp_ast_match` search.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstMatchOptions {
	pub source:       *const c_char,
	pub lang:         *const c_char,
	pub patterns:     *const *const c_char,
	pub patterns_len: usize,
	pub selector:     *const c_char,
	pub strictness:   u32,
	pub limit:        u32,
	pub offset:       u32,
	pub include_meta: u8,
	pub timeout_ms:   u32,
}

/// Result of `omp_ast_match`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpAstMatchResult {
	pub matches:          *mut OmpAstMatch,
	pub matches_len:      usize,
	pub total_matches:    u64,
	pub limit_reached:    u8,
	pub parse_errors:     *mut *mut c_char,
	pub parse_errors_len: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_match_options_init(options: *mut OmpAstMatchOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.strictness = 1;
	options.limit = 50;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_match_result_free(result: *mut OmpAstMatchResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if !result.matches.is_null() && result.matches_len > 0 {
		let matches =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.matches, result.matches_len) };
		for matched in matches {
			free_c_string(matched.path);
			free_c_string(matched.text);
			free_ast_meta(matched.meta, matched.meta_len);
		}
		free_boxed_slice(result.matches, result.matches_len);
	}
	free_raw_strings(result.parse_errors, result.parse_errors_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_ast_match_source(
	options: *const OmpAstMatchOptions,
	cancel: *const OmpCancel,
	result: *mut OmpAstMatchResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let source = parse_required_cstr(options.source, "source")?;
		let lang = parse_required_cstr(options.lang, "lang")?;
		let patterns = normalize_patterns(parse_string_array(
			options.patterns,
			options.patterns_len,
			"patterns",
		)?)?;
		let selector = parse_optional_cstr(options.selector, "selector")?
			.map(|value| value.trim().to_owned())
			.filter(|value| !value.is_empty());
		let strictness = parse_strictness(options.strictness)?;
		let limit = usize::try_from(if options.limit == 0 {
			50
		} else {
			options.limit
		})
		.unwrap_or(50);
		let offset = usize::try_from(options.offset).unwrap_or(usize::MAX);
		let include_meta = options.include_meta != 0;
		let language = ops::resolve_supported_lang(&lang)
			.map_err(|err| FfiError::new(OMP_ERR_OTHER, err.to_string()))?;
		let timeout_ms = options.timeout_ms;
		let cancel = cancel_state(cancel);
		let found = runtime().block_on(async move {
			let token = tokio_util::sync::CancellationToken::new();
			let watcher = cancel.as_ref().map(|state| {
				let token = token.clone();
				let state = std::sync::Arc::clone(state);
				tokio::spawn(async move {
					state.wait().await;
					token.cancel();
				})
			});
			let worker_token = token.clone();
			let join = tokio::task::spawn_blocking(move || {
				let query = search::Query {
					patterns: &patterns,
					lang: None,
					selector: selector.as_deref(),
					strictness,
					captures: include_meta,
				};
				search::find_source(
					&source,
					language,
					&query,
					search::Page { offset, limit },
					&worker_token,
				)
			});
			let result = cancellable(
				async move {
					join
						.await
						.map_err(|err| {
							FfiError::new(OMP_ERR_OTHER, format!("ast_match task failed: {err}"))
						})?
						.map_err(map_ast_error)
				},
				cancel,
				timeout_ms,
			)
			.await;
			if let Some(watcher) = watcher {
				watcher.abort();
			}
			result
		})?;
		let total_matches = found.total_matches as u64;
		let limit_reached = found.limit_reached;
		let matches: Vec<OmpAstMatch> = found
			.matches
			.into_iter()
			.map(|matched| ast_match_to_raw("", matched))
			.collect();
		let (matches, matches_len) = vec_into_raw(matches);
		let (parse_errors, parse_errors_len) = raw_strings(found.warnings);
		unsafe {
			ptr::write(result, OmpAstMatchResult {
				matches,
				matches_len,
				total_matches,
				limit_reached: u8::from(limit_reached),
				parse_errors,
				parse_errors_len,
			});
		}
		Ok(())
	})
}
