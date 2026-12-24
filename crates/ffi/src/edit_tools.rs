//! Text edit tool over `omp-edit`
//! (`replace`/`patch`/`apply_patch`/`hashline`/`sloppy`).

use std::{
	ffi::c_char,
	mem,
	path::{Path, PathBuf},
	ptr,
};

use super::{
	FfiError, OMP_ERR_OTHER, OmpError, free_c_string, invalid, parse_required_cstr, runtime, status,
	to_c_string, write_zeroed,
};

/// Result of an edit apply pass.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpEditResult {
	pub text:          *mut c_char,
	pub diff:          *mut c_char,
	pub files_changed: u64,
	pub changed:       u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_result_free(result: *mut OmpEditResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_c_string(result.text);
	free_c_string(result.diff);
	unsafe { ptr::write(result, mem::zeroed()) };
}

struct NativeEditWriter;

fn io_error(path: &Path, error: std::io::Error) -> omp_edit::EditError {
	omp_edit::EditError::Io { path: path.to_path_buf(), source: error }
}

#[async_trait::async_trait]
impl omp_edit::EditWriter for NativeEditWriter {
	async fn write(
		&self,
		request: omp_edit::WriteRequest,
	) -> omp_edit::EditResult<omp_edit::WriteResponse> {
		use omp_edit::FileOp;
		match request.op {
			FileOp::Noop => Ok(omp_edit::WriteResponse::default()),
			FileOp::Delete => {
				std::fs::remove_file(&request.absolute)
					.map_err(|error| io_error(&request.absolute, error))?;
				Ok(omp_edit::WriteResponse::default())
			},
			FileOp::Create | FileOp::Update => {
				let Some(content) = request.content else {
					return Ok(omp_edit::WriteResponse::default());
				};
				let target = request
					.move_to
					.clone()
					.unwrap_or_else(|| request.absolute.clone());
				if let Some(parent) = target.parent()
					&& !parent.as_os_str().is_empty()
				{
					std::fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
				}
				std::fs::write(&target, content.as_bytes())
					.map_err(|error| io_error(&target, error))?;
				if request.move_to.is_some() {
					std::fs::remove_file(&request.absolute)
						.map_err(|error| io_error(&request.absolute, error))?;
				}
				Ok(omp_edit::WriteResponse { written: content, ..Default::default() })
			},
		}
	}
}

fn apply_edit_impl(mode_name: &str, input: &str) -> Result<OmpEditResult, FfiError> {
	let mode = omp_edit::EditMode::parse(mode_name)
		.ok_or_else(|| invalid(format!("unknown edit mode: {mode_name}")))?;
	let raw_input = matches!(
		mode,
		omp_edit::EditMode::ApplyPatch | omp_edit::EditMode::Hashline | omp_edit::EditMode::Sloppy
	);
	let cwd = std::env::current_dir().unwrap_or_default();
	let home_dir = std::env::var_os("HOME")
		.or_else(|| std::env::var_os("USERPROFILE"))
		.map_or_else(PathBuf::new, PathBuf::from);
	let policy = omp_edit::PathPolicy {
		cwd,
		home_dir,
		url_schemes: Vec::new(),
		url_alias_schemes: Vec::new(),
		plan_writable_roots: Vec::new(),
		plan_active: false,
		block_auto_generated: false,
	};
	let config = omp_edit::session::SessionConfig {
		mode,
		policy,
		allow_fuzzy: true,
		fuzzy_threshold: 0.95,
		enforce_seen_lines: false,
		max_columns: 0,
		raw_input,
	};
	let mut session = omp_edit::Session::new(config, omp_edit::EditStore::new());
	session.set_args_json(input);
	session.finish();
	let outcome = runtime()
		.block_on(session.apply(omp_edit::ApplyRequest::default(), &NativeEditWriter))
		.map_err(|error| FfiError::new(OMP_ERR_OTHER, format!("{}: {error}", error.kind())))?;
	let diff = outcome
		.files
		.iter()
		.map(|file| file.diff.as_str())
		.filter(|diff| !diff.is_empty())
		.collect::<Vec<_>>()
		.join("\n");
	let files_changed = outcome
		.files
		.iter()
		.filter(|file| file.op != omp_edit::FileOp::Noop)
		.count() as u64;
	Ok(OmpEditResult {
		text: to_c_string(&outcome.text),
		diff: to_c_string(&diff),
		files_changed,
		changed: u8::from(files_changed > 0),
	})
}

/// Apply an edit payload in `mode`: `"replace"` / `"patch"` take JSON tool
/// arguments; `"apply_patch"` / `"hashline"` / `"sloppy"` take their raw wire
/// payload.
#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_apply(
	mode: *const c_char,
	input: *const c_char,
	result: *mut OmpEditResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let mode = parse_required_cstr(mode, "mode")?;
		let input = parse_required_cstr(input, "input")?;
		let converted = apply_edit_impl(&mode, &input)?;
		unsafe { ptr::write(result, converted) };
		Ok(())
	})
}

/// Convenience wrapper for the `replace` edit mode.
#[unsafe(no_mangle)]
pub extern "C" fn omp_edit_replace(
	path: *const c_char,
	old_text: *const c_char,
	new_text: *const c_char,
	replace_all: u8,
	result: *mut OmpEditResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let path = parse_required_cstr(path, "path")?;
		let old_text = parse_required_cstr(old_text, "old_text")?;
		let new_text = parse_required_cstr(new_text, "new_text")?;
		let input = serde_json::json!({
			"path": path,
			"old_string": old_text,
			"new_string": new_text,
			"replace_all": replace_all != 0,
		})
		.to_string();
		let converted = apply_edit_impl("replace", &input)?;
		unsafe { ptr::write(result, converted) };
		Ok(())
	})
}
