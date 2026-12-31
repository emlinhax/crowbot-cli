Read or stop a shell command started with `bash` and `background: true`.

- `action = "list"`: every background job with its id, status and command.
- `action = "output"`: what the job printed so far (the tail if long) and whether it still runs; pass its `id`.
- `action = "kill"`: stop the job and everything it started; pass its `id`.

A background job outlives the call that started it, not the session.
