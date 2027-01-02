Ask zword, a reverse engineering engine, one question about a binary: decompile a function, find names, strings, references, bytes, constants or instructions, or emulate a function without running the file.
- `target` is the binary's path, or the 64-digit `binary_id` an earlier answer gave.
- `value` is what the command looks for or at, as listed below. An address starts with `0x`; anything else is a name.
- The other arguments are options; a command takes only the ones listed with it.
- An answer is JSON with a `status`. After `preparing`, ask the same again. After `partial`, something missing from the answer may still be in the binary.

Commands:
{commands}
