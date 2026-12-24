//! Basic file read/write tools over `omp-vfs`.

use std::{ffi::c_char, mem, path::Path, ptr};

use super::{
	FfiError, OMP_ERR_IO, OmpError, free_boxed_slice, invalid, parse_required_cstr, runtime, status,
	vec_into_raw, write_zeroed,
};

/// Options for `omp_read_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpReadOptions {
	pub path:          *const c_char,
	pub offset:        u64,
	pub has_max_bytes: u8,
	pub max_bytes:     u64,
}

/// Bytes read from a file.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpReadResult {
	pub data:      *mut u8,
	pub data_len:  usize,
	pub file_size: u64,
	pub truncated: u8,
	pub is_binary: u8,
}

/// Options for `omp_write_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpWriteOptions {
	pub path:           *const c_char,
	pub data:           *const u8,
	pub data_len:       usize,
	pub create_parents: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_read_options_init(options: *mut OmpReadOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_write_options_init(options: *mut OmpWriteOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_read_result_free(result: *mut OmpReadResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_boxed_slice(result.data, result.data_len);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_read_file(
	options: *const OmpReadOptions,
	result: *mut OmpReadResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let path = parse_required_cstr(options.path, "path")?;
		let fs = omp_vfs::Fs::native();
		let bytes = runtime()
			.block_on(fs.read(Path::new(&path)))
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("failed to read {path}: {err}")))?;
		let file_size = bytes.len() as u64;
		let start = usize::try_from(options.offset)
			.unwrap_or(usize::MAX)
			.min(bytes.len());
		let end = if options.has_max_bytes != 0 {
			let max = usize::try_from(options.max_bytes).unwrap_or(usize::MAX);
			start.saturating_add(max).min(bytes.len())
		} else {
			bytes.len()
		};
		let truncated = end < bytes.len();
		let is_binary = bytes.iter().take(8192).any(|&byte| byte == 0);
		let (data, data_len) = vec_into_raw(bytes[start..end].to_vec());
		unsafe {
			ptr::write(result, OmpReadResult {
				data,
				data_len,
				file_size,
				truncated: u8::from(truncated),
				is_binary: u8::from(is_binary),
			});
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_write_file(options: *const OmpWriteOptions, error: *mut OmpError) -> i32 {
	status(error, || {
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let path = parse_required_cstr(options.path, "path")?;
		if options.data_len > 0 && options.data.is_null() {
			return Err(invalid("data is null"));
		}
		let data = if options.data_len == 0 {
			&[][..]
		} else {
			unsafe { std::slice::from_raw_parts(options.data, options.data_len) }
		};
		let target = Path::new(&path);
		let fs = omp_vfs::Fs::native();
		leave_parent_dirs(&fs, target, options.create_parents != 0)?;
		runtime()
			.block_on(fs.write(target, data))
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("failed to write {path}: {err}")))?;
		Ok(())
	})
}

fn leave_parent_dirs(fs: &omp_vfs::Fs, path: &Path, create: bool) -> Result<(), FfiError> {
	if !create {
		return Ok(());
	}
	let Some(parent) = path
		.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
	else {
		return Ok(());
	};
	match runtime().block_on(fs.create_dir_all(parent)) {
		Ok(()) => Ok(()),
		Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && parent.is_dir() => Ok(()),
		Err(err) => Err(FfiError::new(
			OMP_ERR_IO,
			format!("failed to create parent directory {}: {err}", parent.display()),
		)),
	}
}
