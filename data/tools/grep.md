Search file contents with a regular expression (ripgrep syntax). Respects .gitignore.

- Returns `path:line: text` for each match, at most {max_results}. `context` adds that many lines before and after each match (at most {grep_context_max}), shown as `path-line- text`, with `--` between groups.
- `output: "files"` lists only the files that match; `output: "count"` gives how many lines match in each file.
- Narrow with `glob` (e.g. `*.ts`) or `path`, which may be a list of files and directories searched together; use `ignore_case` for case-insensitive search, `literal` to match text without regex syntax, and `multiline` to let a match span lines (newlines in a hit are shown as `\n`).
- Use this, not `grep` or `rg` in the shell: it needs no permission and its paths and line numbers feed straight into `read` and `edit`.
