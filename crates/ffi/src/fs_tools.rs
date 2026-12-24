//! Complete file read/write tools over `omp-vfs` with hashline display output,
//! line selectors, directory listings, snapshot recording, and atomic writes.

use std::{
	ffi::c_char,
	mem,
	path::{Path, PathBuf},
	ptr,
	time::UNIX_EPOCH,
};

use omp_edit::{
	Location,
	modes::hashline::{format as hl_format, prefixes as hl_prefixes},
	path_policy::canonical_key,
	store::file_hash,
	text::{normalize_to_lf, strip_bom},
};

use super::{
	FfiError, OMP_ERR_IO, OmpEditStore, OmpError, atomic_write_file, free_c_string, invalid,
	parse_optional_cstr, parse_required_cstr, runtime, status, to_c_string, write_zeroed,
};

const DEFAULT_MAX_LINES: u64 = 3000;
const DEFAULT_MAX_BYTES: u64 = 50 * 1024;
const BINARY_SNIFF_BYTES: usize = 64 * 1024;

/// Options for `omp_read_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpReadOptions {
	/// Path plus optional `:selector` (`:raw`, `:N`, `:N-M`, `:N+K`, `:-N`,
	/// comma lists, or `:raw:N-M`).
	pub path:         *const c_char,
	pub cwd:          *const c_char,
	/// Optional store: records the read snapshot and seen lines so a later
	/// `omp_hashline_apply` can validate tags and provenance.
	pub store:        *mut OmpEditStore,
	/// 0 selects the default (3000 lines / 50 KiB).
	pub max_lines:    u64,
	pub max_bytes:    u64,
	/// Default 1: emit `[path#TAG]` + `N:line` hashline rows for files.
	pub hashline:     u8,
	/// When `hashline` is 0, prefix rows with `N:line` line numbers.
	pub line_numbers: u8,
	/// Optional header display path override.
	pub display_path: *const c_char,
}

/// Result of `omp_read_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpReadResult {
	pub text:           *mut c_char,
	pub resolved_path:  *mut c_char,
	pub display_path:   *mut c_char,
	/// 4-hex snapshot tag, or null when no hashline view was produced.
	pub tag:            *mut c_char,
	pub is_directory:   u8,
	pub truncated:      u8,
	/// 0 none, 1 line limit, 2 byte limit.
	pub truncated_by:   u8,
	pub total_lines:    u64,
	pub returned_lines: u64,
	pub total_bytes:    u64,
}

/// Options for `omp_write_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpWriteOptions {
	pub path:                    *const c_char,
	pub data:                    *const u8,
	pub data_len:                usize,
	pub cwd:                     *const c_char,
	/// Optional store: records the written snapshot and returns its tag.
	pub store:                   *mut OmpEditStore,
	/// Default 1: create missing parent directories.
	pub create_parents:          u8,
	/// Default 1: strip a consistent hashline line-number prefix scheme from
	/// UTF-8 content before writing.
	pub strip_hashline_prefixes: u8,
}

/// Result of `omp_write_file`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OmpWriteResult {
	pub bytes_written:     u64,
	pub created:           u8,
	pub stripped_prefixes: u8,
	pub tag:               *mut c_char,
	pub resolved_path:     *mut c_char,
}

#[derive(Clone, Debug)]
struct LineRange {
	start: usize,
	end:   Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct ReadSelector {
	raw:    bool,
	ranges: Vec<LineRange>,
	tail:   Option<usize>,
}

fn selector_chunk_looks_read_like(chunk: &str) -> bool {
	let lower = chunk.to_ascii_lowercase();
	lower == "raw"
		|| lower == "conflicts"
		|| lower == "img"
		|| chunk.starts_with('-')
			&& chunk.get(1..).is_some_and(|rest| {
				rest
					.chars()
					.all(|c| c.is_ascii_digit() || c == '-' || c == '+')
			})
		|| parse_line_list(chunk).is_some()
}

fn parse_line_chunk(chunk: &str) -> Result<Option<LineRange>, FfiError> {
	let trimmed = chunk.trim();
	if trimmed.is_empty() {
		return Ok(None);
	}
	let bytes = trimmed.as_bytes();
	let mut i = 0;
	while i < bytes.len() && bytes[i].is_ascii_digit() {
		i += 1;
	}
	if i == 0 {
		return Ok(None);
	}
	let start: usize = trimmed[..i]
		.parse()
		.map_err(|_| invalid(format!("invalid line selector: {trimmed}")))?;
	if start < 1 {
		return Err(invalid("line selector 0 is invalid; lines are 1-indexed"));
	}
	let rest = &trimmed[i..];
	if rest.is_empty() {
		return Ok(Some(LineRange { start, end: Some(start) }));
	}
	if let Some(count) = rest.strip_prefix('+') {
		if count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) {
			return Ok(None);
		}
		let count: usize = count
			.parse()
			.map_err(|_| invalid(format!("invalid range: {trimmed}")))?;
		if count < 1 {
			return Err(invalid(format!("Invalid range {trimmed}: count must be >= 1.")));
		}
		return Ok(Some(LineRange { start, end: Some(start + count - 1) }));
	}
	let sep = rest.strip_prefix("..").or_else(|| rest.strip_prefix('-'));
	let Some(rhs_text) = sep else {
		return Ok(None);
	};
	if rhs_text.is_empty() {
		return Ok(Some(LineRange { start, end: None }));
	}
	if !rhs_text.chars().all(|c| c.is_ascii_digit()) {
		return Ok(None);
	}
	let end: usize = rhs_text
		.parse()
		.map_err(|_| invalid(format!("invalid range: {trimmed}")))?;
	if end < start {
		return Err(invalid(format!("Invalid range {start}-{end}: end must be >= start.")));
	}
	Ok(Some(LineRange { start, end: Some(end) }))
}

fn merge_ranges(mut ranges: Vec<LineRange>) -> Vec<LineRange> {
	ranges.sort_by_key(|range| range.start);
	let mut merged: Vec<LineRange> = Vec::new();
	for range in ranges {
		if let Some(last) = merged.last_mut() {
			if last.end.is_none() {
				continue;
			}
			let last_end = last.end.unwrap_or(0);
			if range.start <= last_end.saturating_add(1) {
				match range.end {
					None => last.end = None,
					Some(end) if end > last_end => last.end = Some(end),
					Some(_) => {},
				}
				continue;
			}
		}
		merged.push(range);
	}
	merged
}

fn parse_line_list(text: &str) -> Option<Vec<LineRange>> {
	let mut ranges = Vec::new();
	for chunk in text.split(',') {
		match parse_line_chunk(chunk) {
			Ok(Some(range)) => ranges.push(range),
			Ok(None) => return None,
			Err(_) => return None,
		}
	}
	if ranges.is_empty() {
		None
	} else {
		Some(merge_ranges(ranges))
	}
}

fn parse_range_or_tail(text: &str) -> Result<Option<(Vec<LineRange>, Option<usize>)>, FfiError> {
	let mut ranges = Vec::new();
	let mut tail = None;
	let mut any = false;
	for chunk in text.split(',') {
		let trimmed = chunk.trim();
		if let Some(count_text) = trimmed.strip_prefix('-')
			&& !count_text.is_empty()
			&& count_text.chars().all(|c| c.is_ascii_digit())
		{
			let count: usize = count_text
				.parse()
				.map_err(|_| invalid(format!("invalid tail selector: {trimmed}")))?;
			if count < 1 {
				return Err(invalid("Tail selector -0 is invalid; use :-N with N >= 1."));
			}
			tail = Some(tail.map_or(count, |current: usize| current.max(count)));
			any = true;
			continue;
		}
		match parse_line_chunk(trimmed)? {
			Some(range) => {
				ranges.push(range);
				any = true;
			},
			None => return Ok(None),
		}
	}
	if !any {
		return Ok(None);
	}
	Ok(Some((merge_ranges(ranges), tail)))
}

fn parse_selector(core: &str) -> Result<ReadSelector, FfiError> {
	let chunks: Vec<&str> = core.split(':').collect();
	if chunks.len() == 1 {
		let lower = core.to_ascii_lowercase();
		if lower == "raw" {
			return Ok(ReadSelector { raw: true, ..Default::default() });
		}
		if let Some((ranges, tail)) = parse_range_or_tail(core)? {
			return Ok(ReadSelector { raw: false, ranges, tail });
		}
		return Ok(ReadSelector::default());
	}
	if chunks.len() == 2 {
		let (a, b) = (chunks[0], chunks[1]);
		let range_chunk = if a.eq_ignore_ascii_case("raw") {
			Some(b)
		} else if b.eq_ignore_ascii_case("raw") {
			Some(a)
		} else {
			None
		};
		if let Some(range_chunk) = range_chunk
			&& let Some((ranges, tail)) = parse_range_or_tail(range_chunk)?
		{
			return Ok(ReadSelector { raw: true, ranges, tail });
		}
	}
	if chunks
		.iter()
		.all(|chunk| selector_chunk_looks_read_like(chunk))
	{
		return Err(invalid(format!(
			"Invalid selector ':{core}'. Use :N, :N-M, :N+K, :N-, :-N, comma-separated ranges, :raw, \
			 or :raw:N-M."
		)));
	}
	Ok(ReadSelector::default())
}

fn resolve_cwd(cwd: *const c_char) -> Result<PathBuf, FfiError> {
	let cwd = parse_optional_cstr(cwd, "cwd")?;
	Ok(cwd
		.filter(|value| !value.is_empty())
		.map_or_else(|| std::env::current_dir().unwrap_or_default(), PathBuf::from))
}

fn join_path(cwd: &Path, path: &str) -> PathBuf {
	let raw = Path::new(path);
	if raw.is_absolute() {
		raw.to_path_buf()
	} else {
		cwd.join(raw)
	}
}

fn split_path_selector(cwd: &Path, path: &str) -> Result<(String, ReadSelector), FfiError> {
	if join_path(cwd, path).exists() {
		return Ok((path.to_owned(), ReadSelector::default()));
	}
	let mut colon_positions = Vec::new();
	for (index, byte) in path.bytes().enumerate() {
		if byte == b':' {
			colon_positions.push(index);
		}
	}
	for pos in colon_positions {
		let core = &path[pos + 1..];
		if core.is_empty() {
			continue;
		}
		let parsed = parse_selector(core)?;
		if parsed.raw
			|| parsed.tail.is_some()
			|| !parsed.ranges.is_empty()
			|| core.eq_ignore_ascii_case("raw")
		{
			let base = &path[..pos];
			if !base.is_empty() {
				return Ok((base.to_owned(), parsed));
			}
		}
	}
	Ok((path.to_owned(), ReadSelector::default()))
}

fn display_path_for(cwd: &Path, absolute: &Path, authored: &str) -> String {
	if let Ok(relative) = absolute.strip_prefix(cwd) {
		let text = relative.to_string_lossy().replace('\\', "/");
		if !text.is_empty() {
			return text;
		}
	}
	if !authored.is_empty() {
		return authored.replace('\\', "/");
	}
	absolute.to_string_lossy().replace('\\', "/")
}

fn addressable_lines(text: &str) -> Vec<&str> {
	if text.is_empty() {
		return Vec::new();
	}
	let mut lines: Vec<&str> = text.split('\n').collect();
	if text.ends_with('\n') {
		lines.pop();
	}
	lines
}

fn resolve_selection(selector: &ReadSelector, total_lines: usize) -> Vec<(usize, bool)> {
	let mut ranges = selector.ranges.clone();
	if let Some(tail) = selector.tail {
		let start = total_lines.saturating_sub(tail).saturating_add(1).max(1);
		let end = total_lines.max(start);
		ranges.push(LineRange { start, end: Some(end) });
		ranges = merge_ranges(ranges);
	}
	if ranges.is_empty() {
		return (1..=total_lines).map(|line| (line, false)).collect();
	}
	let mut selected: Vec<usize> = Vec::new();
	for range in ranges {
		let start = range.start.max(1);
		let end = range.end.unwrap_or(total_lines).min(total_lines);
		for line in start..=end {
			if selected.last().copied() != Some(line) {
				selected.push(line);
			}
		}
	}
	let mut out = Vec::with_capacity(selected.len());
	let mut previous: Option<usize> = None;
	for line in selected {
		let gap = previous.is_some_and(|prev| line > prev + 1);
		out.push((line, gap));
		previous = Some(line);
	}
	out
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
	if text.len() <= max_bytes {
		return text;
	}
	let mut end = max_bytes;
	while end > 0 && !text.is_char_boundary(end) {
		end -= 1;
	}
	&text[..end]
}

fn render_directory(
	root: &Path,
	max_depth: usize,
	child_limit: usize,
) -> Result<Vec<String>, std::io::Error> {
	fn walk(dir: &Path, depth: usize, max_depth: usize, child_limit: usize, out: &mut Vec<String>) {
		let entries = match std::fs::read_dir(dir) {
			Ok(entries) => entries,
			Err(error) => {
				out.push(format!("{}[unreadable: {error}]", "  ".repeat(depth)));
				return;
			},
		};
		let mut items: Vec<(String, PathBuf, bool, u64, std::time::SystemTime)> = Vec::new();
		for entry in entries.flatten() {
			let path = entry.path();
			let name = entry.file_name().to_string_lossy().into_owned();
			let metadata = match entry.metadata() {
				Ok(metadata) => metadata,
				Err(_) => continue,
			};
			let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
			items.push((name, path, metadata.is_dir(), metadata.len(), modified));
		}
		items.sort_by(|left, right| {
			right.4.cmp(&left.4).then_with(|| {
				left
					.0
					.to_ascii_lowercase()
					.cmp(&right.0.to_ascii_lowercase())
			})
		});
		let total = items.len();
		let limit = if depth == 0 { total } else { child_limit };
		let mut shown = 0usize;
		for (name, path, is_dir, size, _) in items {
			if shown >= limit {
				break;
			}
			let indent = "  ".repeat(depth);
			if is_dir {
				out.push(format!("{indent}{name}/"));
				shown += 1;
				if depth < max_depth {
					walk(&path, depth + 1, max_depth, child_limit, out);
				}
			} else {
				out.push(format!("{indent}{name} ({size} B)"));
				shown += 1;
			}
		}
		let remaining = total.saturating_sub(shown);
		if remaining > 0 {
			out.push(format!("{}{remaining} more", "  ".repeat(depth)));
		}
	}
	let mut lines = Vec::new();
	if !root.is_dir() {
		return Err(std::io::Error::new(std::io::ErrorKind::NotADirectory, "not a directory"));
	}
	walk(root, 0, max_depth, child_limit, &mut lines);
	if lines.is_empty() {
		lines.push("(empty directory)".to_owned());
	}
	Ok(lines)
}

fn apply_selector_to_lines(
	lines: &[String],
	selector: &ReadSelector,
	max_lines: u64,
	max_bytes: u64,
) -> (Vec<(usize, String, bool)>, bool, u8) {
	let total = lines.len();
	let selected = resolve_selection(selector, total);
	let mut out = Vec::new();
	let mut bytes = 0u64;
	let mut truncated_by = 0u8;
	for (line_no, gap) in selected {
		if out.len() as u64 >= max_lines {
			truncated_by = 1;
			break;
		}
		let text = &lines[line_no.saturating_sub(1)];
		let needed = text.len() as u64 + 1;
		if bytes + needed > max_bytes {
			let remaining = max_bytes.saturating_sub(bytes) as usize;
			if remaining > 0 {
				out.push((line_no, truncate_utf8(text, remaining).to_owned(), gap));
			}
			truncated_by = 2;
			break;
		}
		bytes += needed;
		out.push((line_no, text.clone(), gap));
	}
	(out, truncated_by != 0, truncated_by)
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_read_options_init(options: *mut OmpReadOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.max_lines = DEFAULT_MAX_LINES;
	options.max_bytes = DEFAULT_MAX_BYTES;
	options.hashline = 1;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_read_result_free(result: *mut OmpReadResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_c_string(result.text);
	free_c_string(result.resolved_path);
	free_c_string(result.display_path);
	free_c_string(result.tag);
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
		let raw_path = parse_required_cstr(options.path, "path")?;
		let cwd = resolve_cwd(options.cwd)?;
		let (clean_path, selector) = split_path_selector(&cwd, &raw_path)?;
		let absolute = join_path(&cwd, &clean_path);
		let metadata = std::fs::metadata(&absolute).map_err(|err| {
			FfiError::new(OMP_ERR_IO, format!("failed to stat {}: {err}", absolute.display()))
		})?;
		let max_lines = if options.max_lines == 0 {
			DEFAULT_MAX_LINES
		} else {
			options.max_lines
		};
		let max_bytes = if options.max_bytes == 0 {
			DEFAULT_MAX_BYTES
		} else {
			options.max_bytes
		};
		let display_override = parse_optional_cstr(options.display_path, "display_path")?;
		let display =
			display_override.unwrap_or_else(|| display_path_for(&cwd, &absolute, &clean_path));
		let resolved_path = absolute.to_string_lossy().into_owned();
		if metadata.is_dir() {
			let lines = render_directory(&absolute, 2, 12)
				.map_err(|err| FfiError::new(OMP_ERR_IO, format!("Cannot read directory: {err}")))?;
			let (selected, truncated, truncated_by) =
				apply_selector_to_lines(&lines, &selector, max_lines, max_bytes);
			let text = selected
				.iter()
				.map(|(_, text, gap)| {
					if *gap && !selector.raw {
						format!("…\n{text}")
					} else {
						text.clone()
					}
				})
				.collect::<Vec<_>>()
				.join("\n");
			unsafe {
				ptr::write(result, OmpReadResult {
					text: to_c_string(&text),
					resolved_path: to_c_string(&resolved_path),
					display_path: to_c_string(&display),
					tag: ptr::null_mut(),
					is_directory: 1,
					truncated: u8::from(truncated),
					truncated_by,
					total_lines: lines.len() as u64,
					returned_lines: selected.len() as u64,
					total_bytes: text.len() as u64,
				});
			}
			return Ok(());
		}
		if !metadata.is_file() {
			return Err(FfiError::new(OMP_ERR_IO, "special files are not readable"));
		}
		let bytes = runtime()
			.block_on(omp_vfs::Fs::native().read(&absolute))
			.map_err(|err| {
				FfiError::new(OMP_ERR_IO, format!("Cannot read '{}': {err}", absolute.display()))
			})?;
		if bytes.iter().take(BINARY_SNIFF_BYTES).any(|&byte| byte == 0) {
			return Err(FfiError::new(
				OMP_ERR_IO,
				format!("Cannot read '{}': binary file", absolute.display()),
			));
		}
		let raw_text = String::from_utf8(bytes).map_err(|_| {
			FfiError::new(OMP_ERR_IO, format!("Cannot read '{}': invalid UTF-8", absolute.display()))
		})?;
		let (_, without_bom) = strip_bom(&raw_text);
		let normalized = normalize_to_lf(without_bom);
		let lines = addressable_lines(&normalized);
		let total_lines = lines.len();
		let selected = resolve_selection(&selector, total_lines);
		let hashline = options.hashline != 0 && !selector.raw;
		let (rendered, truncated, truncated_by) = {
			let mut out: Vec<(usize, String, bool)> = Vec::new();
			let mut bytes_out = 0u64;
			let mut truncated_by = 0u8;
			for (line_no, gap) in selected {
				if out.len() as u64 >= max_lines {
					truncated_by = 1;
					break;
				}
				let text = lines[line_no.saturating_sub(1)];
				let formatted = if selector.raw {
					text.to_owned()
				} else if hashline {
					hl_format::format_numbered_line(u32::try_from(line_no).unwrap_or(u32::MAX), text)
				} else if options.line_numbers != 0 {
					format!("{line_no}:{text}")
				} else {
					text.to_owned()
				};
				let needed = formatted.len() as u64 + 1;
				if bytes_out + needed > max_bytes {
					let remaining = max_bytes.saturating_sub(bytes_out) as usize;
					if remaining > 0 {
						out.push((line_no, truncate_utf8(&formatted, remaining).to_owned(), gap));
					}
					truncated_by = 2;
					break;
				}
				bytes_out += needed;
				out.push((line_no, formatted, gap));
			}
			(out, truncated_by != 0, truncated_by)
		};
		let returned_lines = rendered.len() as u64;
		let mut text = if selector.raw {
			let mut joined = rendered
				.iter()
				.map(|(_, text, _)| text.as_str())
				.collect::<Vec<_>>()
				.join("\n");
			if normalized.ends_with('\n')
				&& rendered
					.last()
					.is_some_and(|(line, ..)| *line == total_lines)
			{
				joined.push('\n');
			}
			joined
		} else {
			let mut out = String::new();
			for (index, (_, text, gap)) in rendered.iter().enumerate() {
				if index > 0 {
					out.push('\n');
				}
				if *gap {
					out.push_str("…\n");
				}
				out.push_str(text);
			}
			out
		};
		let tag = if hashline && !rendered.is_empty() {
			let seen: Vec<u32> = rendered
				.iter()
				.map(|(line, ..)| u32::try_from(*line).unwrap_or(u32::MAX))
				.collect();
			if !options.store.is_null() {
				let store = unsafe { &(*options.store).inner };
				store.record(&Location::Disk(canonical_key(&absolute)), &normalized, Some(&seen))
			} else {
				file_hash(&normalized)
			}
		} else if !selector.raw && !rendered.is_empty() {
			file_hash(&normalized)
		} else {
			String::new()
		};
		if hashline && !tag.is_empty() && !rendered.is_empty() {
			let header = hl_format::format_hashline_header(&display, &tag);
			text = format!("{header}\n{text}");
		}
		if truncated && !rendered.is_empty() {
			let notice = match truncated_by {
				1 => format!(
					"[Showing {returned_lines} of {total_lines} lines; output truncated at the \
					 {max_lines}-line limit. Use a narrower selector to continue]"
				),
				_ => format!(
					"[Showing {returned_lines} of {total_lines} lines; output truncated at the \
					 {max_bytes}-byte budget. Use a narrower selector to continue]"
				),
			};
			if !text.ends_with('\n') {
				text.push('\n');
			}
			text.push_str(&notice);
		}
		let total_bytes = normalized.len() as u64;
		unsafe {
			ptr::write(result, OmpReadResult {
				text: to_c_string(&text),
				resolved_path: to_c_string(&resolved_path),
				display_path: to_c_string(&display),
				tag: if tag.is_empty() {
					ptr::null_mut()
				} else {
					to_c_string(&tag)
				},
				is_directory: 0,
				truncated: u8::from(truncated),
				truncated_by,
				total_lines: total_lines as u64,
				returned_lines,
				total_bytes,
			});
		}
		Ok(())
	})
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_write_options_init(options: *mut OmpWriteOptions) {
	if options.is_null() {
		return;
	}
	unsafe { ptr::write(options, mem::zeroed()) };
	let options = unsafe { &mut *options };
	options.create_parents = 1;
	options.strip_hashline_prefixes = 1;
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_write_result_free(result: *mut OmpWriteResult) {
	if result.is_null() {
		return;
	}
	let result = unsafe { &mut *result };
	free_c_string(result.tag);
	free_c_string(result.resolved_path);
	unsafe { ptr::write(result, mem::zeroed()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn omp_write_file(
	options: *const OmpWriteOptions,
	result: *mut OmpWriteResult,
	error: *mut OmpError,
) -> i32 {
	status(error, || {
		write_zeroed(result)?;
		if options.is_null() {
			return Err(invalid("options is null"));
		}
		let options = unsafe { &*options };
		let raw_path = parse_required_cstr(options.path, "path")?;
		if options.data_len > 0 && options.data.is_null() {
			return Err(invalid("data is null"));
		}
		let cwd = resolve_cwd(options.cwd)?;
		let absolute = join_path(&cwd, &raw_path);
		let bytes = if options.data_len == 0 {
			Vec::new()
		} else {
			unsafe { std::slice::from_raw_parts(options.data, options.data_len) }.to_vec()
		};
		let mut stripped = false;
		let mut final_bytes = bytes;
		if options.strip_hashline_prefixes != 0
			&& let Ok(text) = std::str::from_utf8(&final_bytes)
		{
			let had_trailing = text.ends_with('\n');
			let body = if had_trailing {
				&text[..text.len() - 1]
			} else {
				text
			};
			let lines: Vec<String> = body.split('\n').map(str::to_owned).collect();
			let stripped_lines = hl_prefixes::strip_new_line_prefixes(&lines);
			if stripped_lines != lines {
				let mut next = stripped_lines.join("\n");
				if had_trailing {
					next.push('\n');
				}
				final_bytes = next.into_bytes();
				stripped = true;
			}
		}
		let created = atomic_write_file(&absolute, &final_bytes, options.create_parents != 0)
			.map_err(|err| {
				FfiError::new(OMP_ERR_IO, format!("failed to write {}: {err}", absolute.display()))
			})?;
		let bytes_written = final_bytes.len() as u64;
		let tag = if !options.store.is_null()
			&& let Ok(text) = std::str::from_utf8(&final_bytes)
		{
			let (_, body) = strip_bom(text);
			let normalized = normalize_to_lf(body);
			let store = unsafe { &(*options.store).inner };
			let tag = store.record(&Location::Disk(canonical_key(&absolute)), &normalized, None);
			to_c_string(&tag)
		} else {
			ptr::null_mut()
		};
		unsafe {
			ptr::write(result, OmpWriteResult {
				bytes_written,
				created: u8::from(created),
				stripped_prefixes: u8::from(stripped),
				tag,
				resolved_path: to_c_string(&absolute.to_string_lossy()),
			});
		}
		Ok(())
	})
}
