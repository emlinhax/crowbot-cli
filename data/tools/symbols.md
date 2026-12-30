Map a repository or jump to a declaration in Rust, Python, JavaScript or TypeScript. Returns `path:line: kind name` for `read`.

- Omit `query` for an overview across files. Give a name or part of one for a case-insensitive lookup, exact names first. Narrow `path` to a file or directory.
- Uses line patterns, not a parser; it can miss declarations or match examples. Use `grep` for references and other languages.
- Respects ignore files. Shows at most {max_results} declarations; indexes up to {symbol_index_files} source files and {symbol_index_entries} declarations, skipping files over {symbol_file_bytes} bytes.
