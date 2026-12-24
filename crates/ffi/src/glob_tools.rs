//! Glob tool backend over `omp-xfs`.

use std::{ffi::c_char, mem, path::Path, ptr};

use super::*;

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
