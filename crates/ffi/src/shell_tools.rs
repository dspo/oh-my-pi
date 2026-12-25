//! Embedded Bash session and background-job subset over `omp-shell`.

use std::{
	collections::HashMap,
	ffi::{CString, c_char, c_void},
	future::Future,
	mem, ptr,
	sync::{Arc, Condvar, Mutex},
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use omp_shell::{
	ApprovalAndClause, ApprovalDialect, ApprovalSimpleCommand, BashApprovalAnalysis, PipeTaps,
	SessionCommandFuture, SessionCommandHandler, SessionCommandRequest, SessionCommandResult,
	SessionCommands, StreamKind, analyze_approval,
};

use super::*;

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
	/// Optional PipeStreams tap target for this run (create with
	/// omp_pipe_streams_new).
	pub streams:      *mut OmpPipeStreams,
	/// Optional host-provided commands for this run.
	pub commands:     *const OmpShellCommands,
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
	pipe_taps:    Option<Arc<PipeTaps>>,
	commands:     Option<SessionCommands>,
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
	let pipe_taps = if options.streams.is_null() {
		None
	} else {
		Some(unsafe { Arc::clone(&(*options.streams).taps) })
	};
	let commands = parse_shell_commands(options.commands)?;
	Ok(ParsedShellRun {
		command,
		cwd,
		env,
		timeout_ms,
		observe_jobs: options.observe_jobs != 0,
		job_limit,
		pipe_taps,
		commands,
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
				pipe_taps:    parsed.pipe_taps,
				trace:        None,
				speech:       None,
				commands:     parsed.commands,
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
		if parsed.pipe_taps.is_some() || parsed.commands.is_some() {
			return Err(invalid("streams/commands need omp_shell_run (not omp_shell_execute)"));
		}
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

// ---------------------------------------------------------------------------
// Bash approval analysis / heredoc repair
// ---------------------------------------------------------------------------

/// One parsed simple command from `omp_shell_analyze_approval`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpApprovalSimpleCommand {
	pub text:                 *mut c_char,
	pub without_assigns_text: *mut c_char,
	pub assign_names:         OmpStringList,
	pub argv:                 OmpStringList,
	pub glob_word_indices:    OmpU32List,
	pub expansion_free:       u8,
	pub strictly_literal:     u8,
}

/// One clause of an approval `and` chain.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpApprovalAndClause {
	pub text:                   *mut c_char,
	pub has_simple:             u8,
	pub simple:                 OmpApprovalSimpleCommand,
	pub syntactically_stateful: u8,
	pub stage_commands:         *mut OmpStringList,
	pub stage_commands_len:     usize,
	pub restriction_segments:   OmpStringList,
}

/// Result of `omp_shell_analyze_approval`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpBashApprovalAnalysis {
	pub valid:                  u8,
	pub has_control_chars:      u8,
	pub has_comment:            u8,
	pub has_single:             u8,
	pub single:                 OmpApprovalSimpleCommand,
	pub has_and_chain:          u8,
	pub and_chain:              *mut OmpApprovalAndClause,
	pub and_chain_len:          usize,
	pub restriction_segments:   OmpStringList,
	pub restriction_incomplete: u8,
}

fn approval_simple_to_raw(value: ApprovalSimpleCommand) -> OmpApprovalSimpleCommand {
	OmpApprovalSimpleCommand {
		text:                 to_c_string(&value.text),
		without_assigns_text: to_c_string(&value.without_assigns_text),
		assign_names:         string_list_from_vec(value.assign_names),
		argv:                 string_list_from_vec(value.argv),
		glob_word_indices:    u32_list_from_vec(value.glob_word_indices),
		expansion_free:       u8::from(value.expansion_free),
		strictly_literal:     u8::from(value.strictly_literal),
	}
}

fn empty_approval_simple() -> OmpApprovalSimpleCommand {
	unsafe { mem::zeroed() }
}

fn free_approval_simple(value: &mut OmpApprovalSimpleCommand) {
	free_c_string(value.text);
	free_c_string(value.without_assigns_text);
	free_string_list(&mut value.assign_names);
	free_string_list(&mut value.argv);
	free_u32_list(&mut value.glob_word_indices);
}

fn approval_clause_to_raw(value: ApprovalAndClause) -> OmpApprovalAndClause {
	let (has_simple, simple) = match value.simple {
		Some(simple) => (1, approval_simple_to_raw(simple)),
		None => (0, empty_approval_simple()),
	};
	let stages: Vec<OmpStringList> = value
		.stage_commands
		.into_iter()
		.map(string_list_from_vec)
		.collect();
	let (stage_commands, stage_commands_len) = vec_into_raw(stages);
	OmpApprovalAndClause {
		text: to_c_string(&value.text),
		has_simple,
		simple,
		syntactically_stateful: u8::from(value.syntactically_stateful),
		stage_commands,
		stage_commands_len,
		restriction_segments: string_list_from_vec(value.restriction_segments),
	}
}

fn free_approval_clause(value: &mut OmpApprovalAndClause) {
	free_c_string(value.text);
	if value.has_simple != 0 {
		free_approval_simple(&mut value.simple);
	}
	if !value.stage_commands.is_null() && value.stage_commands_len > 0 {
		let stages = unsafe {
			&mut *ptr::slice_from_raw_parts_mut(value.stage_commands, value.stage_commands_len)
		};
		for stage in stages {
			free_string_list(stage);
		}
		free_boxed_slice(value.stage_commands, value.stage_commands_len);
	}
	free_string_list(&mut value.restriction_segments);
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_bash_approval_analysis_free(result: *mut OmpBashApprovalAnalysis) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	if result.has_single != 0 {
		free_approval_simple(&mut result.single);
	}
	if !result.and_chain.is_null() && result.and_chain_len > 0 {
		let clauses =
			unsafe { &mut *ptr::slice_from_raw_parts_mut(result.and_chain, result.and_chain_len) };
		for clause in clauses {
			free_approval_clause(clause);
		}
		free_boxed_slice(result.and_chain, result.and_chain_len);
	}
	free_string_list(&mut result.restriction_segments);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_analyze_approval(
	command: *const c_char,
	dialect: *const c_char,
	result: *mut OmpBashApprovalAnalysis,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		let command = parse_required_cstr(command, "command")?;
		let dialect = parse_optional_cstr(dialect, "dialect")?;
		let dialect = match dialect.as_deref().unwrap_or("bash") {
			"bash" => ApprovalDialect::Bash,
			"zsh" => ApprovalDialect::Zsh,
			other => return Err(invalid(format!("unknown approval dialect: {other}"))),
		};
		let analysis: BashApprovalAnalysis = analyze_approval(&command, dialect);
		let (has_single, single) = match analysis.single {
			Some(single) => (1, approval_simple_to_raw(single)),
			None => (0, empty_approval_simple()),
		};
		let (has_and_chain, and_chain, and_chain_len) = match analysis.and_chain {
			Some(chain) => {
				let clauses: Vec<OmpApprovalAndClause> =
					chain.into_iter().map(approval_clause_to_raw).collect();
				let (ptr, len) = vec_into_raw(clauses);
				(1, ptr, len)
			},
			None => (0, ptr::null_mut(), 0),
		};
		unsafe {
			ptr::write(result, OmpBashApprovalAnalysis {
				valid: u8::from(analysis.valid),
				has_control_chars: u8::from(analysis.has_control_chars),
				has_comment: u8::from(analysis.has_comment),
				has_single,
				single,
				has_and_chain,
				and_chain,
				and_chain_len,
				restriction_segments: string_list_from_vec(analysis.restriction_segments),
				restriction_incomplete: u8::from(analysis.restriction_incomplete),
			});
		}
		Ok(())
	})
}

/// Repair heredoc continuation syntax. On success `*result` is an owned string
/// when a repair was made, or NULL when no repair applies; free with
/// `omp_string_free`.
#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_repair_heredoc_continuations(
	script: *const c_char,
	result: *mut *mut c_char,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if result.is_null() {
			return Err(invalid("result pointer is null"));
		}
		unsafe { *result = ptr::null_mut() };
		let script = parse_required_cstr(script, "script")?;
		if let Some(fixed) = omp_shell::bash::syntax::repair_heredoc_continuations(script.as_bytes())
			&& let Ok(text) = String::from_utf8(fixed)
		{
			unsafe { *result = to_c_string(&text) };
		}
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Shell process / held process views
// ---------------------------------------------------------------------------

/// Owned list of signed 32-bit values.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpI32List {
	pub items: *mut i32,
	pub len:   usize,
}

/// One process still held by a shell session.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellHeldProcess {
	pub pid:      i32,
	pub detached: u8,
	pub has_job:  u8,
	pub job:      u64,
}

/// Owned list of held processes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellHeldProcessList {
	pub items: *mut OmpShellHeldProcess,
	pub len:   usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_i32_list_free(list: *mut OmpI32List) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	free_boxed_slice(list.items, list.len);
	unsafe { ptr::write(list, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_held_process_list_free(list: *mut OmpShellHeldProcessList) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	free_boxed_slice(list.items, list.len);
	unsafe { ptr::write(list, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_pids(
	shell: *const OmpShell,
	result: *mut OmpI32List,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		let pids = unsafe { (*shell).inner.pids() };
		let (items, len) = vec_into_raw(pids);
		unsafe { ptr::write(result, OmpI32List { items, len }) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_held_processes(
	shell: *const OmpShell,
	result: *mut OmpShellHeldProcessList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if shell.is_null() {
			return Err(invalid("shell is null"));
		}
		let processes: Vec<OmpShellHeldProcess> = unsafe { (*shell).inner.held_processes() }
			.into_iter()
			.map(|(pid, detached, job)| OmpShellHeldProcess {
				pid,
				detached: u8::from(detached),
				has_job: u8::from(job.is_some()),
				job: job.map_or(0, |token| token.0),
			})
			.collect();
		let (items, len) = vec_into_raw(processes);
		unsafe { ptr::write(result, OmpShellHeldProcessList { items, len }) };
		Ok(())
	})
}

// ---------------------------------------------------------------------------
// Host-provided commands for one Shell.run
// ---------------------------------------------------------------------------

/// One job-spec argument resolved to an OS pid.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellCommandJob {
	pub name: *const c_char,
	pub pid:  u32,
}

/// Request passed to `omp_shell_command_handler`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellCommandRequest {
	pub name:      *const c_char,
	/// NULL-terminated argv entries (not including the command name).
	pub argv:      *const *const c_char,
	pub argv_len:  usize,
	pub cwd:       *const c_char,
	pub stdin:     *const u8,
	pub stdin_len: usize,
	pub jobs:      *const OmpShellCommandJob,
	pub jobs_len:  usize,
}

/// Response filled by `omp_shell_command_handler`. Borrowed pointers are
/// copied before the callback returns; `failed != 0` reports `error`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellCommandResponse {
	pub stdout:     *const c_char,
	pub stdout_len: usize,
	pub stderr:     *const c_char,
	pub stderr_len: usize,
	pub exit_code:  i32,
	pub failed:     u8,
	pub error:      *const c_char,
	pub error_len:  usize,
}

/// Host command handler; runs on a blocking worker thread.
pub type OmpShellCommandHandler = Option<
	extern "C" fn(
		request: *const OmpShellCommandRequest,
		response: *mut OmpShellCommandResponse,
		userdata: *mut c_void,
	),
>;

/// Host-provided commands installed for one `omp_shell_run`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpShellCommands {
	pub names:     *const *const c_char,
	pub names_len: usize,
	pub handler:   OmpShellCommandHandler,
	pub userdata:  *mut c_void,
}

struct CShellCommands {
	handler: extern "C" fn(*const OmpShellCommandRequest, *mut OmpShellCommandResponse, *mut c_void),
	userdata: usize,
}

fn bytes_to_string(ptr: *const c_char, len: usize, what: &str) -> Result<String, String> {
	if len == 0 {
		return Ok(String::new());
	}
	if ptr.is_null() {
		return Err(format!("command handler returned null {what} with non-zero length"));
	}
	let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
	Ok(String::from_utf8_lossy(bytes).into_owned())
}

impl SessionCommandHandler for CShellCommands {
	fn call(&self, request: SessionCommandRequest) -> SessionCommandFuture {
		let handler = self.handler;
		let userdata = self.userdata;
		Box::pin(async move {
			tokio::task::spawn_blocking(move || {
				let SessionCommandRequest { name, argv, cwd, stdin, jobs } = request;
				let c_name = CString::new(name).map_err(|_| "command name contains NUL".to_owned())?;
				let c_cwd = CString::new(cwd).map_err(|_| "cwd contains NUL".to_owned())?;
				let argv_c: Vec<CString> = argv
					.iter()
					.map(|arg| CString::new(arg.as_str()).map_err(|_| "argv contains NUL".to_owned()))
					.collect::<Result<_, _>>()?;
				let argv_ptrs: Vec<*const c_char> = argv_c.iter().map(|arg| arg.as_ptr()).collect();
				let job_names: Vec<CString> = jobs
					.iter()
					.map(|(name, _)| {
						CString::new(name.as_str()).map_err(|_| "job name contains NUL".to_owned())
					})
					.collect::<Result<_, _>>()?;
				let jobs_c: Vec<OmpShellCommandJob> = job_names
					.iter()
					.zip(jobs.iter())
					.map(|(name, (_, pid))| OmpShellCommandJob { name: name.as_ptr(), pid: *pid })
					.collect();
				let request = OmpShellCommandRequest {
					name:      c_name.as_ptr(),
					argv:      if argv_ptrs.is_empty() {
						ptr::null()
					} else {
						argv_ptrs.as_ptr()
					},
					argv_len:  argv_ptrs.len(),
					cwd:       c_cwd.as_ptr(),
					stdin:     stdin.as_ptr(),
					stdin_len: stdin.len(),
					jobs:      if jobs_c.is_empty() {
						ptr::null()
					} else {
						jobs_c.as_ptr()
					},
					jobs_len:  jobs_c.len(),
				};
				let mut response: OmpShellCommandResponse = unsafe { mem::zeroed() };
				handler(&request, &mut response, userdata as *mut c_void);
				if response.failed != 0 {
					return Err(
						bytes_to_string(response.error, response.error_len, "error")
							.unwrap_or_else(|_| "command handler failed".to_owned()),
					);
				}
				let stdout = bytes_to_string(response.stdout, response.stdout_len, "stdout")?;
				let stderr = bytes_to_string(response.stderr, response.stderr_len, "stderr")?;
				Ok(SessionCommandResult { stdout, stderr, exit_code: response.exit_code.clamp(0, 255) })
			})
			.await
			.map_err(|err| format!("command handler task failed: {err}"))?
		})
	}
}

fn parse_shell_commands(
	commands: *const OmpShellCommands,
) -> Result<Option<SessionCommands>, FfiError> {
	if commands.is_null() {
		return Ok(None);
	}
	let commands = unsafe { &*commands };
	let names = parse_string_array(commands.names, commands.names_len, "commands.names")?;
	let handler = commands
		.handler
		.ok_or_else(|| invalid("commands.handler is null"))?;
	Ok(Some(SessionCommands::new(
		names,
		Arc::new(CShellCommands { handler, userdata: commands.userdata as usize }),
	)))
}

// ---------------------------------------------------------------------------
// PipeStreams (run pipe taps / redirected files)
// ---------------------------------------------------------------------------

/// Taps over one shell run's pipes and redirected files.
pub struct OmpPipeStreams {
	taps: Arc<PipeTaps>,
}

/// One tapped stream of a run.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPipeStreamInfo {
	pub id:              u32,
	/// "output", "pipe", or "file".
	pub kind:            *mut c_char,
	pub producer:        *mut c_char,
	pub consumer:        *mut c_char,
	pub total:           u64,
	pub open:            u8,
	pub modified_ms:     i64,
	pub lines:           u64,
	pub partial:         u8,
	pub first_kept_line: u64,
	pub binary:          u8,
	pub has_replaced_by: u8,
	pub replaced_by:     u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPipeStreamInfoList {
	pub items: *mut OmpPipeStreamInfo,
	pub len:   usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPipeStreamChunk {
	pub found:    u8,
	pub start:    u64,
	pub end:      u64,
	pub data:     *mut u8,
	pub data_len: usize,
	pub open:     u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPipeStreamLines {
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

fn stream_kind_name(kind: StreamKind) -> &'static str {
	match kind {
		StreamKind::Output => "output",
		StreamKind::Pipe => "pipe",
		StreamKind::File => "file",
	}
}

fn pipe_stream_info_to_raw(info: omp_shell::taps::PipeStreamInfo) -> OmpPipeStreamInfo {
	OmpPipeStreamInfo {
		id:              info.id,
		kind:            to_c_string(stream_kind_name(info.kind)),
		producer:        to_c_string(&info.producer),
		consumer:        to_c_string(&info.consumer),
		total:           info.total,
		open:            u8::from(info.open),
		modified_ms:     system_time_to_ms(info.modified),
		lines:           info.lines,
		partial:         u8::from(info.partial),
		first_kept_line: info.first_kept_line,
		binary:          u8::from(info.binary),
		has_replaced_by: u8::from(info.replaced_by.is_some()),
		replaced_by:     info.replaced_by.unwrap_or(0),
	}
}

fn pipe_info_list_from_vec(infos: Vec<omp_shell::taps::PipeStreamInfo>) -> OmpPipeStreamInfoList {
	let converted: Vec<OmpPipeStreamInfo> = infos.into_iter().map(pipe_stream_info_to_raw).collect();
	let (items, len) = vec_into_raw(converted);
	OmpPipeStreamInfoList { items, len }
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_new() -> *mut OmpPipeStreams {
	Box::into_raw(Box::new(OmpPipeStreams { taps: Arc::new(PipeTaps::new()) }))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_free(streams: *mut OmpPipeStreams) {
	if !streams.is_null() {
		unsafe { drop(Box::from_raw(streams)) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_stream_info_list_free(list: *mut OmpPipeStreamInfoList) {
	if list.is_null() {
		return;
	}
	let list = unsafe { &mut *list };
	if !list.items.is_null() && list.len > 0 {
		let infos = unsafe { &mut *ptr::slice_from_raw_parts_mut(list.items, list.len) };
		for info in infos {
			free_c_string(info.kind);
			free_c_string(info.producer);
			free_c_string(info.consumer);
		}
		free_boxed_slice(list.items, list.len);
	}
	unsafe { ptr::write(list, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_stream_chunk_free(chunk: *mut OmpPipeStreamChunk) {
	if chunk.is_null() {
		return;
	}
	let chunk = unsafe { &mut *chunk };
	free_boxed_slice(chunk.data, chunk.data_len);
	unsafe { ptr::write(chunk, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_stream_lines_free(lines: *mut OmpPipeStreamLines) {
	if lines.is_null() {
		return;
	}
	let lines = unsafe { &mut *lines };
	free_c_string_array(lines.lines, lines.lines_len);
	free_boxed_slice(lines.clipped, lines.clipped_len);
	unsafe { ptr::write(lines, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_list(
	streams: *const OmpPipeStreams,
	result: *mut OmpPipeStreamInfoList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if streams.is_null() {
			return Err(invalid("streams is null"));
		}
		let infos = unsafe { (*streams).taps.list() };
		unsafe { ptr::write(result, pipe_info_list_from_vec(infos)) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_scan(
	streams: *const OmpPipeStreams,
	result: *mut OmpPipeStreamInfoList,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if streams.is_null() {
			return Err(invalid("streams is null"));
		}
		let infos = unsafe { (*streams).taps.scan() };
		unsafe { ptr::write(result, pipe_info_list_from_vec(infos)) };
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_read(
	streams: *const OmpPipeStreams,
	id: u32,
	from: u64,
	has_from: u8,
	result: *mut OmpPipeStreamChunk,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if streams.is_null() {
			return Err(invalid("streams is null"));
		}
		let Some(read) = (unsafe { (*streams).taps.read(id, (has_from != 0).then_some(from)) })
		else {
			return Ok(());
		};
		let start = read.start;
		let end = read.end;
		let open = u8::from(read.open);
		let (data, data_len) = vec_into_raw(read.data);
		unsafe {
			ptr::write(result, OmpPipeStreamChunk { found: 1, start, end, data, data_len, open });
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pipe_streams_read_lines(
	streams: *const OmpPipeStreams,
	id: u32,
	from_line: u64,
	max_lines: u32,
	newest: u8,
	max_line_bytes: u32,
	result: *mut OmpPipeStreamLines,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if streams.is_null() {
			return Err(invalid("streams is null"));
		}
		let Some(lines) = (unsafe {
			(*streams)
				.taps
				.read_lines(id, from_line, max_lines, newest != 0, max_line_bytes)
		}) else {
			return Ok(());
		};
		let id = lines.id;
		let from = lines.from;
		let first_kept_line = lines.first_kept_line;
		let total = lines.total;
		let partial = u8::from(lines.partial);
		let open = u8::from(lines.open);
		let binary = u8::from(lines.binary);
		let (lines_ptr, lines_len) = to_c_string_array(lines.lines);
		let (clipped_ptr, clipped_len) = vec_into_raw(lines.clipped);
		unsafe {
			ptr::write(result, OmpPipeStreamLines {
				found: 1,
				id,
				from,
				lines: lines_ptr,
				lines_len,
				clipped: clipped_ptr,
				clipped_len,
				first_kept_line,
				total,
				partial,
				open,
				binary,
			});
		}
		Ok(())
	})
}

/// Return a new `OmpPipeStreams` handle over a tracked job's streams; caller
/// frees it with `omp_pipe_streams_free`. NULL when the job is
/// unknown/released.
#[unsafe(no_mangle)]
pub extern "C" fn omp_shell_job_streams(shell: *mut OmpShell, token: u64) -> *mut OmpPipeStreams {
	if shell.is_null() {
		return ptr::null_mut();
	}
	unsafe { (*shell).inner.job_streams(job_token(token)) }
		.map(|taps| Box::into_raw(Box::new(OmpPipeStreams { taps })))
		.unwrap_or(ptr::null_mut())
}
