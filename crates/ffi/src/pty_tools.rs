//! PTY engine primitives over the operating system's terminal backend.
//!
//! The exported ABI owns PTY creation, raw byte output, input/resize/terminate
//! controls, child reaping, and process-tree cleanup. Terminal emulation,
//! keyboard encoding, service lifecycle, and UI event loops remain host
//! responsibilities.

use std::{
	collections::VecDeque,
	ffi::{c_char, c_void},
	io, mem, ptr,
	sync::{
		Arc, Condvar, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	thread::{self, JoinHandle},
	time::{Duration, Instant},
};

#[cfg(unix)]
#[path = "pty_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "pty_win.rs"]
mod platform;

use super::*;

/// Event kind: child spawned and `pid` is valid.
pub const OMP_PTY_EVENT_STARTED: u32 = 1;
/// Event kind: raw output bytes borrowed for the callback duration.
pub const OMP_PTY_EVENT_OUTPUT: u32 = 2;
/// Event kind: child exit result; emitted once after output events.
pub const OMP_PTY_EVENT_EXIT: u32 = 3;

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 40;
const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 400;
const MIN_ROWS: u16 = 5;
const MAX_ROWS: u16 = 200;

const EVENT_QUEUE_CHUNKS: usize = 64;
const READER_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const STUCK_SLAVE_IDLE: Duration = Duration::from_secs(2);
const POST_TERMINATE_DRAIN: Duration = Duration::from_millis(300);
const TERMINATE_GRACE: Duration = Duration::from_millis(1000);

/// One event delivered to an `omp_pty_event_callback`, or returned by
/// `omp_pty_get_exit` / `omp_pty_wait`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPtyEvent {
	pub kind:          u32,
	pub pid:           i32,
	pub data:          *const u8,
	pub data_len:      usize,
	pub settled:       u8,
	pub cancelled:     u8,
	pub timed_out:     u8,
	pub has_exit_code: u8,
	pub exit_code:     i32,
	pub signal:        i32,
}

pub type OmpPtyEventCallback =
	Option<extern "C" fn(event: *const OmpPtyEvent, userdata: *mut c_void)>;

/// Options for `omp_pty_start`. Zero-initialize with
/// `omp_pty_start_options_init` before filling fields.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpPtyStartOptions {
	pub application: *const c_char,
	pub args:        *const *const c_char,
	pub args_len:    usize,
	pub cwd:         *const c_char,
	pub env:         *const OmpEnvVar,
	pub env_len:     usize,
	pub cols:        u16,
	pub rows:        u16,
	pub timeout_ms:  u32,
	pub callback:    OmpPtyEventCallback,
	pub userdata:    *mut c_void,
}

/// One PTY session handle.
pub struct OmpPty {
	inner: Arc<PtyInner>,
}

pub(crate) struct SpawnRequest {
	pub program: String,
	pub args:    Vec<String>,
	pub cwd:     Option<String>,
	pub env:     Vec<(String, String)>,
	pub cols:    u16,
	pub rows:    u16,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExitInfo {
	pub cancelled:     bool,
	pub timed_out:     bool,
	pub has_exit_code: bool,
	pub exit_code:     i32,
	pub signal:        i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminationCause {
	Cancelled,
	TimedOut,
}

#[derive(Clone, Copy, Debug, Default)]
struct TerminationFlags {
	cancelled: bool,
	timed_out: bool,
}

impl TerminationFlags {
	fn from_cause(cause: Option<TerminationCause>) -> Self {
		match cause {
			Some(TerminationCause::Cancelled) => Self { cancelled: true, timed_out: false },
			Some(TerminationCause::TimedOut) => Self { cancelled: false, timed_out: true },
			None => Self::default(),
		}
	}
}

#[derive(Clone, Copy)]
struct CallbackSlot {
	callback: OmpPtyEventCallback,
	userdata: usize,
}

#[derive(Default)]
struct State {
	starting:            bool,
	started:             bool,
	running:             bool,
	pid:                 i32,
	cause:               Option<TerminationCause>,
	termination_started: bool,
	child_exit_recorded: bool,
	finished:            bool,
	exit_info:           Option<ExitInfo>,
	reader_done:         bool,
}

enum EventItem {
	Started(i32),
	Output(Vec<u8>),
	Exit(ExitInfo),
}

#[derive(Default)]
struct EventQueue {
	items:         VecDeque<EventItem>,
	closed:        bool,
	output_closed: bool,
	exit_started:  bool,
	in_callback:   bool,
	generation:    u64,
}

#[derive(Default)]
struct Handles {
	closing: bool,
	list:    Vec<JoinHandle<()>>,
}

struct PtyInner {
	state:          Mutex<State>,
	state_cv:       Condvar,
	queue:          Mutex<EventQueue>,
	queue_cv:       Condvar,
	callback:       Mutex<Option<CallbackSlot>>,
	platform:       Mutex<Option<Arc<platform::Session>>>,
	read_interrupt: Mutex<Option<platform::ReadInterrupt>>,
	stop_reader:    AtomicBool,
	handles:        Mutex<Handles>,
}

impl PtyInner {
	fn new() -> Self {
		Self {
			state:          Mutex::new(State::default()),
			state_cv:       Condvar::new(),
			queue:          Mutex::new(EventQueue::default()),
			queue_cv:       Condvar::new(),
			callback:       Mutex::new(None),
			platform:       Mutex::new(None),
			read_interrupt: Mutex::new(None),
			stop_reader:    AtomicBool::new(false),
			handles:        Mutex::new(Handles::default()),
		}
	}

	fn callback_slot(&self) -> Option<CallbackSlot> {
		*self
			.callback
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	fn set_callback(&self, slot: Option<CallbackSlot>) {
		*self
			.callback
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = slot;
	}

	fn platform_session(&self) -> Option<Arc<platform::Session>> {
		self
			.platform
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}

	fn read_interrupt(&self) -> Option<platform::ReadInterrupt> {
		self
			.read_interrupt
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}

	fn spawn_tracked<F>(&self, name: &str, run: F) -> bool
	where
		F: FnOnce() + Send + 'static,
	{
		let mut handles = self
			.handles
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if handles.closing {
			return false;
		}
		match thread::Builder::new().name(name.to_owned()).spawn(run) {
			Ok(handle) => {
				handles.list.push(handle);
				true
			},
			Err(_) => false,
		}
	}

	fn enqueue_output(&self, data: Vec<u8>) -> bool {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		while !queue.closed && !queue.output_closed && queue.items.len() >= EVENT_QUEUE_CHUNKS {
			queue = self
				.queue_cv
				.wait(queue)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
		if queue.closed || queue.output_closed {
			return false;
		}
		queue.items.push_back(EventItem::Output(data));
		queue.generation = queue.generation.wrapping_add(1);
		self.queue_cv.notify_all();
		true
	}

	fn enqueue_control(&self, item: EventItem) -> bool {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		while !queue.closed && queue.items.len() >= EVENT_QUEUE_CHUNKS {
			queue = self
				.queue_cv
				.wait(queue)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
		if queue.closed {
			return false;
		}
		queue.items.push_back(item);
		queue.generation = queue.generation.wrapping_add(1);
		self.queue_cv.notify_all();
		true
	}

	fn close_output(&self) {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		queue.output_closed = true;
		self.queue_cv.notify_all();
	}

	fn wait_exit_started(&self) -> bool {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		while !queue.exit_started && !queue.closed {
			queue = self
				.queue_cv
				.wait(queue)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
		!queue.closed
	}

	fn wait_queue_drained(&self) {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		while !queue.closed && (queue.in_callback || !queue.items.is_empty()) {
			queue = self
				.queue_cv
				.wait(queue)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
	}

	fn close_queue(&self) {
		let mut queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		queue.closed = true;
		self.queue_cv.notify_all();
	}

	fn queue_activity(&self) -> (bool, bool, u64) {
		let queue = self
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		(queue.items.is_empty(), queue.in_callback, queue.generation)
	}

	fn wait_for_reader_done(&self, terminating: bool) -> bool {
		let mut last_generation = self.queue_activity().2;
		let mut last_progress = Instant::now();
		loop {
			{
				let state = self
					.state
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				if state.reader_done {
					return false;
				}
			}
			let (empty, in_callback, generation) = self.queue_activity();
			if !empty || in_callback || generation != last_generation {
				last_generation = generation;
				last_progress = Instant::now();
			}
			let idle = last_progress.elapsed();
			if empty && !in_callback {
				if terminating && idle >= POST_TERMINATE_DRAIN {
					return true;
				}
				if !terminating && idle >= STUCK_SLAVE_IDLE {
					return true;
				}
			}
			let state = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if state.reader_done {
				return false;
			}
			let _ = self
				.state_cv
				.wait_timeout(state, READER_POLL_TIMEOUT)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
	}

	fn request_termination(self: &Arc<Self>, cause: TerminationCause) {
		{
			let mut state = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if !state.running || state.child_exit_recorded || state.finished || state.cause.is_some() {
				return;
			}
			state.cause = Some(cause);
			state.termination_started = true;
			self.state_cv.notify_all();
		}
		if let Some(session) = self.platform_session() {
			session.signal_terminate();
		}
		let inner = Arc::clone(self);
		if !self.spawn_tracked("omp-pty-term", move || escalation_loop(inner))
			&& let Some(session) = self.platform_session()
		{
			session.signal_kill();
		}
	}

	fn request_kill(self: &Arc<Self>) {
		{
			let mut state = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if !state.running || state.child_exit_recorded || state.finished {
				return;
			}
			if state.cause.is_none() {
				state.cause = Some(TerminationCause::Cancelled);
			}
			state.termination_started = true;
			self.state_cv.notify_all();
		}
		if let Some(session) = self.platform_session() {
			session.signal_kill();
		}
	}

	fn shutdown_for_free(&self) {
		self
			.handles
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.closing = true;
		let started = {
			let state = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			state.started
		};
		if started {
			if let Some(session) = self.platform_session() {
				let should_kill = {
					let state = self
						.state
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner);
					state.running && !state.child_exit_recorded && !state.finished
				};
				if should_kill {
					{
						let mut state = self
							.state
							.lock()
							.unwrap_or_else(std::sync::PoisonError::into_inner);
						if state.cause.is_none() {
							state.cause = Some(TerminationCause::Cancelled);
						}
						state.termination_started = true;
						self.state_cv.notify_all();
					}
					session.signal_kill();
				}
			}
			{
				let mut state = self
					.state
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				while !state.finished {
					state = self
						.state_cv
						.wait(state)
						.unwrap_or_else(std::sync::PoisonError::into_inner);
				}
			}
			self.wait_queue_drained();
		}
		self.stop_reader.store(true, Ordering::SeqCst);
		if let Some(interrupt) = self.read_interrupt() {
			interrupt.interrupt();
		}
		self.close_queue();
		let handles = {
			let mut handles = self
				.handles
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			handles.closing = true;
			mem::take(&mut handles.list)
		};
		for handle in handles {
			let _ = handle.join();
		}
		if let Some(session) = self.platform_session() {
			session.cleanup();
		}
		let mut state = self
			.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.running = false;
		self.state_cv.notify_all();
	}
}

fn dispatcher_loop(inner: Arc<PtyInner>) {
	loop {
		let item = {
			let mut queue = inner
				.queue
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			loop {
				if queue.closed {
					return;
				}
				if let Some(item) = queue.items.pop_front() {
					queue.in_callback = true;
					if matches!(item, EventItem::Exit(_)) {
						queue.exit_started = true;
					}
					queue.generation = queue.generation.wrapping_add(1);
					inner.queue_cv.notify_all();
					break item;
				}
				queue = inner
					.queue_cv
					.wait(queue)
					.unwrap_or_else(std::sync::PoisonError::into_inner);
			}
		};
		if let Some(slot) = inner.callback_slot()
			&& let Some(callback) = slot.callback
		{
			let userdata = slot.userdata as *mut c_void;
			match item {
				EventItem::Started(pid) => {
					let event = OmpPtyEvent {
						kind: OMP_PTY_EVENT_STARTED,
						pid,
						data: ptr::null(),
						data_len: 0,
						settled: 0,
						cancelled: 0,
						timed_out: 0,
						has_exit_code: 0,
						exit_code: 0,
						signal: 0,
					};
					callback(&raw const event, userdata);
				},
				EventItem::Output(data) => {
					let event = OmpPtyEvent {
						kind:          OMP_PTY_EVENT_OUTPUT,
						pid:           0,
						data:          data.as_ptr(),
						data_len:      data.len(),
						settled:       0,
						cancelled:     0,
						timed_out:     0,
						has_exit_code: 0,
						exit_code:     0,
						signal:        0,
					};
					callback(&raw const event, userdata);
				},
				EventItem::Exit(info) => {
					let event = exit_event(info);
					callback(&raw const event, userdata);
				},
			}
		}
		let mut queue = inner
			.queue
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		queue.in_callback = false;
		queue.generation = queue.generation.wrapping_add(1);
		inner.queue_cv.notify_all();
	}
}

fn reader_loop(
	inner: Arc<PtyInner>,
	mut reader: platform::Reader,
	interrupt: platform::ReadInterrupt,
) {
	interrupt.arm_current_thread();
	loop {
		match reader.read_interruptible(&inner.stop_reader) {
			Ok(Some(bytes)) if !bytes.is_empty() => {
				if !inner.enqueue_output(bytes) {
					break;
				}
			},
			Ok(Some(_)) => {},
			Ok(None) => break,
			Err(_) => break,
		}
	}
	let mut state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	state.reader_done = true;
	inner.state_cv.notify_all();
}

fn waiter_loop(
	inner: Arc<PtyInner>,
	child: platform::ChildWaiter,
	session: Arc<platform::Session>,
	interrupt: platform::ReadInterrupt,
) {
	let raw_exit = child.wait();
	let flags = {
		let mut state = inner
			.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.child_exit_recorded = true;
		state.running = false;
		let flags = TerminationFlags::from_cause(state.cause);
		inner.state_cv.notify_all();
		flags
	};
	let terminating = flags.cancelled || flags.timed_out;
	session.after_root_exit(terminating);
	let abandoned = inner.wait_for_reader_done(terminating);
	inner.close_output();
	if abandoned {
		inner.stop_reader.store(true, Ordering::SeqCst);
		interrupt.interrupt();
	}
	session.cleanup();
	let exit_info = match raw_exit {
		Ok(mut info) => {
			info.cancelled = flags.cancelled;
			info.timed_out = flags.timed_out;
			info
		},
		Err(_) => ExitInfo {
			cancelled:     flags.cancelled,
			timed_out:     flags.timed_out,
			has_exit_code: false,
			exit_code:     0,
			signal:        0,
		},
	};
	if inner.enqueue_control(EventItem::Exit(exit_info)) {
		inner.wait_exit_started();
	}
	let mut state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	state.exit_info = Some(exit_info);
	state.finished = true;
	inner.state_cv.notify_all();
}

fn watcher_loop(inner: Arc<PtyInner>, deadline: Option<Instant>, cancel: Option<Arc<CancelState>>) {
	loop {
		let state = inner
			.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if state.finished || state.child_exit_recorded {
			return;
		}
		if cancel.as_ref().is_some_and(|state| state.is_aborted()) {
			drop(state);
			inner.request_termination(TerminationCause::Cancelled);
			return;
		}
		let now = Instant::now();
		let wait = match deadline {
			Some(deadline) => {
				if now >= deadline {
					drop(state);
					inner.request_termination(TerminationCause::TimedOut);
					return;
				}
				(deadline - now).min(READER_POLL_TIMEOUT)
			},
			None => READER_POLL_TIMEOUT,
		};
		let _ = inner
			.state_cv
			.wait_timeout(state, wait)
			.unwrap_or_else(std::sync::PoisonError::into_inner);
	}
}

fn escalation_loop(inner: Arc<PtyInner>) {
	let deadline = Instant::now() + TERMINATE_GRACE;
	let mut state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	loop {
		if state.finished || state.child_exit_recorded || state.cause.is_none() {
			return;
		}
		let now = Instant::now();
		if now >= deadline {
			break;
		}
		let (guard, _) = inner
			.state_cv
			.wait_timeout(state, deadline - now)
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state = guard;
	}
	drop(state);
	if let Some(session) = inner.platform_session() {
		session.signal_kill();
	}
}

fn exit_event(info: ExitInfo) -> OmpPtyEvent {
	OmpPtyEvent {
		kind:          OMP_PTY_EVENT_EXIT,
		pid:           0,
		data:          ptr::null(),
		data_len:      0,
		settled:       1,
		cancelled:     u8::from(info.cancelled),
		timed_out:     u8::from(info.timed_out),
		has_exit_code: u8::from(info.has_exit_code),
		exit_code:     info.exit_code,
		signal:        info.signal,
	}
}

fn normalize_dimensions(cols: u16, rows: u16) -> (u16, u16) {
	let cols = if cols == 0 {
		DEFAULT_COLS
	} else {
		cols.clamp(MIN_COLS, MAX_COLS)
	};
	let rows = if rows == 0 {
		DEFAULT_ROWS
	} else {
		rows.clamp(MIN_ROWS, MAX_ROWS)
	};
	(cols, rows)
}

struct ParsedStart {
	request:    SpawnRequest,
	timeout_ms: u32,
	callback:   CallbackSlot,
	cancel:     Option<Arc<CancelState>>,
}

fn parse_start_options(
	options: *const OmpPtyStartOptions,
	cancel: *const OmpCancel,
) -> Result<ParsedStart, FfiError> {
	if options.is_null() {
		return Err(invalid("options is null"));
	}
	let options = unsafe { &*options };
	let application = parse_required_cstr(options.application, "options.application")?;
	if application.is_empty() {
		return Err(invalid("options.application must not be empty"));
	}
	let args = parse_string_array(options.args, options.args_len, "options.args")?;
	let cwd = parse_optional_cstr(options.cwd, "options.cwd")?;
	if cwd.as_deref() == Some("") {
		return Err(invalid("options.cwd must not be empty"));
	}
	let env = parse_env_vars(options.env, options.env_len)?;
	let (cols, rows) = normalize_dimensions(options.cols, options.rows);
	Ok(ParsedStart {
		request:    SpawnRequest { program: application, args, cwd, env, cols, rows },
		timeout_ms: options.timeout_ms,
		callback:   CallbackSlot { callback: options.callback, userdata: options.userdata as usize },
		cancel:     cancel_state(cancel),
	})
}

fn parse_env_vars(ptr: *const OmpEnvVar, len: usize) -> Result<Vec<(String, String)>, FfiError> {
	if len == 0 {
		return Ok(Vec::new());
	}
	if ptr.is_null() {
		return Err(invalid(format!("options.env is null but its length is {len}")));
	}
	let entries = unsafe { std::slice::from_raw_parts(ptr, len) };
	let mut parsed = Vec::with_capacity(len);
	for (index, entry) in entries.iter().enumerate() {
		let key = parse_required_cstr(entry.key, &format!("options.env[{index}].key"))?;
		if key.is_empty() {
			return Err(invalid(format!("options.env[{index}].key is empty")));
		}
		let value = parse_required_cstr(entry.value, &format!("options.env[{index}].value"))?;
		parsed.push((key, value));
	}
	Ok(parsed)
}

fn write_exit_result(result: *mut OmpPtyEvent, info: ExitInfo) {
	unsafe { ptr::write(result, exit_event(info)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_start_options_init(options: *mut OmpPtyStartOptions) {
	if !options.is_null() {
		unsafe { ptr::write(options, mem::zeroed()) };
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_new(error: *mut OmpError) -> *mut OmpPty {
	clear_error(error);
	Box::into_raw(Box::new(OmpPty { inner: Arc::new(PtyInner::new()) }))
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_free(pty: *mut OmpPty) {
	if pty.is_null() {
		return;
	}
	let boxed = unsafe { Box::from_raw(pty) };
	boxed.inner.shutdown_for_free();
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_start(
	pty: *mut OmpPty,
	options: *const OmpPtyStartOptions,
	cancel: *const OmpCancel,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		let inner = unsafe { Arc::clone(&(*pty).inner) };
		let parsed = parse_start_options(options, cancel)?;
		if parsed
			.cancel
			.as_ref()
			.is_some_and(|state| state.is_aborted())
		{
			return Err(FfiError::new(OMP_ERR_CANCELLED, "PTY start cancelled"));
		}
		{
			let mut state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if state.starting || state.started {
				return Err(invalid("PTY handle has already been started"));
			}
			state.starting = true;
		}
		inner.set_callback(Some(parsed.callback));
		let spawned = match platform::spawn(parsed.request) {
			Ok(spawned) => spawned,
			Err(err) => {
				inner.set_callback(None);
				let mut state = inner
					.state
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				state.starting = false;
				let code = if err.kind() == io::ErrorKind::InvalidInput {
					OMP_ERR_INVALID_ARGUMENT
				} else {
					OMP_ERR_IO
				};
				return Err(FfiError::new(code, format!("PTY start failed: {err}")));
			},
		};
		let pid = spawned.pid;
		{
			let mut platform = inner
				.platform
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			*platform = Some(Arc::clone(&spawned.session));
		}
		{
			let mut interrupt = inner
				.read_interrupt
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			*interrupt = Some(spawned.interrupt.clone());
		}
		{
			let mut state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			state.starting = false;
			state.started = true;
			state.running = true;
			state.pid = pid;
			inner.state_cv.notify_all();
		}

		let dispatcher_inner = Arc::clone(&inner);
		if !inner.spawn_tracked("omp-pty-events", move || dispatcher_loop(dispatcher_inner)) {
			return Err(start_thread_failure(&inner, &spawned.session));
		}
		inner.enqueue_control(EventItem::Started(pid));
		let reader_inner = Arc::clone(&inner);
		let reader_interrupt = spawned.interrupt.clone();
		if !inner.spawn_tracked("omp-pty-reader", move || {
			reader_loop(reader_inner, spawned.reader, reader_interrupt);
		}) {
			return Err(start_thread_failure(&inner, &spawned.session));
		}
		let waiter_inner = Arc::clone(&inner);
		let waiter_session = Arc::clone(&spawned.session);
		let waiter_interrupt = spawned.interrupt.clone();
		if !inner.spawn_tracked("omp-pty-waiter", move || {
			waiter_loop(waiter_inner, spawned.child, waiter_session, waiter_interrupt);
		}) {
			return Err(start_thread_failure(&inner, &spawned.session));
		}
		if parsed.timeout_ms != 0 || parsed.cancel.is_some() {
			let deadline = (parsed.timeout_ms != 0)
				.then(|| Instant::now() + Duration::from_millis(u64::from(parsed.timeout_ms)));
			let watcher_inner = Arc::clone(&inner);
			let cancel = parsed.cancel.clone();
			if !inner
				.spawn_tracked("omp-pty-watch", move || watcher_loop(watcher_inner, deadline, cancel))
			{
				return Err(start_thread_failure(&inner, &spawned.session));
			}
		}
		if parsed
			.cancel
			.as_ref()
			.is_some_and(|state| state.is_aborted())
		{
			inner.request_termination(TerminationCause::Cancelled);
		}
		Ok(())
	})
}

fn start_thread_failure(inner: &Arc<PtyInner>, session: &Arc<platform::Session>) -> FfiError {
	session.signal_kill();
	session.cleanup();
	inner.close_output();
	inner.close_queue();
	inner.stop_reader.store(true, Ordering::SeqCst);
	if let Some(interrupt) = inner.read_interrupt() {
		interrupt.interrupt();
	}
	let handles = {
		let mut handles = inner
			.handles
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		handles.closing = true;
		mem::take(&mut handles.list)
	};
	for handle in handles {
		let _ = handle.join();
	}
	let mut state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	state.starting = false;
	state.started = false;
	state.running = false;
	FfiError::new(OMP_ERR_OTHER, "failed to spawn PTY worker thread")
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_write(
	pty: *mut OmpPty,
	data: *const u8,
	len: usize,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		if len != 0 && data.is_null() {
			return Err(invalid("data is null but len is non-zero"));
		}
		let inner = unsafe { &(*pty).inner };
		{
			let state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if !state.running {
				return Err(invalid("PTY is not running"));
			}
		}
		if len == 0 {
			return Ok(());
		}
		let bytes = unsafe { std::slice::from_raw_parts(data, len) };
		let Some(session) = inner.platform_session() else {
			return Err(invalid("PTY is not running"));
		};
		session
			.write(bytes)
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("PTY write failed: {err}")))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_resize(
	pty: *mut OmpPty,
	cols: u16,
	rows: u16,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		let inner = unsafe { &(*pty).inner };
		let running = {
			let state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			state.running
		};
		if !running {
			return Ok(());
		}
		let Some(session) = inner.platform_session() else {
			return Ok(());
		};
		let (cols, rows) = normalize_dimensions(cols, rows);
		session
			.resize(cols, rows)
			.map_err(|err| FfiError::new(OMP_ERR_IO, format!("PTY resize failed: {err}")))
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_terminate(pty: *mut OmpPty, error: *mut OmpError) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		let inner = unsafe { &(*pty).inner };
		inner.request_termination(TerminationCause::Cancelled);
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_kill(pty: *mut OmpPty, error: *mut OmpError) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		let inner = unsafe { &(*pty).inner };
		inner.request_kill();
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_pid(pty: *const OmpPty) -> i32 {
	if pty.is_null() {
		return 0;
	}
	let inner = unsafe { &(*pty).inner };
	let state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	if state.running { state.pid } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_is_running(pty: *const OmpPty) -> u8 {
	if pty.is_null() {
		return 0;
	}
	let inner = unsafe { &(*pty).inner };
	let state = inner
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	u8::from(state.running)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_get_exit(
	pty: *mut OmpPty,
	result: *mut OmpPtyEvent,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		write_zeroed(result)?;
		let inner = unsafe { &(*pty).inner };
		let info = {
			let state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if state.finished {
				state.exit_info
			} else {
				None
			}
		};
		if let Some(info) = info {
			write_exit_result(result, info);
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_wait(
	pty: *mut OmpPty,
	timeout_ms: u32,
	cancel: *const OmpCancel,
	result: *mut OmpPtyEvent,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		if pty.is_null() {
			return Err(invalid("pty is null"));
		}
		write_zeroed(result)?;
		let inner = unsafe { Arc::clone(&(*pty).inner) };
		let cancel = cancel_state(cancel);
		let deadline =
			(timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(u64::from(timeout_ms)));
		loop {
			let state = inner
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if !state.started {
				return Err(invalid("PTY is not started"));
			}
			if state.finished {
				let info = state.exit_info.unwrap_or_default();
				drop(state);
				write_exit_result(result, info);
				return Ok(());
			}
			if cancel.as_ref().is_some_and(|state| state.is_aborted()) {
				drop(state);
				inner.request_termination(TerminationCause::Cancelled);
				return Err(FfiError::new(OMP_ERR_CANCELLED, "PTY wait cancelled"));
			}
			let now = Instant::now();
			let wait = match deadline {
				Some(deadline) => {
					if now >= deadline {
						return Err(FfiError::new(OMP_ERR_TIMEOUT, "PTY wait timed out"));
					}
					(deadline - now).min(READER_POLL_TIMEOUT)
				},
				None => READER_POLL_TIMEOUT,
			};
			let _ = inner
				.state_cv
				.wait_timeout(state, wait)
				.unwrap_or_else(std::sync::PoisonError::into_inner);
		}
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_pty_awaits_input(pty: *const OmpPty) -> i32 {
	if pty.is_null() {
		return -1;
	}
	let inner = unsafe { &(*pty).inner };
	let running = {
		let state = inner
			.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.running
	};
	if !running {
		return 0;
	}
	let Some(session) = inner.platform_session() else {
		return -1;
	};
	match session.awaits_input() {
		Some(true) => 1,
		Some(false) => 0,
		None => -1,
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::{ffi::CString, sync::Mutex, time::Instant};

	use super::*;

	#[derive(Default)]
	struct Capture {
		data:   Vec<u8>,
		events: Vec<u32>,
		exit:   Option<ExitInfo>,
	}

	extern "C" fn on_event(event: *const OmpPtyEvent, userdata: *mut c_void) {
		if event.is_null() || userdata.is_null() {
			return;
		}
		// SAFETY: tests pass a live Box<Mutex<Capture>> as userdata until after
		// omp_pty_free returns; events are valid for this call.
		let (event, capture) = unsafe { (&*event, &*(userdata.cast::<Mutex<Capture>>())) };
		let mut capture = capture
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		capture.events.push(event.kind);
		match event.kind {
			OMP_PTY_EVENT_OUTPUT => {
				// SAFETY: data/data_len describe the callback-borrowed chunk.
				let bytes = unsafe { std::slice::from_raw_parts(event.data, event.data_len) };
				capture.data.extend_from_slice(bytes);
			},
			OMP_PTY_EVENT_EXIT => {
				capture.exit = Some(ExitInfo {
					cancelled:     event.cancelled != 0,
					timed_out:     event.timed_out != 0,
					has_exit_code: event.has_exit_code != 0,
					exit_code:     event.exit_code,
					signal:        event.signal,
				});
			},
			_ => {},
		}
	}

	fn spawn(argv: &[&str], timeout_ms: u32, capture: *mut Mutex<Capture>) -> *mut OmpPty {
		let app = CString::new(argv[0]).expect("application");
		let args: Vec<CString> = argv[1..]
			.iter()
			.map(|arg| CString::new(*arg).expect("argument"))
			.collect();
		let arg_ptrs: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
		let mut options = unsafe { mem::zeroed::<OmpPtyStartOptions>() };
		options.application = app.as_ptr();
		options.args = arg_ptrs.as_ptr();
		options.args_len = arg_ptrs.len();
		options.timeout_ms = timeout_ms;
		options.callback = Some(on_event);
		options.userdata = capture.cast::<c_void>();
		let pty = omp_pty_new(ptr::null_mut());
		let mut error = OmpError { code: 0, message: ptr::null_mut() };
		let status = omp_pty_start(pty, &options, ptr::null(), &raw mut error);
		assert_eq!(status, OMP_OK, "start error: {:?}", error.message);
		omp_error_free(&raw mut error);
		pty
	}

	#[test]
	fn raw_output_is_preserved_and_exit_is_reported_once() {
		let capture = Box::into_raw(Box::new(Mutex::new(Capture::default())));
		let pty = spawn(
			&[
				"/bin/sh",
				"-c",
				"stty -opost; printf '\\033[31mred\\033[0m\\r\\n'; printf 'héllo'; exit 3",
			],
			0,
			capture,
		);
		let mut result = unsafe { mem::zeroed::<OmpPtyEvent>() };
		let mut error = OmpError { code: 0, message: ptr::null_mut() };
		let status = omp_pty_wait(pty, 5_000, ptr::null(), &raw mut result, &raw mut error);
		assert_eq!(status, OMP_OK, "wait error: {:?}", error.message);
		assert_eq!(result.kind, OMP_PTY_EVENT_EXIT);
		assert_eq!(result.settled, 1);
		assert_eq!(result.cancelled, 0);
		assert_eq!(result.timed_out, 0);
		assert_eq!(result.has_exit_code, 1);
		assert_eq!(result.exit_code, 3);
		assert_eq!(result.signal, 0);
		omp_pty_free(pty);
		omp_error_free(&raw mut error);
		// SAFETY: pty_free waited for callbacks and we still own the capture.
		let capture = unsafe { Box::from_raw(capture) }
			.into_inner()
			.expect("capture lock");
		assert_eq!(capture.events.first().copied(), Some(OMP_PTY_EVENT_STARTED));
		assert_eq!(capture.events.last().copied(), Some(OMP_PTY_EVENT_EXIT));
		assert_eq!(
			capture
				.events
				.iter()
				.filter(|event| **event == OMP_PTY_EVENT_EXIT)
				.count(),
			1
		);
		assert_eq!(capture.data, b"\x1b[31mred\x1b[0m\r\nh\xc3\xa9llo");
		assert_eq!(capture.exit.map(|exit| exit.exit_code), Some(3));
	}

	#[test]
	fn start_deadline_terminates_and_marks_timed_out() {
		let capture = Box::into_raw(Box::new(Mutex::new(Capture::default())));
		let started = Instant::now();
		let pty = spawn(&["/bin/sh", "-c", "sleep 10"], 120, capture);
		let mut result = unsafe { mem::zeroed::<OmpPtyEvent>() };
		let mut error = OmpError { code: 0, message: ptr::null_mut() };
		let status = omp_pty_wait(pty, 5_000, ptr::null(), &raw mut result, &raw mut error);
		assert_eq!(status, OMP_OK, "wait error: {:?}", error.message);
		assert_eq!(result.settled, 1);
		assert_eq!(result.timed_out, 1);
		assert_eq!(result.cancelled, 0);
		assert!(started.elapsed() < Duration::from_secs(4));
		omp_pty_free(pty);
		omp_error_free(&raw mut error);
		// SAFETY: owned test capture.
		drop(unsafe { Box::from_raw(capture) });
	}
}
