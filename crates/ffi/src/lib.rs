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
	ffi::{CStr, CString, c_char},
	future::Future,
	io::Write as _,
	mem,
	panic::{AssertUnwindSafe, catch_unwind},
	path::Path,
	ptr,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::Duration,
};

use tokio::sync::Notify;

#[cfg(feature = "ast")]
mod ast_tools;
#[cfg(feature = "ast")]
pub use ast_tools::*;
#[cfg(feature = "hashline")]
mod hashline_tools;
#[cfg(feature = "hashline")]
pub use hashline_tools::*;
#[cfg(any(feature = "read", feature = "write"))]
mod fs_tools;
#[cfg(any(feature = "read", feature = "write"))]
pub use fs_tools::*;
#[cfg(feature = "glob")]
mod glob_tools;
#[cfg(feature = "glob")]
pub use glob_tools::*;
#[cfg(feature = "grep")]
mod grep_tools;
#[cfg(feature = "grep")]
pub use grep_tools::*;
#[cfg(feature = "shell")]
mod pty_tools;
#[cfg(feature = "shell")]
pub use pty_tools::*;
#[cfg(feature = "shell")]
mod shell_tools;
#[cfg(feature = "shell")]
pub use shell_tools::*;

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

/// Owned list of UTF-8 strings.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpStringList {
	pub items: *mut *mut c_char,
	pub len:   usize,
}

/// Owned list of unsigned 32-bit integers.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpU32List {
	pub items: *mut u32,
	pub len:   usize,
	pub found: u8,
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

fn string_list_from_vec(values: Vec<String>) -> OmpStringList {
	let converted = values.iter().map(|value| to_c_string(value)).collect();
	let (items, len) = vec_into_raw(converted);
	OmpStringList { items, len }
}

fn free_string_list(list: &mut OmpStringList) {
	if !list.items.is_null() && list.len > 0 {
		let items = unsafe { &mut *ptr::slice_from_raw_parts_mut(list.items, list.len) };
		for item in items {
			free_c_string(*item);
		}
		free_boxed_slice(list.items, list.len);
	}
	list.items = ptr::null_mut();
	list.len = 0;
}

fn u32_list_from_vec(values: Vec<u32>) -> OmpU32List {
	let (items, len) = vec_into_raw(values);
	OmpU32List { items, len, found: 1 }
}

fn free_u32_list(list: &mut OmpU32List) {
	free_boxed_slice(list.items, list.len);
	list.items = ptr::null_mut();
	list.len = 0;
	list.found = 0;
}

/// Release a string returned by an `omp_*` helper.
#[unsafe(no_mangle)]
pub extern "C" fn omp_string_free(value: *mut c_char) {
	free_c_string(value);
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_string_list_free(list: *mut OmpStringList) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	free_string_list(list);
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_u32_list_free(list: *mut OmpU32List) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	free_u32_list(list);
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replace `target` via a sibling temp file, preserving existing
/// permissions. Returns whether `target` was newly created.
fn atomic_write_file(
	target: &Path,
	contents: &[u8],
	create_parents: bool,
) -> std::io::Result<bool> {
	if create_parents
		&& let Some(parent) = target.parent()
		&& !parent.as_os_str().is_empty()
	{
		std::fs::create_dir_all(parent)?;
	}
	let existed = target.exists();
	let parent = target
		.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."));
	let name = target
		.file_name()
		.map_or_else(|| "file".into(), |name| name.to_string_lossy().into_owned());
	let mut temp = None;
	for _ in 0..8 {
		let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
		let pid = std::process::id();
		let candidate = parent.join(format!(".{name}.omp-ffi-{pid}-{unique}.tmp"));
		match std::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&candidate)
		{
			Ok(file) => {
				temp = Some((candidate, file));
				break;
			},
			Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
			Err(error) => return Err(error),
		}
	}
	let Some((temp_path, mut file)) = temp else {
		return Err(std::io::Error::new(
			std::io::ErrorKind::AlreadyExists,
			"could not allocate a temporary file",
		));
	};
	let write_result = (|| -> std::io::Result<()> {
		file.write_all(contents)?;
		file.sync_all()?;
		Ok(())
	})();
	drop(file);
	let result = if let Err(error) = write_result {
		Err(error)
	} else {
		(|| -> std::io::Result<()> {
			if let Ok(metadata) = std::fs::metadata(target) {
				let _ = std::fs::set_permissions(&temp_path, metadata.permissions());
			}
			if let Err(error) = std::fs::rename(&temp_path, target) {
				// Windows rename does not replace an existing destination.
				if existed && error.kind() == std::io::ErrorKind::AlreadyExists {
					std::fs::remove_file(target)?;
					std::fs::rename(&temp_path, target)?;
				} else {
					return Err(error);
				}
			}
			Ok(())
		})()
	};
	if result.is_err() {
		let _ = std::fs::remove_file(&temp_path);
	}
	result.map(|()| !existed)
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

static ABI_VERSION_BYTES: &[u8] = concat!("0.6.0", "\0").as_bytes();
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
