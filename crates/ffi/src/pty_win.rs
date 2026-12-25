//! Windows PTY backend over ConPTY.
//!
//! Mirrors `crates/natives/src/pty/conpty.rs` without the N-API layer, adds a
//! per-session Job Object (kill-on-close) for whole-tree cleanup, and exposes
//! raw byte reads. Closing a pseudoconsole can block until its output drains,
//! so cleanup runs that call on a helper thread with a bounded wait.

use std::{
	collections::BTreeMap,
	ffi::{OsStr, OsString, c_void},
	fs::File,
	io::{self, Read as _, Write as _},
	iter, mem,
	os::windows::{
		ffi::OsStrExt as _,
		io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
	},
	path::{Path, PathBuf},
	ptr,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, AtomicU32, Ordering},
		mpsc,
	},
	thread::{self, JoinHandle},
	time::Duration,
};

use omp_shell::proctree::{KILL_SIGNAL, Process as ProctreeProcess, TerminationTargets};
use windows_sys::{
	Win32::{
		Foundation::{
			CloseHandle, ERROR_BROKEN_PIPE, ERROR_OPERATION_ABORTED, HANDLE, HMODULE,
			INVALID_HANDLE_VALUE, WAIT_FAILED,
		},
		System::{
			Console::{COORD, HPCON, PSEUDOCONSOLE_INHERIT_CURSOR},
			IO::CancelSynchronousIo,
			JobObjects::{
				AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
				JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
				SetInformationJobObject, TerminateJobObject,
			},
			LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
			Pipes::CreatePipe,
			Threading::{
				CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
				DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentThreadId,
				GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
				LPPROC_THREAD_ATTRIBUTE_LIST, OpenThread, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
				PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
				THREAD_TERMINATE, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
			},
		},
	},
	core::{HRESULT, s, w},
};

use super::{ExitInfo, SpawnRequest};

pub(crate) struct Spawned {
	pub pid:       i32,
	pub session:   Arc<Session>,
	pub reader:    Reader,
	pub interrupt: ReadInterrupt,
	pub child:     ChildWaiter,
}

pub(crate) struct Session {
	input:        Mutex<Option<File>>,
	console:      Mutex<Option<Console>>,
	job:          Mutex<Option<OwnedHandle>>,
	targets:      Mutex<TerminationTargets>,
	pinned:       Option<ProctreeProcess>,
	io_closed:    AtomicBool,
	close_thread: Mutex<Option<(JoinHandle<()>, mpsc::Receiver<()>)>>,
}

pub(crate) struct Reader {
	file: File,
}

#[derive(Clone)]
pub(crate) struct ReadInterrupt {
	tid: Arc<AtomicU32>,
}

impl ReadInterrupt {
	pub fn arm_current_thread(&self) {
		// SAFETY: GetCurrentThreadId has no preconditions.
		let tid = unsafe { GetCurrentThreadId() };
		self.tid.store(tid, Ordering::SeqCst);
	}

	pub fn interrupt(&self) {
		let tid = self.tid.load(Ordering::SeqCst);
		if tid == 0 {
			return;
		}
		// SAFETY: OpenThread returns an owned handle or null; CloseHandle
		// releases it. CancelSynchronousIo targets the reader thread only.
		unsafe {
			let handle = OpenThread(THREAD_TERMINATE, 0, tid);
			if !handle.is_null() {
				CancelSynchronousIo(handle);
				CloseHandle(handle);
			}
		}
	}
}

pub(crate) struct ChildWaiter {
	process: Process,
}

pub(crate) fn spawn(request: SpawnRequest) -> io::Result<Spawned> {
	let cwd = match request.cwd.as_deref() {
		Some("") => {
			return Err(io::Error::new(io::ErrorKind::InvalidInput, "cwd must not be empty"));
		},
		Some(cwd) => {
			let path = PathBuf::from(cwd);
			if !path.is_dir() {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					format!("cwd is not a directory: {cwd}"),
				));
			}
			let path = if path.is_relative() {
				std::env::current_dir()?.join(path)
			} else {
				path
			};
			Some(path)
		},
		None => None,
	};
	let mut env = Env::inherited();
	for (key, value) in &request.env {
		env.set(key, value);
	}
	let program = resolve(&request.program, &env);
	let application = wide(program.as_os_str())?;
	let mut line = command_line(&program, &request.args)?;
	let env_block = environment_block(&env)?;
	let dir = cwd
		.as_deref()
		.map(|dir| wide(dir.as_os_str()))
		.transpose()?;

	let pty = open_with_timeout(request.cols, request.rows)?;
	let ConPty { console, input, output } = pty;
	let (process, thread) =
		match create_process_suspended(&console, &application, &mut line, &env_block, dir.as_deref())
		{
			Ok(started) => started,
			Err(err) => {
				// Avoid letting ClosePseudoConsole block the start call while a
				// failed launch's pipes are still open.
				let console = console;
				drop(output);
				drop(input);
				let _ = thread::Builder::new()
					.name("omp-pty-close".into())
					.spawn(move || drop(console));
				return Err(err);
			},
		};
	let job = match create_job() {
		Ok(job) => {
			// SAFETY: both handles are live; assignment does not consume them.
			if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.handle.as_raw_handle()) }
				!= 0
			{
				Some(job)
			} else {
				None
			}
		},
		Err(_) => None,
	};
	// SAFETY: thread is the suspended primary thread of the new process.
	if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
		let error = io::Error::last_os_error();
		if let Some(job) = &job {
			// SAFETY: job is a live job object holding the suspended process.
			unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
		}
		// SAFETY: process is our live child handle.
		unsafe { TerminateProcess(process.handle.as_raw_handle(), 1) };
		return Err(error);
	}
	drop(thread);
	let pid = i32::try_from(process.pid).unwrap_or(i32::MAX);

	let mut input = input;
	{
		let writer = &mut input;
		let _ = writer.write_all(b"\x1b[1;1R");
		let _ = writer.flush();
	}

	let mut targets = TerminationTargets::new();
	let pinned = ProctreeProcess::from_pid(pid);
	if let Some(process) = &pinned {
		targets.add_process(process.clone());
	} else {
		targets.add_pid(pid);
	}
	let session = Arc::new(Session {
		input: Mutex::new(Some(input)),
		console: Mutex::new(Some(console)),
		job: Mutex::new(job),
		targets: Mutex::new(targets),
		pinned,
		io_closed: AtomicBool::new(false),
		close_thread: Mutex::new(None),
	});
	let interrupt = ReadInterrupt { tid: Arc::new(AtomicU32::new(0)) };
	Ok(Spawned {
		pid,
		session,
		reader: Reader { file: output },
		interrupt,
		child: ChildWaiter { process },
	})
}

impl Session {
	pub fn write(&self, data: &[u8]) -> io::Result<()> {
		let guard = self
			.input
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Some(file) = guard.as_ref() else {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY is not running"));
		};
		if self.io_closed.load(Ordering::Acquire) {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY is no longer running"));
		}
		let mut file = file;
		file.write_all(data)
	}

	pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
		let guard = self
			.console
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Some(console) = guard.as_ref() else {
			return Ok(());
		};
		console.resize(cols, rows)
	}

	pub fn signal_terminate(&self) {
		// Windows has no polite terminal signal equivalent here: terminate the
		// process tree immediately, as the upstream N-API implementation does.
		self.kill_tree();
	}

	pub fn signal_kill(&self) {
		self.kill_tree();
	}

	fn kill_tree(&self) {
		if let Some(job) = self
			.job
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.as_ref()
		{
			// SAFETY: job is a live job object; TerminateJobObject kills every
			// process assigned to it.
			unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
		}
		let mut targets = self
			.targets
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		targets.signal(KILL_SIGNAL);
		if let Some(process) = &self.pinned {
			let _ = process.signal(KILL_SIGNAL);
		}
	}

	pub fn after_root_exit(&self, terminating: bool) {
		self.io_closed.store(true, Ordering::SeqCst);
		if terminating {
			self.kill_tree();
		}
		let _ = self
			.input
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		self.begin_close_console();
	}

	pub fn cleanup(&self) {
		self.io_closed.store(true, Ordering::SeqCst);
		let _ = self
			.input
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		// Closing the job with KILL_ON_JOB_CLOSE reaps any remaining
		// descendants of a naturally-exited root too.
		let _ = self
			.job
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		self.begin_close_console();
		let close = self
			.close_thread
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		if let Some((handle, done)) = close {
			if done.recv_timeout(Duration::from_secs(2)).is_ok() {
				let _ = handle.join();
			} else {
				// ClosePseudoConsole wedged; detach the helper rather than
				// blocking cleanup forever.
				drop(handle);
			}
		}
	}

	fn begin_close_console(&self) {
		let console = self
			.console
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
		let Some(console) = console else {
			return;
		};
		let mut slot = self
			.close_thread
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if slot.is_some() {
			// Already closing on a helper thread; let that helper own this
			// console too by dropping it here (the API has one console).
			drop(console);
			return;
		}
		let (tx, rx) = mpsc::sync_channel(1);
		let handle = thread::Builder::new()
			.name("omp-pty-close".into())
			.spawn(move || {
				drop(console);
				let _ = tx.send(());
			});
		if let Ok(handle) = handle {
			*slot = Some((handle, rx));
		}
	}

	pub fn awaits_input(&self) -> Option<bool> {
		None
	}
}

impl Reader {
	pub fn read_interruptible(&mut self, stop: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
		loop {
			if stop.load(Ordering::Acquire) {
				return Ok(None);
			}
			let mut buffer = vec![0u8; 64 * 1024];
			match self.file.read(&mut buffer) {
				Ok(0) => return Ok(None),
				Ok(read) => {
					buffer.truncate(read);
					return Ok(Some(buffer));
				},
				Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
				Err(err) => {
					if stop.load(Ordering::Acquire)
						|| matches!(
							err.kind(),
							io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionAborted
						)
						|| matches!(
							err.raw_os_error().map(|code| code as u32),
							Some(ERROR_BROKEN_PIPE) | Some(ERROR_OPERATION_ABORTED)
						) {
						return Ok(None);
					}
					return Err(err);
				},
			}
		}
	}
}

impl ChildWaiter {
	pub fn wait(self) -> io::Result<ExitInfo> {
		// SAFETY: process.handle is a live process handle.
		let wait = unsafe { WaitForSingleObject(self.process.handle.as_raw_handle(), INFINITE) };
		if wait == WAIT_FAILED {
			return Err(io::Error::last_os_error());
		}
		let mut code = 0_u32;
		// SAFETY: live process handle and a valid out-parameter.
		if unsafe { GetExitCodeProcess(self.process.handle.as_raw_handle(), &raw mut code) } == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(ExitInfo {
			cancelled:     false,
			timed_out:     false,
			has_exit_code: true,
			exit_code:     i32::try_from(code).unwrap_or(i32::MAX),
			signal:        0,
		})
	}
}

struct Env(Vec<(OsString, OsString)>);

impl Env {
	fn inherited() -> Self {
		let mut map: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
		for (name, value) in std::env::vars_os() {
			map.insert(fold_name(&name), (name, value));
		}
		Self(map.into_values().collect())
	}

	fn set(&mut self, key: &str, value: &str) {
		let folded = key.to_lowercase();
		if let Some((name, current)) = self
			.0
			.iter_mut()
			.find(|(name, _)| fold_name(name) == folded)
		{
			*name = OsString::from(key);
			*current = OsString::from(value);
		} else {
			self.0.push((OsString::from(key), OsString::from(value)));
		}
	}

	fn get(&self, key: &str) -> Option<&OsStr> {
		let folded = key.to_lowercase();
		self
			.0
			.iter()
			.find(|(name, _)| fold_name(name) == folded)
			.map(|(_, value)| value.as_os_str())
	}

	fn entries(&self) -> &[(OsString, OsString)] {
		&self.0
	}
}

fn fold_name(name: &OsStr) -> String {
	name.to_string_lossy().to_lowercase()
}

fn resolve(program: &str, env: &Env) -> PathBuf {
	if program.is_empty() {
		return PathBuf::from(program);
	}
	if program.contains(['/', '\\', ':']) {
		return PathBuf::from(program);
	}
	let Some(path) = env.get("PATH") else {
		return PathBuf::from(program);
	};
	let extensions = env.get("PATHEXT").unwrap_or_else(|| OsStr::new(".EXE"));
	for dir in std::env::split_paths(path) {
		let file = dir.join(program);
		if file.is_file() {
			return file;
		}
		for extension in std::env::split_paths(extensions) {
			let Some(extension) = extension.to_str().and_then(|ext| ext.strip_prefix('.')) else {
				continue;
			};
			if extension.contains(['/', '\\']) {
				continue;
			}
			let file = file.with_extension(extension);
			if file.is_file() {
				return file;
			}
		}
	}
	PathBuf::from(program)
}

fn holds_nul(what: impl std::fmt::Display) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidInput, format!("{what} holds a NUL"))
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
	let mut wide: Vec<u16> = text.encode_wide().collect();
	if wide.contains(&0) {
		return Err(holds_nul(text.display()));
	}
	wide.push(0);
	Ok(wide)
}

fn command_line(program: &Path, args: &[String]) -> io::Result<Vec<u16>> {
	let mut line = Vec::new();
	push_word(&mut line, program.as_os_str());
	for arg in args {
		line.push(u16::from(b' '));
		push_word(&mut line, OsStr::new(arg));
	}
	if line.contains(&0) {
		return Err(holds_nul("an argument"));
	}
	line.push(0);
	Ok(line)
}

fn push_word(line: &mut Vec<u16>, word: &OsStr) {
	const QUOTE: u16 = b'"' as u16;
	const BACKSLASH: u16 = b'\\' as u16;
	let bare = !word.is_empty()
		&& !word
			.encode_wide()
			.any(|unit| matches!(unit, 0x20 | 0x09 | 0x0a | 0x0b | QUOTE));
	if bare {
		line.extend(word.encode_wide());
		return;
	}
	line.push(QUOTE);
	let mut backslashes = 0;
	for unit in word.encode_wide() {
		if unit == BACKSLASH {
			backslashes += 1;
		} else {
			if unit == QUOTE {
				line.extend(iter::repeat_n(BACKSLASH, backslashes + 1));
			}
			backslashes = 0;
		}
		line.push(unit);
	}
	line.extend(iter::repeat_n(BACKSLASH, backslashes));
	line.push(QUOTE);
}

fn environment_block(env: &Env) -> io::Result<Vec<u16>> {
	let vars: BTreeMap<_, _> = env
		.entries()
		.iter()
		.map(|(name, value)| (fold_name(name), (name.as_os_str(), value.as_os_str())))
		.collect();
	let mut block = Vec::new();
	for (name, value) in vars.into_values() {
		let start = block.len();
		block.extend(name.encode_wide());
		block.push(u16::from(b'='));
		block.extend(value.encode_wide());
		if block[start..].contains(&0) {
			return Err(holds_nul(format_args!("the variable {}", name.display())));
		}
		block.push(0);
	}
	if block.is_empty() {
		block.push(0);
	}
	block.push(0);
	Ok(block)
}

fn open_with_timeout(cols: u16, rows: u16) -> io::Result<ConPty> {
	const TIMEOUT: Duration = Duration::from_secs(5);
	let (tx, rx) = mpsc::sync_channel(1);
	thread::Builder::new()
		.name("omp-pty-open".into())
		.spawn(move || {
			let _ = tx.send(open_conpty(cols, rows));
		})?;
	match rx.recv_timeout(TIMEOUT) {
		Ok(result) => result,
		Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
			io::ErrorKind::TimedOut,
			"PTY creation timed out (ConPTY may be unavailable on this system)",
		)),
		Err(mpsc::RecvTimeoutError::Disconnected) => {
			Err(io::Error::other("PTY creation thread failed"))
		},
	}
}

struct ConPty {
	console: Console,
	input:   File,
	output:  File,
}

fn open_conpty(cols: u16, rows: u16) -> io::Result<ConPty> {
	let (console_in, input) = pipe()?;
	let (output, console_out) = pipe()?;
	let console = Console::open(cols, rows, &console_in, &console_out)?;
	drop((console_in, console_out));
	Ok(ConPty { console, input: File::from(input), output: File::from(output) })
}

const FLAGS: u32 = PSEUDOCONSOLE_INHERIT_CURSOR | 0x2 | 0x4;

struct Console {
	api:    &'static Api,
	handle: HPCON,
}

impl Console {
	fn open(cols: u16, rows: u16, input: &OwnedHandle, output: &OwnedHandle) -> io::Result<Self> {
		let api = API.as_ref().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::Unsupported,
				"this Windows has no pseudoconsole (Windows 10 1809 and later have)",
			)
		})?;
		let mut handle = 0;
		// SAFETY: two live pipe ends and an out-parameter.
		let result = unsafe {
			(api.create)(
				size(cols, rows),
				input.as_raw_handle(),
				output.as_raw_handle(),
				FLAGS,
				&raw mut handle,
			)
		};
		succeeded(result)?;
		Ok(Self { api, handle })
	}

	fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
		// SAFETY: a pseudoconsole this value opened and has not closed.
		succeeded(unsafe { (self.api.resize)(self.handle, size(cols, rows)) })
	}
}

impl Drop for Console {
	fn drop(&mut self) {
		// SAFETY: a pseudoconsole this value opened, closed once.
		unsafe { (self.api.close)(self.handle) };
	}
}

struct Process {
	handle: OwnedHandle,
	pid:    u32,
}

type Create = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type Resize = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type Close = unsafe extern "system" fn(HPCON);

struct Api {
	create: Create,
	resize: Resize,
	close:  Close,
}

static API: LazyLock<Option<Api>> = LazyLock::new(|| {
	// SAFETY: kernel32 is loaded in every process.
	let system = api(unsafe { GetModuleHandleW(w!("kernel32.dll")) })?;
	// SAFETY: a library load by name; the module stays loaded for the process.
	let shipped = unsafe { LoadLibraryW(w!("conpty.dll")) };
	Some(api(shipped).unwrap_or(system))
});

fn api(module: HMODULE) -> Option<Api> {
	if module.is_null() {
		return None;
	}
	// SAFETY: module is loaded and each name a static C string.
	unsafe {
		Some(Api {
			create: std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(
				GetProcAddress(module, s!("CreatePseudoConsole"))?,
			),
			resize: std::mem::transmute::<unsafe extern "system" fn() -> isize, Resize>(
				GetProcAddress(module, s!("ResizePseudoConsole"))?,
			),
			close:  std::mem::transmute::<unsafe extern "system" fn() -> isize, Close>(
				GetProcAddress(module, s!("ClosePseudoConsole"))?,
			),
		})
	}
}

fn size(cols: u16, rows: u16) -> COORD {
	COORD { X: i16::try_from(cols).unwrap_or(i16::MAX), Y: i16::try_from(rows).unwrap_or(i16::MAX) }
}

fn succeeded(result: HRESULT) -> io::Result<()> {
	if result < 0 {
		return Err(io::Error::from_raw_os_error(result));
	}
	Ok(())
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
	let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
	// SAFETY: two out-parameters; no child inherits these ends.
	if unsafe { CreatePipe(&raw mut read, &raw mut write, ptr::null(), 0) } == 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: fresh handles nothing else owns.
	Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
}

fn create_job() -> io::Result<OwnedHandle> {
	// SAFETY: no attributes or name; null name fails, output handle is ours.
	let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
	if handle.is_null() {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: handle was just created and is owned here.
	let job = unsafe { OwnedHandle::from_raw_handle(handle) };
	let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
	info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
	// SAFETY: valid job handle and initialized info structure.
	let ok = unsafe {
		SetInformationJobObject(
			job.as_raw_handle(),
			JobObjectExtendedLimitInformation,
			&raw const info as *const c_void,
			size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
		)
	};
	if ok == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(job)
}

fn create_process_suspended(
	console: &Console,
	application: &[u16],
	line: &mut [u16],
	env: &[u16],
	dir: Option<&[u16]>,
) -> io::Result<(Process, OwnedHandle)> {
	let mut attributes = Attributes::new(console)?;
	let mut info = STARTUPINFOEXW::default();
	info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
	info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
	info.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
	info.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
	info.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
	info.lpAttributeList = attributes.as_mut_ptr();
	let mut started = PROCESS_INFORMATION::default();
	// SAFETY: all pointers reference live buffers for the duration of the call.
	let ok = unsafe {
		CreateProcessW(
			application.as_ptr(),
			line.as_mut_ptr(),
			ptr::null(),
			ptr::null(),
			0,
			EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
			env.as_ptr().cast(),
			dir.map_or(ptr::null(), <[u16]>::as_ptr),
			(&raw const info).cast(),
			&raw mut started,
		)
	};
	if ok == 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: fresh handles the call gave this process.
	let (process, thread) = unsafe {
		(
			OwnedHandle::from_raw_handle(started.hProcess),
			OwnedHandle::from_raw_handle(started.hThread),
		)
	};
	Ok((Process { handle: process, pid: started.dwProcessId }, thread))
}

struct Attributes(Vec<usize>);

impl Attributes {
	fn new(console: &Console) -> io::Result<Self> {
		let mut bytes = 0;
		// SAFETY: asks for the required size.
		unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut bytes) };
		let mut storage = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
		// SAFETY: aligned storage of `bytes` bytes.
		if unsafe {
			InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &raw mut bytes)
		} == 0
		{
			return Err(io::Error::last_os_error());
		}
		let mut list = Self(storage);
		// SAFETY: initialized list; console handle outlives the list.
		let ok = unsafe {
			UpdateProcThreadAttribute(
				list.as_mut_ptr(),
				0,
				PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
				ptr::without_provenance::<c_void>(console.handle.cast_unsigned()),
				size_of::<HPCON>(),
				ptr::null_mut(),
				ptr::null(),
			)
		};
		if ok == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(list)
	}

	const fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
		self.0.as_mut_ptr().cast()
	}
}

impl Drop for Attributes {
	fn drop(&mut self) {
		// SAFETY: initialized by new, deleted once.
		unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
	}
}
