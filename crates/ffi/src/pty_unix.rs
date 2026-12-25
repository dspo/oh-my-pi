//! Unix PTY backend: `/dev/ptmx` (via `omp-shell`'s `openpty` wrapper), a
//! session/controlling-terminal child, a non-blocking master reader, and
//! process-tree signals through `omp-shell`'s identity-pinned helper.

use std::{
	ffi::OsString,
	fs::{File, Metadata},
	io, mem,
	os::{
		fd::{AsRawFd, RawFd},
		unix::{
			fs::MetadataExt as _,
			process::{CommandExt as _, ExitStatusExt as _},
		},
	},
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
};

use omp_shell::{
	bash::TtyInfo,
	proctree::{KILL_SIGNAL, Process, TERM_SIGNAL, TerminationTargets},
	sys::tty,
};

use super::{ExitInfo, SpawnRequest};

#[cfg(target_os = "linux")]
const SIGNALS: libc::c_int = 65;
#[cfg(not(target_os = "linux"))]
const SIGNALS: libc::c_int = 32;

pub(crate) struct Spawned {
	pub pid:       i32,
	pub session:   Arc<Session>,
	pub reader:    Reader,
	pub interrupt: ReadInterrupt,
	pub child:     ChildWaiter,
}

pub(crate) struct Session {
	#[cfg_attr(
		not(target_os = "linux"),
		allow(dead_code, reason = "input-wait probing on macOS only checks termios echo state")
	)]
	pid:       i32,
	master:    Mutex<Option<File>>,
	targets:   Mutex<TerminationTargets>,
	pinned:    Option<Process>,
	io_closed: AtomicBool,
}

pub(crate) struct Reader {
	file: File,
}

#[derive(Clone)]
pub(crate) struct ReadInterrupt;

#[allow(
	clippy::unused_self,
	reason = "Unix reader polling checks the stop flag on a timeout and needs no thread wake-up"
)]
impl ReadInterrupt {
	pub fn arm_current_thread(&self) {}

	pub fn interrupt(&self) {}
}

pub(crate) struct ChildWaiter {
	child: Child,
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
			Some(path)
		},
		None => None,
	};
	let program = resolve_program(&request.program, &request.env, cwd.as_deref())?;

	let (master, slave, _name) =
		tty::open_pty(Some(TtyInfo { rows: request.rows, cols: request.cols }))
			.map_err(|err| io::Error::new(err.kind(), format!("open PTY: {err}")))?;

	let mut command = Command::new(&program);
	command.args(&request.args);
	for (key, value) in &request.env {
		command.env(key, value);
	}
	if let Some(cwd) = &cwd {
		command.current_dir(cwd);
	}
	command.stdin(Stdio::from(slave.try_clone()?));
	command.stdout(Stdio::from(slave.try_clone()?));
	command.stderr(Stdio::from(slave));
	// SAFETY: the closure runs in the forked child before exec and performs
	// only async-signal-safe libc calls on values reserved before the fork.
	unsafe {
		command.pre_exec(|| {
			for signal in 1..SIGNALS {
				libc::signal(signal, libc::SIG_DFL);
			}
			let mut none = mem::zeroed::<libc::sigset_t>();
			libc::sigemptyset(&raw mut none);
			libc::sigprocmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut());
			if libc::setsid() == -1 {
				return Err(io::Error::last_os_error());
			}
			#[cfg(target_os = "linux")]
			let controlling = libc::ioctl(0, libc::TIOCSCTTY, 0);
			#[cfg(not(target_os = "linux"))]
			let controlling = libc::ioctl(0, libc::c_ulong::from(libc::TIOCSCTTY), 0);
			if controlling == -1 {
				return Err(io::Error::last_os_error());
			}
			Ok(())
		});
	}
	let spawn_result = command.spawn();
	// Drop parent-side slave descriptors even when spawn fails.
	drop(command);
	let mut child =
		spawn_result.map_err(|err| io::Error::new(err.kind(), format!("spawn PTY child: {err}")))?;
	let pid = i32::try_from(child.id())
		.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "child pid does not fit in i32"))?;

	let prepared = (|| -> io::Result<(File, Reader)> {
		let master = File::from(master);
		let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
		if flags < 0 {
			return Err(io::Error::last_os_error());
		}
		if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
			return Err(io::Error::last_os_error());
		}
		let reader = Reader { file: master.try_clone()? };
		Ok((master, reader))
	})();
	let (master, reader) = match prepared {
		Ok(prepared) => prepared,
		Err(err) => {
			let _ = child.kill();
			let _ = child.wait();
			return Err(err);
		},
	};

	let mut targets = TerminationTargets::new();
	// The child called setsid(), so its pid is its process-group and session id.
	targets.add_pgid(pid);
	let foreground = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
	if foreground > 0 && foreground != pid {
		targets.add_pgid(foreground);
	}
	let pinned = Process::from_pid(pid);
	if let Some(process) = &pinned {
		targets.add_process(process.clone());
	}

	let session = Arc::new(Session {
		pid,
		master: Mutex::new(Some(master)),
		targets: Mutex::new(targets),
		pinned,
		io_closed: AtomicBool::new(false),
	});
	Ok(Spawned { pid, session, reader, interrupt: ReadInterrupt, child: ChildWaiter { child } })
}

fn resolve_program(
	program: &str,
	overrides: &[(String, String)],
	cwd: Option<&Path>,
) -> io::Result<PathBuf> {
	if program.is_empty() {
		return Err(io::Error::new(io::ErrorKind::InvalidInput, "application must not be empty"));
	}
	let path_override = overrides
		.iter()
		.rev()
		.find(|(key, _)| key == "PATH")
		.map(|(_, value)| value.as_str());
	let path = match path_override {
		Some(value) => OsString::from(value),
		None => {
			std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin"))
		},
	};
	if program.as_bytes().contains(&b'/') {
		return Ok(PathBuf::from(program));
	}
	let current = std::env::current_dir()?;
	let base = match cwd {
		Some(cwd) if cwd.is_absolute() => cwd.to_path_buf(),
		Some(cwd) => current.join(cwd),
		None => current,
	};
	for dir in std::env::split_paths(&path) {
		let dir = if dir.as_os_str().is_empty() {
			PathBuf::from(".")
		} else {
			dir
		};
		let dir = if dir.is_relative() {
			base.join(dir)
		} else {
			dir
		};
		let candidate = dir.join(program);
		if let Ok(metadata) = std::fs::metadata(&candidate)
			&& is_executable_file(&metadata)
		{
			return Ok(candidate);
		}
	}
	Err(io::Error::new(io::ErrorKind::NotFound, format!("executable not found: {program}")))
}

fn is_executable_file(metadata: &Metadata) -> bool {
	metadata.is_file() && metadata.mode() & 0o111 != 0
}

impl Session {
	pub fn write(&self, mut data: &[u8]) -> io::Result<()> {
		let guard = self
			.master
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Some(master) = guard.as_ref() else {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY is not running"));
		};
		let fd = master.as_raw_fd();
		while !data.is_empty() {
			if self.io_closed.load(Ordering::Acquire) {
				return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY is no longer running"));
			}
			let mut pollfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
			let ready = unsafe { libc::poll(&raw mut pollfd, 1, 100) };
			if ready < 0 {
				let error = io::Error::last_os_error();
				if error.kind() == io::ErrorKind::Interrupted {
					continue;
				}
				return Err(error);
			}
			if ready == 0 {
				continue;
			}
			let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
			if written > 0 {
				data = &data[written as usize..];
				continue;
			}
			if written == 0 {
				return Err(io::Error::new(io::ErrorKind::WriteZero, "PTY write returned 0"));
			}
			let error = io::Error::last_os_error();
			if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
				continue;
			}
			return Err(error);
		}
		Ok(())
	}

	pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
		let guard = self
			.master
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Some(master) = guard.as_ref() else {
			return Ok(());
		};
		let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
		let result = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
		if result == -1 {
			Err(io::Error::last_os_error())
		} else {
			Ok(())
		}
	}

	pub fn signal_terminate(&self) {
		let mut targets = self
			.targets
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		targets.signal(TERM_SIGNAL);
		if let Some(process) = &self.pinned {
			let _ = process.signal(libc::SIGHUP);
		}
	}

	pub fn signal_kill(&self) {
		let mut targets = self
			.targets
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		targets.signal(KILL_SIGNAL);
		if let Some(process) = &self.pinned {
			let _ = process.signal(libc::SIGKILL);
		}
	}

	pub fn after_root_exit(&self, terminating: bool) {
		if terminating {
			self.signal_kill();
		}
		self.io_closed.store(true, Ordering::SeqCst);
		// The reader owns a duplicate of the master; closing this copy only
		// prevents new writes/resizes while the reader drains buffered output.
		let _ = self
			.master
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
	}

	pub fn cleanup(&self) {
		self.io_closed.store(true, Ordering::SeqCst);
		let _ = self
			.master
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take();
	}

	pub fn awaits_input(&self) -> Option<bool> {
		let guard = self
			.master
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Some(master) = guard.as_ref() else {
			return Some(false);
		};
		let fd = master.as_raw_fd();
		if !echoes(fd)? {
			return Some(true);
		}
		#[cfg(target_os = "linux")]
		{
			let foreground = linux::Foreground::read(fd, self.pid)?;
			drop(guard);
			foreground.reads_terminal()
		}
		#[cfg(not(target_os = "linux"))]
		{
			None
		}
	}
}

impl Reader {
	pub fn read_interruptible(&mut self, stop: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
		loop {
			if stop.load(Ordering::Acquire) {
				return Ok(None);
			}
			let mut pollfd =
				libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
			let ready = unsafe { libc::poll(&raw mut pollfd, 1, 100) };
			if ready < 0 {
				let error = io::Error::last_os_error();
				if error.kind() == io::ErrorKind::Interrupted {
					continue;
				}
				return Err(error);
			}
			if ready == 0 {
				continue;
			}
			if stop.load(Ordering::Acquire) {
				return Ok(None);
			}
			let mut buffer = vec![0u8; 64 * 1024];
			let read =
				unsafe { libc::read(self.file.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
			if read > 0 {
				buffer.truncate(read as usize);
				return Ok(Some(buffer));
			}
			if read == 0 {
				return Ok(None);
			}
			let error = io::Error::last_os_error();
			if error.kind() == io::ErrorKind::Interrupted {
				continue;
			}
			if error.raw_os_error() == Some(libc::EIO) {
				return Ok(None);
			}
			if error.kind() == io::ErrorKind::WouldBlock {
				if pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
					return Ok(None);
				}
				continue;
			}
			return Err(error);
		}
	}
}

impl ChildWaiter {
	pub fn wait(mut self) -> io::Result<ExitInfo> {
		let status = self.child.wait()?;
		let code = status.code();
		let signal = status.signal().unwrap_or(0);
		Ok(ExitInfo {
			cancelled: false,
			timed_out: false,
			has_exit_code: code.is_some(),
			exit_code: code.unwrap_or(0),
			signal,
		})
	}
}

/// Whether the terminal echoes typed keys; `None` when its mode is unreadable.
fn echoes(master_fd: RawFd) -> Option<bool> {
	let mut termios = mem::MaybeUninit::<libc::termios>::uninit();
	// SAFETY: tcgetattr writes a whole termios on success.
	if unsafe { libc::tcgetattr(master_fd, termios.as_mut_ptr()) } != 0 {
		return None;
	}
	// SAFETY: initialized by the successful tcgetattr above.
	let termios = unsafe { termios.assume_init() };
	Some((termios.c_lflag & libc::ECHO) != 0)
}

/// Linux foreground process inspection behind `omp_pty_awaits_input`.
#[cfg(target_os = "linux")]
mod linux {
	use std::{
		ffi::CStr,
		io::{self, ErrorKind, Read as _},
		os::unix::fs::{FileExt as _, MetadataExt as _},
	};

	use omp_shell::proctree::Process;

	/// The terminal's foreground process group and the device its slave is.
	pub struct Foreground {
		leader: i32,
		group:  i32,
		slave:  u64,
	}

	impl Foreground {
		/// Read from the open master; `leader` is the session's child. `None`
		/// when the group or the slave cannot be read.
		pub fn read(master_fd: i32, leader: i32) -> Option<Self> {
			// SAFETY: tcgetpgrp on an open fd.
			let group = unsafe { libc::tcgetpgrp(master_fd) };
			if group <= 0 {
				return None;
			}
			let mut name: [libc::c_char; 64] = [0; 64];
			// SAFETY: ptsname_r writes a NUL-terminated name of at most
			// `name.len()` bytes.
			if unsafe { libc::ptsname_r(master_fd, name.as_mut_ptr(), name.len()) } != 0 {
				return None;
			}
			// SAFETY: NUL-terminated by the successful ptsname_r above.
			let path = unsafe { CStr::from_ptr(name.as_ptr()) };
			let slave = std::fs::metadata(path.to_str().ok()?).ok()?.rdev();
			Some(Self { leader, group, slave })
		}

		/// Whether a foreground process is blocked reading the terminal, or
		/// polling it for input, from `/proc/<pid>/syscall`; `None` when one
		/// is not ours to inspect.
		pub fn reads_terminal(&self) -> Option<bool> {
			let Some(leader) = Process::from_pid(self.leader) else {
				return Some(false);
			};
			let console = libc::makedev(5, 0);
			let mut unknown = false;
			for process in leader.live_descendants().into_iter().chain([leader]) {
				if process.group_id() != Some(self.group) {
					continue;
				}
				let pid = process.pid();
				let syscall = match std::fs::read_to_string(format!("/proc/{pid}/syscall")) {
					Ok(syscall) => syscall,
					Err(error) => {
						unknown |= error.kind() == ErrorKind::PermissionDenied;
						continue;
					},
				};
				let Some(wait) = Wait::parse(&syscall) else {
					continue;
				};
				let fds = match wait.input_fds(pid) {
					Ok(fds) => fds,
					Err(error) => {
						unknown |=
							matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::FileTooLarge);
						continue;
					},
				};
				let on_terminal = |fd: &u32| {
					std::fs::metadata(format!("/proc/{pid}/fd/{fd}"))
						.is_ok_and(|file| file.rdev() == self.slave || file.rdev() == console)
				};
				if !fds.is_empty() && fds.iter().all(on_terminal) {
					return Some(true);
				}
			}
			if unknown { None } else { Some(false) }
		}
	}

	enum Wait {
		Read(u32),
		Poll { fds: u64, count: u64 },
		Select { count: u64, set: u64 },
	}

	const MAX_SET_BYTES: u64 = 1 << 20;

	impl Wait {
		fn parse(syscall: &str) -> Option<Self> {
			let mut fields = syscall.split_whitespace();
			let nr: libc::c_long = fields.next()?.parse().ok()?;
			let mut arg = |fields: &mut std::str::SplitWhitespace<'_>| {
				u64::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()
			};
			match nr {
				libc::SYS_read | libc::SYS_readv => {
					u32::try_from(arg(&mut fields)?).ok().map(Self::Read)
				},
				libc::SYS_ppoll => {
					Some(Self::Poll { fds: arg(&mut fields)?, count: arg(&mut fields)? })
				},
				libc::SYS_pselect6 => Some(Self::Select {
					count: arg(&mut fields)? & u64::from(u32::MAX),
					set:   arg(&mut fields)?,
				}),
				#[cfg(target_arch = "x86_64")]
				libc::SYS_poll => Some(Self::Poll { fds: arg(&mut fields)?, count: arg(&mut fields)? }),
				#[cfg(target_arch = "x86_64")]
				libc::SYS_select => Some(Self::Select {
					count: arg(&mut fields)? & u64::from(u32::MAX),
					set:   arg(&mut fields)?,
				}),
				_ => None,
			}
		}

		fn input_fds(self, pid: i32) -> io::Result<Vec<u32>> {
			const POLLFD: usize = size_of::<libc::pollfd>();
			const WORD: usize = size_of::<libc::c_ulong>();
			match self {
				Self::Read(fd) => Ok(vec![fd]),
				Self::Poll { fds, count } => {
					let bytes = read_memory(pid, fds, count.saturating_mul(POLLFD as u64))?;
					let (entries, _) = bytes.as_chunks::<POLLFD>();
					Ok(entries
						.iter()
						.filter_map(|&[f0, f1, f2, f3, e0, e1, ..]| {
							let events = libc::c_short::from_ne_bytes([e0, e1]);
							if events & (libc::POLLIN | libc::POLLRDNORM) == 0 {
								return None;
							}
							u32::try_from(libc::c_int::from_ne_bytes([f0, f1, f2, f3])).ok()
						})
						.collect())
				},
				Self::Select { count, set } => {
					if set == 0 {
						return Ok(Vec::new());
					}
					let words = count.div_ceil(libc::c_ulong::BITS.into());
					let bytes = read_memory(pid, set, words.saturating_mul(WORD as u64))?;
					let (words, _) = bytes.as_chunks::<WORD>();
					let mut fds = Vec::new();
					for (index, &word) in (0u32..).zip(words) {
						let mut word = libc::c_ulong::from_ne_bytes(word);
						while word != 0 {
							let fd = index * libc::c_ulong::BITS + word.trailing_zeros();
							if u64::from(fd) < count {
								fds.push(fd);
							}
							word &= word - 1;
						}
					}
					Ok(fds)
				},
			}
		}
	}

	fn read_memory(pid: i32, addr: u64, len: u64) -> io::Result<Vec<u8>> {
		if len > MAX_SET_BYTES {
			return Err(ErrorKind::FileTooLarge.into());
		}
		let mut bytes = vec![0; len as usize];
		std::fs::File::open(format!("/proc/{pid}/mem"))?.read_exact_at(&mut bytes, addr)?;
		Ok(bytes)
	}
}
