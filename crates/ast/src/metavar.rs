//! Metavariable names in ast-grep patterns and rewrite templates.
//!
//! `$NAME` binds one node, `$$$NAME` zero or more, and `$$$` / `$_` bind
//! nothing. Names are UPPERCASE (`[A-Z_][A-Z0-9_]*`): that is what keeps a
//! `$home` in a shell or JS template literal instead of silently becoming a
//! capture reference.

/// Metavariable names referenced by `text`, first-seen order, deduplicated.
///
/// Anonymous wildcards (`$_`, bare `$$$`) are not names and are skipped, as
/// are lowercase `$ident` runs that ast-grep reads as literal text.
pub fn names(text: &str) -> Vec<&str> {
	let mut names: Vec<&str> = Vec::new();
	let bytes = text.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] != b'$' {
			i += 1;
			continue;
		}
		let mut cursor = i + 1;
		if bytes.get(cursor..cursor + 2) == Some(b"$$") {
			cursor += 2;
		}
		let starts = bytes
			.get(cursor)
			.is_some_and(|byte| byte.is_ascii_uppercase() || *byte == b'_');
		if starts {
			let mut end = cursor + 1;
			while bytes
				.get(end)
				.is_some_and(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
			{
				end += 1;
			}
			let name = &text[cursor..end];
			if name != "_" && !names.contains(&name) {
				names.push(name);
			}
			i = end;
			continue;
		}
		i += 1;
	}
	names
}

/// Why `template` cannot be applied to matches of `pattern`, when it names a
/// metavariable the pattern never binds.
///
/// ast-grep substitutes only the names a match bound: an unbound `$NAME` in a
/// template renders to empty text, which turns a mistyped template into a
/// destructive rewrite that still reports success. Callers reject it instead.
pub fn template_mismatch(pattern: &str, template: &str) -> Option<String> {
	let bound = names(pattern);
	let unbound: Vec<&str> = names(template)
		.into_iter()
		.filter(|name| !bound.contains(name))
		.collect();
	if unbound.is_empty() {
		return None;
	}
	let listed = unbound
		.iter()
		.map(|name| format!("${name}"))
		.collect::<Vec<_>>()
		.join(", ");
	let bound_list = if bound.is_empty() {
		"none".to_owned()
	} else {
		bound
			.iter()
			.map(|name| format!("${name}"))
			.collect::<Vec<_>>()
			.join(", ")
	};
	Some(format!(
		"template references {listed} which the pattern never captures (unbound metavariables \
		 expand to empty text); captured: {bound_list}"
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_reads_single_and_multi_captures() {
		assert_eq!(names("oldApi($$$ARGS)"), vec!["ARGS"]);
		assert_eq!(names("return $A + $B;"), vec!["A", "B"]);
		assert_eq!(names("$A == $A"), vec!["A"]);
	}

	#[test]
	fn names_skips_anonymous_and_literal_dollars() {
		assert_eq!(names("foo($_, $$$)"), Vec::<&str>::new());
		assert_eq!(names("echo $home \"$1\""), Vec::<&str>::new());
		assert_eq!(names("${FOO}"), Vec::<&str>::new());
	}

	#[test]
	fn template_mismatch_reports_unbound_names_and_the_bound_set() {
		let issue = template_mismatch("out.emplace_back(\"a\")", "$V.emplace_back($ARG)")
			.expect("unbound names are rejected");
		assert!(issue.contains("$V, $ARG"), "{issue}");
		assert!(issue.contains("captured: none"), "{issue}");
		let ok = template_mismatch("oldApi($$$ARGS)", "newApi($$$ARGS)");
		assert_eq!(ok, None);
	}
}
