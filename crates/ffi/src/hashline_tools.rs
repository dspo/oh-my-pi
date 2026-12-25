//! Complete hashline editing suite: helper APIs, persistent edit store,
//! preview, and apply.

use std::{
	collections::HashSet,
	ffi::c_char,
	io::Read as _,
	mem,
	path::{Path, PathBuf},
	ptr,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use omp_edit::{
	ApplyRequest, EditMode, EditStore, EditWriter, FileOpIntent, Location, PathPolicy, Resolved,
	Session, WriteRequest, WriteResponse,
	modes::{
		self,
		hashline::{format as hl_format, prefixes as hl_prefixes, tokenizer as hl_tokenizer},
	},
	path_policy::{RecoveryGlob, canonical_key},
	session::SessionConfig,
	store::file_hash,
	stream_json::snapshot_from_text,
	text::{normalize_to_lf, strip_bom},
};

use super::{
	FfiError, OMP_ERR_OTHER, OmpError, OmpStringList, OmpU32List, atomic_write_file,
	free_boxed_slice, free_c_string, free_string_list, invalid, parse_optional_cstr,
	parse_required_cstr, parse_string_array, runtime, status, string_list_from_vec, to_c_string,
	u32_list_from_vec, vec_into_raw, write_zeroed,
};

pub struct OmpEditStore {
	pub(crate) inner: EditStore,
}

/// One operation-shape count from `omp_hashline_count_ops`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlineOpCount {
	pub label: *mut c_char,
	pub count: u64,
}

/// Result of `omp_hashline_count_ops`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlineOpCountList {
	pub items: *mut OmpHashlineOpCount,
	pub len:   usize,
}

/// Options shared by hashline preview/apply.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlineOptions {
	pub cwd:                     *const c_char,
	pub home_dir:                *const c_char,
	pub enforce_seen_lines:      u8,
	pub max_columns:             u32,
	pub block_auto_generated:    u8,
	pub plan_active:             u8,
	pub plan_writable_roots:     *const *const c_char,
	pub plan_writable_roots_len: usize,
}

/// One previewed file from `omp_hashline_preview`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlinePreviewFile {
	pub path:                   *mut c_char,
	pub diff:                   *mut c_char,
	pub has_first_changed_line: u8,
	pub first_changed_line:     u32,
	pub error:                  *mut c_char,
	pub op:                     *mut c_char,
	pub rename:                 *mut c_char,
}

/// Result of `omp_hashline_preview`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlinePreviewResult {
	pub files: *mut OmpHashlinePreviewFile,
	pub len:   usize,
}

/// Per-file outcome of `omp_hashline_apply`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlineFileOutcome {
	pub path:                   *mut c_char,
	pub display_path:           *mut c_char,
	pub op:                     *mut c_char,
	pub move_to:                *mut c_char,
	pub diff:                   *mut c_char,
	pub has_first_changed_line: u8,
	pub first_changed_line:     u32,
	pub old_text:               *mut c_char,
	pub new_text:               *mut c_char,
	pub snapshots_pruned:       u8,
	pub diagnostics_json:       *mut c_char,
	pub warnings:               OmpStringList,
	pub text:                   *mut c_char,
	pub parse_regressed:        u8,
	pub rejection:              *mut c_char,
}

/// Whole-call result of `omp_hashline_apply`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpHashlineApplyResult {
	pub text:       *mut c_char,
	pub is_error:   u8,
	pub error_kind: *mut c_char,
	pub files:      *mut OmpHashlineFileOutcome,
	pub files_len:  usize,
}

struct NativeHashlineWriter;

fn edit_io_error(path: &Path, error: std::io::Error) -> omp_edit::EditError {
	omp_edit::EditError::Io { path: path.to_path_buf(), source: error }
}

#[async_trait::async_trait]
impl EditWriter for NativeHashlineWriter {
	async fn write(&self, request: WriteRequest) -> omp_edit::EditResult<WriteResponse> {
		use omp_edit::FileOp;
		match request.op {
			FileOp::Noop => Ok(WriteResponse::default()),
			FileOp::Delete => {
				if request.absolute.exists() {
					std::fs::remove_file(&request.absolute)
						.map_err(|error| edit_io_error(&request.absolute, error))?;
				}
				Ok(WriteResponse::default())
			},
			FileOp::Create | FileOp::Update => {
				let Some(content) = request.content else {
					return Ok(WriteResponse::default());
				};
				let target = request
					.move_to
					.clone()
					.unwrap_or_else(|| request.absolute.clone());
				atomic_write_file(&target, content.as_bytes(), true)
					.map_err(|error| edit_io_error(&target, error))?;
				if request.move_to.is_some() && request.absolute.exists() {
					std::fs::remove_file(&request.absolute)
						.map_err(|error| edit_io_error(&request.absolute, error))?;
				}
				Ok(WriteResponse { written: content, ..Default::default() })
			},
		}
	}
}

fn parse_u32_array(ptr: *const u32, len: usize) -> Result<Option<Vec<u32>>, FfiError> {
	if len == 0 {
		return Ok(None);
	}
	if ptr.is_null() {
		return Err(invalid(format!("seen_lines is null but its length is {len}")));
	}
	Ok(Some(unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()))
}

fn store_key(path: &str) -> Location {
	Location::Disk(canonical_key(Path::new(path)))
}

fn hash_helper(value: impl FnOnce() -> Result<String, FfiError>) -> *mut c_char {
	match value() {
		Ok(text) => to_c_string(&text),
		Err(_) => ptr::null_mut(),
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_options_init(options: *mut OmpHashlineOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.block_auto_generated = 1;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_new() -> *mut OmpEditStore {
	Box::into_raw(Box::new(OmpEditStore { inner: EditStore::new() }))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_new_with_limits(
	max_paths: usize,
	max_versions: usize,
	max_total_bytes: usize,
) -> *mut OmpEditStore {
	Box::into_raw(Box::new(OmpEditStore {
		inner: EditStore::with_limits(max_paths, max_versions, max_total_bytes),
	}))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_free(store: *mut OmpEditStore) {
	if !store.is_null() {
		unsafe { drop(Box::from_raw(store)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_record_snapshot(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	text: *const c_char,
	seen_lines: *const u32,
	seen_lines_len: usize,
) -> *mut c_char {
	hash_helper(|| {
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let text = parse_required_cstr(text, "text")?;
		let seen = parse_u32_array(seen_lines, seen_lines_len)?;
		let (_, body) = strip_bom(&text);
		let normalized = normalize_to_lf(body);
		let store = unsafe { &(*store).inner };
		let tag = store.record(&store_key(&path), &normalized, seen.as_deref());
		Ok(tag)
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_record_snapshot_file(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	seen_lines: *const u32,
	seen_lines_len: usize,
) -> *mut c_char {
	hash_helper(|| {
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let seen = parse_u32_array(seen_lines, seen_lines_len)?;
		let store = unsafe { &(*store).inner };
		let Some(tag) = store.record_file(Path::new(&path), seen.as_deref()) else {
			return Err(FfiError::new(OMP_ERR_OTHER, "snapshot unavailable"));
		};
		Ok(tag)
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_record_seen_lines(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	tag: *const c_char,
	lines: *const u32,
	lines_len: usize,
) {
	if store.is_null() {
		return;
	}
	let Ok(path) = parse_required_cstr(absolute_path, "absolute_path") else {
		return;
	};
	let Ok(tag) = parse_required_cstr(tag, "tag") else {
		return;
	};
	let lines = if lines.is_null() || lines_len == 0 {
		Vec::new()
	} else {
		unsafe { std::slice::from_raw_parts(lines, lines_len) }.to_vec()
	};
	unsafe {
		(*store)
			.inner
			.record_seen_lines(&store_key(&path), &tag, &lines)
	};
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_record_seen_lines_from_body(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	tag: *const c_char,
	body: *const c_char,
) {
	if store.is_null() {
		return;
	}
	let Ok(path) = parse_required_cstr(absolute_path, "absolute_path") else {
		return;
	};
	let Ok(tag) = parse_required_cstr(tag, "tag") else {
		return;
	};
	let Ok(body) = parse_required_cstr(body, "body") else {
		return;
	};
	let lines = omp_edit::store::seen_lines_from_body(&body);
	if !lines.is_empty() {
		unsafe {
			(*store)
				.inner
				.record_seen_lines(&store_key(&path), &tag, &lines)
		};
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_head_text(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
) -> *mut c_char {
	hash_helper(|| {
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let store = unsafe { &(*store).inner };
		store
			.head(&store_key(&path))
			.map(|snapshot| snapshot.text.to_string())
			.ok_or_else(|| FfiError::new(OMP_ERR_OTHER, "no snapshot"))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_head_hash(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
) -> *mut c_char {
	hash_helper(|| {
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let store = unsafe { &(*store).inner };
		store
			.head_hash(&store_key(&path))
			.ok_or_else(|| FfiError::new(OMP_ERR_OTHER, "no hash"))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_by_hash_text(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	hash: *const c_char,
) -> *mut c_char {
	hash_helper(|| {
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let hash = parse_required_cstr(hash, "hash")?;
		let store = unsafe { &(*store).inner };
		store
			.by_hash(&store_key(&path), &hash)
			.map(|snapshot| snapshot.text.to_string())
			.ok_or_else(|| FfiError::new(OMP_ERR_OTHER, "no snapshot"))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_seen_lines(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
	hash: *const c_char,
	result: *mut OmpU32List,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let path = parse_required_cstr(absolute_path, "absolute_path")?;
		let hash = parse_required_cstr(hash, "hash")?;
		let store = unsafe { &(*store).inner };
		let values = store
			.by_hash(&store_key(&path), &hash)
			.and_then(|snapshot| snapshot.seen_lines)
			.map(|lines| lines.iter().copied().collect::<Vec<_>>());
		if let Some(values) = values {
			unsafe { ptr::write(result, u32_list_from_vec(values)) };
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_invalidate(
	store: *mut OmpEditStore,
	absolute_path: *const c_char,
) {
	if store.is_null() {
		return;
	}
	if let Ok(path) = parse_required_cstr(absolute_path, "absolute_path") {
		unsafe { (*store).inner.invalidate(&store_key(&path)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_relocate(
	store: *mut OmpEditStore,
	from: *const c_char,
	to: *const c_char,
) {
	if store.is_null() {
		return;
	}
	let (Ok(from), Ok(to)) = (parse_required_cstr(from, "from"), parse_required_cstr(to, "to"))
	else {
		return;
	};
	unsafe { (*store).inner.relocate(&store_key(&from), &store_key(&to)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_clear(store: *mut OmpEditStore) {
	if !store.is_null() {
		unsafe { (*store).inner.clear() };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_store_close(store: *mut OmpEditStore) {
	if !store.is_null() {
		unsafe { (*store).inner.close() };
	}
}

// ---------------------------------------------------------------------------
// Hashline helper APIs
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_file_hash(text: *const c_char) -> *mut c_char {
	hash_helper(|| {
		let text = parse_required_cstr(text, "text")?;
		let (_, body) = strip_bom(&text);
		Ok(file_hash(&normalize_to_lf(body)))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_format_header(
	path: *const c_char,
	tag: *const c_char,
) -> *mut c_char {
	hash_helper(|| {
		let path = parse_required_cstr(path, "path")?;
		let tag = parse_required_cstr(tag, "tag")?;
		Ok(hl_format::format_hashline_header(&path, &tag))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_format_numbered_lines(
	text: *const c_char,
	start_line: u32,
) -> *mut c_char {
	hash_helper(|| {
		let text = parse_required_cstr(text, "text")?;
		Ok(hl_format::format_numbered_lines(&text, start_line))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_strip_one_prefix(line: *const c_char) -> *mut c_char {
	hash_helper(|| {
		let line = parse_required_cstr(line, "line")?;
		Ok(hl_prefixes::strip_one_leading_hashline_prefix(&line))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_strip_prefixes(
	lines: *const *const c_char,
	lines_len: usize,
	result: *mut OmpStringList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let values = parse_string_array(lines, lines_len, "lines")?;
		let stripped = hl_prefixes::strip_hashline_prefixes(&values);
		unsafe { ptr::write(result, string_list_from_vec(stripped)) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_strip_new_line_prefixes(
	lines: *const *const c_char,
	lines_len: usize,
	result: *mut OmpStringList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let values = parse_string_array(lines, lines_len, "lines")?;
		let stripped = hl_prefixes::strip_new_line_prefixes(&values);
		unsafe { ptr::write(result, string_list_from_vec(stripped)) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_split_addressable_lines(
	text: *const c_char,
	result: *mut OmpStringList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let text = parse_required_cstr(text, "text")?;
		let lines = hl_format::split_addressable_file_lines(&text)
			.into_iter()
			.map(str::to_owned)
			.collect();
		unsafe { ptr::write(result, string_list_from_vec(lines)) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_is_read_truncation_notice(line: *const c_char) -> u8 {
	let Ok(line) = parse_required_cstr(line, "line") else {
		return 0;
	};
	u8::from(hl_prefixes::is_read_truncation_notice(&line))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_count_ops(
	input: *const c_char,
	result: *mut OmpHashlineOpCountList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let input = parse_required_cstr(input, "input")?;
		let mut counts: Vec<(String, u64)> = Vec::new();
		for label in hl_tokenizer::op_labels(&input) {
			if let Some(entry) = counts.iter_mut().find(|entry| entry.0 == label) {
				entry.1 += 1;
			} else {
				counts.push((label, 1));
			}
		}
		let items: Vec<OmpHashlineOpCount> = counts
			.into_iter()
			.map(|(label, count)| OmpHashlineOpCount { label: to_c_string(&label), count })
			.collect();
		let (items, len) = vec_into_raw(items);
		unsafe { ptr::write(result, OmpHashlineOpCountList { items, len }) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_op_count_list_free(list: *mut OmpHashlineOpCountList) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	if !list.items.is_null() && list.len > 0 {
		let items = unsafe { &mut *ptr::slice_from_raw_parts_mut(list.items, list.len) };
		for item in items {
			free_c_string(item.label);
		}
		free_boxed_slice(list.items, list.len);
	}
	unsafe { ptr::write(list, mem::zeroed()) };
}

// ---------------------------------------------------------------------------
// Preview / apply
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_preview_result_free(result: *mut OmpHashlinePreviewResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if !result.files.is_null() && result.len > 0 {
		let files = unsafe { &mut *ptr::slice_from_raw_parts_mut(result.files, result.len) };
		for file in files {
			free_c_string(file.path);
			free_c_string(file.diff);
			free_c_string(file.error);
			free_c_string(file.op);
			free_c_string(file.rename);
		}
		free_boxed_slice(result.files, result.len);
	}
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_apply_result_free(result: *mut OmpHashlineApplyResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_c_string(result.text);
	free_c_string(result.error_kind);
	if !result.files.is_null() && result.files_len > 0 {
		let files = unsafe { &mut *ptr::slice_from_raw_parts_mut(result.files, result.files_len) };
		for file in files {
			free_c_string(file.path);
			free_c_string(file.display_path);
			free_c_string(file.op);
			free_c_string(file.move_to);
			free_c_string(file.diff);
			free_c_string(file.old_text);
			free_c_string(file.new_text);
			free_c_string(file.diagnostics_json);
			free_string_list(&mut file.warnings);
			free_c_string(file.text);
			free_c_string(file.rejection);
		}
		free_boxed_slice(result.files, result.files_len);
	}
	unsafe { ptr::write(result, mem::zeroed()) };
}

struct ParsedHashlineOptions {
	policy:             PathPolicy,
	enforce_seen_lines: bool,
	max_columns:        usize,
	cwd:                PathBuf,
}

fn parse_hashline_options(
	options: *const OmpHashlineOptions,
) -> Result<ParsedHashlineOptions, FfiError> {
	let defaults = |cwd: PathBuf, home: PathBuf| ParsedHashlineOptions {
		policy: PathPolicy {
			cwd:                  cwd.clone(),
			home_dir:             home,
			url_schemes:          Vec::new(),
			url_alias_schemes:    Vec::new(),
			plan_writable_roots:  Vec::new(),
			plan_active:          false,
			block_auto_generated: true,
		},
		enforce_seen_lines: false,
		max_columns: 0,
		cwd,
	};
	let mut parsed = if options.is_null() {
		defaults(
			std::env::current_dir().unwrap_or_default(),
			std::env::var_os("HOME")
				.or_else(|| std::env::var_os("USERPROFILE"))
				.map_or_else(PathBuf::new, PathBuf::from),
		)
	} else {
		let options = unsafe { &*options };
		let cwd = parse_optional_cstr(options.cwd, "cwd")?
			.filter(|value| !value.is_empty())
			.map_or_else(|| std::env::current_dir().unwrap_or_default(), PathBuf::from);
		let home = parse_optional_cstr(options.home_dir, "home_dir")?
			.filter(|value| !value.is_empty())
			.map(PathBuf::from)
			.unwrap_or_else(|| {
				std::env::var_os("HOME")
					.or_else(|| std::env::var_os("USERPROFILE"))
					.map_or_else(PathBuf::new, PathBuf::from)
			});
		let roots = parse_string_array(
			options.plan_writable_roots,
			options.plan_writable_roots_len,
			"plan_writable_roots",
		)?
		.into_iter()
		.map(PathBuf::from)
		.collect();
		let mut parsed = defaults(cwd, home);
		parsed.enforce_seen_lines = options.enforce_seen_lines != 0;
		parsed.max_columns = options.max_columns as usize;
		parsed.policy.block_auto_generated = options.block_auto_generated != 0;
		parsed.policy.plan_active = options.plan_active != 0;
		parsed.policy.plan_writable_roots = roots;
		parsed
	};
	parsed.policy.cwd = parsed.cwd.clone();
	Ok(parsed)
}

fn hashline_config(parsed: &ParsedHashlineOptions) -> SessionConfig {
	SessionConfig {
		mode:               EditMode::Hashline,
		policy:             parsed.policy.clone(),
		allow_fuzzy:        true,
		fuzzy_threshold:    0.95,
		enforce_seen_lines: parsed.enforce_seen_lines,
		max_columns:        parsed.max_columns,
		raw_input:          true,
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_preview(
	store: *mut OmpEditStore,
	options: *const OmpHashlineOptions,
	payload: *const c_char,
	result: *mut OmpHashlinePreviewResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let payload = parse_required_cstr(payload, "payload")?;
		let parsed = parse_hashline_options(options)?;
		let config = hashline_config(&parsed);
		let mut session = Session::new(config, unsafe { (*store).inner.clone() });
		session.set_args_json(&payload);
		session.finish();
		let batch = session.preview();
		let files: Vec<OmpHashlinePreviewFile> = batch
			.files
			.into_iter()
			.map(|file| OmpHashlinePreviewFile {
				path:                   to_c_string(&file.display),
				diff:                   file.diff.as_deref().map_or(ptr::null_mut(), to_c_string),
				has_first_changed_line: u8::from(file.first_changed_line.is_some()),
				first_changed_line:     file.first_changed_line.unwrap_or(0),
				error:                  file.error.as_deref().map_or(ptr::null_mut(), to_c_string),
				op:                     file
					.op
					.map_or(ptr::null_mut(), |op| to_c_string(op.as_str())),
				rename:                 file.rename.as_deref().map_or(ptr::null_mut(), to_c_string),
			})
			.collect();
		let (files, len) = vec_into_raw(files);
		unsafe { ptr::write(result, OmpHashlinePreviewResult { files, len }) };
		Ok(())
	})
}

async fn recover_one(cwd: &Path, authored: &str) -> Option<Resolved> {
	let glob = RecoveryGlob::new(authored)?;
	let matches = Arc::new(AtomicUsize::new(0));
	let seen = Arc::clone(&matches);
	let root = cwd.to_path_buf();
	let stop = omp_xfs::walk::Stop::new();
	let _stop_on_drop = stop.clone().on_drop();
	let search = async move {
		let opts = omp_xfs::walk::Options {
			hidden: true,
			gitignore: true,
			skip_git: true,
			stop: Some(stop),
			..omp_xfs::walk::Options::default()
		};
		let fs = omp_xfs::Fs::Native;
		omp_xfs::walk::collect(&fs, &root, &opts, false, move |_, entry| {
			if !glob.matches(entry.path, entry.name(), entry.file_type) {
				return omp_xfs::walk::Action::Skip;
			}
			if seen.fetch_add(1, Ordering::AcqRel) == 0 {
				omp_xfs::walk::Action::Continue
			} else {
				omp_xfs::walk::Action::Stop
			}
		})
		.await
	};
	let found = tokio::time::timeout(Duration::from_secs(2), search)
		.await
		.ok()?
		.ok()?;
	if matches.load(Ordering::Acquire) != 1 {
		return None;
	}
	let display = found.iter().next()?.path_lossy().into_owned();
	Some(Resolved { location: Location::Disk(cwd.join(&display)), display })
}

fn outcome_to_raw(file: omp_edit::session::FileOutcome) -> OmpHashlineFileOutcome {
	OmpHashlineFileOutcome {
		path:                   to_c_string(&file.absolute.to_string_lossy()),
		display_path:           to_c_string(&file.display),
		op:                     to_c_string(file.op.as_str()),
		move_to:                file
			.move_to
			.as_ref()
			.map_or(ptr::null_mut(), |path| to_c_string(&path.to_string_lossy())),
		diff:                   to_c_string(&file.diff),
		has_first_changed_line: u8::from(file.first_changed_line.is_some()),
		first_changed_line:     file.first_changed_line.unwrap_or(0),
		old_text:               file
			.old_text
			.as_deref()
			.map_or(ptr::null_mut(), to_c_string),
		new_text:               file
			.new_text
			.as_deref()
			.map_or(ptr::null_mut(), to_c_string),
		snapshots_pruned:       u8::from(file.snapshots_pruned),
		diagnostics_json:       file
			.diagnostics_json
			.as_deref()
			.map_or(ptr::null_mut(), to_c_string),
		warnings:               string_list_from_vec(file.warnings),
		text:                   to_c_string(&file.text),
		parse_regressed:        u8::from(file.parse_regressed),
		rejection:              file
			.rejection
			.as_deref()
			.map_or(ptr::null_mut(), to_c_string),
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_hashline_apply(
	store: *mut OmpEditStore,
	options: *const OmpHashlineOptions,
	payload: *const c_char,
	result: *mut OmpHashlineApplyResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if store.is_null() {
			return Err(invalid("store is null"));
		}
		let payload = parse_required_cstr(payload, "payload")?;
		let parsed = parse_hashline_options(options)?;
		let config = hashline_config(&parsed);
		let shared_store = unsafe { (*store).inner.clone() };
		let cwd = parsed.cwd.clone();
		let outcome = runtime().block_on(async move {
			let mut session = Session::new(config, shared_store);
			session.set_args_json(&payload);
			session.finish();
			let mut recovered = HashSet::new();
			loop {
				let missing = session.apply_recovery_misses();
				let fresh: Vec<String> = missing
					.into_iter()
					.filter(|path| recovered.insert(path.clone()))
					.collect();
				if !fresh.is_empty() {
					for authored in fresh {
						let answer = recover_one(&cwd, &authored).await;
						session.provide_recovery(authored, answer);
					}
					continue;
				}
				let url_targets = session.begin_apply_url_targets();
				if !url_targets.is_empty() {
					return Err(omp_edit::EditError::UnresolvedUrl(url_targets[0].clone()));
				}
				break session
					.apply(ApplyRequest::default(), &NativeHashlineWriter)
					.await;
			}
		});
		match outcome {
			Ok(outcome) => {
				let files: Vec<OmpHashlineFileOutcome> =
					outcome.files.into_iter().map(outcome_to_raw).collect();
				let (files, files_len) = vec_into_raw(files);
				unsafe {
					ptr::write(result, OmpHashlineApplyResult {
						text: to_c_string(&outcome.text),
						is_error: 0,
						error_kind: ptr::null_mut(),
						files,
						files_len,
					});
				}
			},
			Err(edit_error) => {
				let kind = edit_error.kind();
				let text = edit_error.to_string();
				unsafe {
					ptr::write(result, OmpHashlineApplyResult {
						text:       to_c_string(&text),
						is_error:   1,
						error_kind: to_c_string(kind),
						files:      ptr::null_mut(),
						files_len:  0,
					});
				}
			},
		}
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Edit inspection / auto-generated guard helpers
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpEditMatcherEntry {
	pub path:   *mut c_char,
	pub digest: *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpEditFileOpIntent {
	/// "delete" or "move".
	pub kind: *mut c_char,
	pub path: *mut c_char,
	/// Destination for a move; NULL for delete.
	pub to:   *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpEditInspection {
	pub paths:        OmpStringList,
	pub entries:      *mut OmpEditMatcherEntry,
	pub entries_len:  usize,
	pub file_ops:     *mut OmpEditFileOpIntent,
	pub file_ops_len: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_inspection_free(result: *mut OmpEditInspection) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_string_list(&mut result.paths);
	if !result.entries.is_null() && result.entries_len > 0 {
		let entries =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.entries, result.entries_len) };
		for entry in entries {
			free_c_string(entry.path);
			free_c_string(entry.digest);
		}
		free_boxed_slice(result.entries, result.entries_len);
	}
	if !result.file_ops.is_null() && result.file_ops_len > 0 {
		let ops =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.file_ops, result.file_ops_len) };
		for op in ops {
			free_c_string(op.kind);
			free_c_string(op.path);
			free_c_string(op.to);
		}
		free_boxed_slice(result.file_ops, result.file_ops_len);
	}
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_inspect(
	mode: *const c_char,
	args_json: *const c_char,
	result: *mut OmpEditInspection,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let mode = parse_required_cstr(mode, "mode")?;
		let args_json = parse_required_cstr(args_json, "args_json")?;
		let edit_mode =
			EditMode::parse(&mode).ok_or_else(|| invalid(format!("unknown edit mode: {mode}")))?;
		let engine = modes::engine_for(edit_mode, true, 0.95, false, 0);
		let snapshot = snapshot_from_text(&args_json, false, true);
		let inspection = engine.inspect(&snapshot);
		let entries: Vec<OmpEditMatcherEntry> = inspection
			.entries
			.into_iter()
			.map(|(path, digest)| OmpEditMatcherEntry {
				path:   to_c_string(&path),
				digest: to_c_string(&digest),
			})
			.collect();
		let file_ops: Vec<OmpEditFileOpIntent> = inspection
			.file_ops
			.into_iter()
			.map(|op| match op {
				FileOpIntent::Delete { path } => OmpEditFileOpIntent {
					kind: to_c_string("delete"),
					path: to_c_string(&path),
					to:   ptr::null_mut(),
				},
				FileOpIntent::Move { from, to } => OmpEditFileOpIntent {
					kind: to_c_string("move"),
					path: to_c_string(&from),
					to:   to_c_string(&to),
				},
			})
			.collect();
		let (entries_ptr, entries_len) = vec_into_raw(entries);
		let (file_ops_ptr, file_ops_len) = vec_into_raw(file_ops);
		unsafe {
			ptr::write(result, OmpEditInspection {
				paths: string_list_from_vec(inspection.paths),
				entries: entries_ptr,
				entries_len,
				file_ops: file_ops_ptr,
				file_ops_len,
			});
		}
		Ok(())
	})
}

/// Return the auto-generated-file guard rejection message for `absolute_path`,
/// or NULL when editable/unreadable (free returned string with
/// `omp_string_free`).
#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_auto_generated_message(
	absolute_path: *const c_char,
	display_path: *const c_char,
) -> *mut c_char {
	let message = (|| {
		let absolute = parse_required_cstr(absolute_path, "absolute_path").ok()?;
		let display = parse_required_cstr(display_path, "display_path").ok()?;
		let mut file = std::fs::File::open(&absolute).ok()?;
		let mut head = [0u8; 1024];
		let mut total = 0usize;
		loop {
			let read = file.read(&mut head[total..]).ok()?;
			if read == 0 {
				break;
			}
			total += read;
			if total == head.len() {
				break;
			}
		}
		let policy = PathPolicy {
			cwd:                  PathBuf::new(),
			home_dir:             PathBuf::new(),
			url_schemes:          Vec::new(),
			url_alias_schemes:    Vec::new(),
			plan_writable_roots:  Vec::new(),
			plan_active:          false,
			block_auto_generated: true,
		};
		policy.auto_generated_message(&display, &head[..total])
	})();
	message.map_or(ptr::null_mut(), |message| to_c_string(&message))
}
