Run one analysis of a binary with zword, when zword is on `PATH`. zword is a fast reverse-engineering engine: it decompiles whole functions to typed C, finds functions and references, follows callers and callees, finds strings, searches bytes, constants and instructions, and emulates a function in its own lifted IR. Prefer it for reverse engineering over hand-reading disassembly, and over the `decompile` tool (kuna) when it is installed; use `decompile` when zword is missing.

- `target` is a path to a binary (imported on first use) or the 64-hex `binary_id` an earlier call returned; reuse the `binary_id` to skip importing again.
- `value` is the name, `0x` address, text, pattern or number the command takes, when it takes one.
- Results are JSON, compact and paged by default; pass `detail = "full"` for provenance and index details, and follow any `next_offset`, `next_call` or `cursor` field. A result with status `preparing` is retryable: call the same command again.
- Options are the tool's arguments other than command, target and value; pass only the options the command lists. Analysis results are cached in crowbot's own zword store, not in the project.

Commands:
{commands}
