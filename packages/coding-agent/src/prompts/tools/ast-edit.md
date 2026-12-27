Structural AST-aware rewrites via ast-grep. Use for codemods where text replace is unsafe. Mixed-language paths are fine: each file is parsed in its own language, and a pattern only rewrites files it parses in.

- Metavariables in `pat` (`$A`, `$$$ARGS`) substitute into `out`. An `out` naming a metavariable the `pat` never binds is rejected (it would expand to empty text).
- A `.h` file is inferred as C; when the C parse has error nodes and the C++ parse is clean, the file is parsed as C++ instead (an explicit `lang` disables this).
- **Patterns match AST structure, not text.** `$NAME` = one node; `$_` = unbound; `$$$NAME` = zero-or-more.
  - Use `$$$NAME`, NOT `$$NAME` (invalid). Names UPPERCASE, whole node — partial like `prefix$VAR` fails.
- Same metavariable twice → MUST match identical code (`$A == $A` matches `x == x`, not `x == y`).
- Rewrite patterns MUST parse as single AST node. Non-standalone → wrap: `class $_ { … }`.
- TS: tolerate annotations — `async function $NAME($$$ARGS): $_ { $$$BODY }`. Delete with empty `out`: `{"pat":"console.log($$$)","out":""}`.
- 1:1 substitution — no splitting/merging captures.
- Matches are STAGED as a proposal, not applied: finalize with `resolve <one-sentence reason>` (apply) or `reject <reason>` (discard).
- Parse issues → malformed rewrite, not clean no-op. For one-off text edits, prefer the Edit tool.
