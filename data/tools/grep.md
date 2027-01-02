Search file contents with a regular expression (ripgrep syntax). Respects .gitignore.

- Returns `path:line: text` for each match, at most {max_results}. `context` adds that many lines before and after each match (at most {grep_context_max}), shown as `path-line- text`, with `--` between groups.
- `output: "files"` lists only the files that match; `output: "count"` gives how many lines match in each file.
- Narrow with `glob` (e.g. `*.ts`) or `path`, which may be a list of files and directories searched together; use `ignore_case` for case-insensitive search.
- `literal` searches for the text as it is, so `foo(a[0])` needs no escaping. `multiline` lets a pattern cross lines (`(?s)` makes `.` match line breaks too); each line of a match is shown.
- Use this, not `grep` or `rg` in the shell: it needs no permission and its paths and line numbers feed straight into `read` and `edit`.
