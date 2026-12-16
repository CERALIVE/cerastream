# Journal severity [EXISTS]

The shared formatter lives in `cerastream-core::journal_level` because the
transport and HAL already depend on core and cannot depend on the binary.
The binary's `journal_level` module re-exports startup initialization. No new
crate dependency is needed; bitrate currently has no stderr diagnostics.

Before allocator setup or worker startup, `main` checks whether the decimal
`dev:ino` in `JOURNAL_STREAM` matches the device and inode of stderr
(`/proc/self/fd/2`). An inherited value for a redirected stream, a missing or
malformed value, or unavailable stderr metadata leaves prefixes disabled.
The shared `OnceLock` keeps that flag for the process lifetime.
Library-only callers initialize it on their first diagnostic. Formatting
accepts the flag explicitly so parallel tests never mutate the process environment.

Use `jlog!(Error, ...)`, `jlog!(Warning, ...)` or `jlog!(Info, ...)` for production
diagnostics. With the journal flag, Error prefixes every continuation with `<3>`
and Warning with `<4>`. Info remains unprefixed except for a `<6>` guard when its
content starts with a token journald would parse as another priority. Without
the flag, all levels retain the former `eprintln!` bytes, including raw NUL,
long lines and the final newline.
Writes use stderr under one standard output lock; stdout diagnostics and command
results stay unchanged. The service retains systemd's default prefix parsing.

Journal-mode framing preserves every original payload byte:

- LF and NUL separate journal records. Both original bytes remain in place;
  neither is escaped, quoted, replaced or dropped. Continuation text after either
  separator receives the appropriate priority prefix. CR alone and other control
  characters are unchanged.
- Only segments exceeding 32 KiB of payload are chunked. Each chunk ends at a
  UTF-8 character boundary and receives its own trusted prefix. Exactly one LF
  is inserted at a chunk boundary; this is the sole inserted non-prefix byte.
  Ordinary messages, including a 100-character diagnostic or the 203-byte spaced
  regression, remain one record.
- When a cut would end on whitespace, it moves earlier to the last non-whitespace
  character within the budget. The whitespace starts the next chunk, where the
  journal retains it after our prefix. If the entire budget is whitespace, the
  cut is forced at the UTF-8-safe budget anyway: the diagnostic is never refused
  or silently dropped. Journald may trim whitespace adjacent to that forced cut.
  Only whitespace may differ in storage; every non-whitespace byte and the
  intended priority must survive.
- Info's `<6>` guard covers `<0>` through `<7>` and their two- and three-digit
  zero-padded spellings at message, LF, NUL and chunk starts. This is an inserted
  priority prefix, not a content escape. Non-priority `<8>` or `<13>` tokens
  remain unchanged.
- Invalid UTF-8 cannot enter this formatter's `&str` boundary. EOF and sender-PID
  changes can flush the stream but cannot be encoded in message content.

The default journald `LineMax` is 48 KiB. A 32 KiB payload plus its prefix and LF
fits below that default. Configured limits below the emitted chunk budget are
unsupported; the formatter does not read configuration or impose a 78-byte floor.

Storage acceptance is baseline-relative. Journald applies its own trailing
whitespace/CR handling at original record breaks even without our formatter.
Compare concatenated stored `MESSAGE` bytes with a separate tiny emitter writing
the original bytes without prefixes or chunking, with `SyslogLevelPrefix=no`
and a sufficiently large `LineMax` to avoid baseline splits. Do not derive the
expected text from framed output or normalize it again. Ordinary nonblank text
must equal that actual baseline. Two narrow native-whitespace cases are allowed:

- Journald can retain a wholly whitespace record without a level prefix, yet
  omit it after an Error/Warning prefix. Thus `" \t "` stores three baseline
  bytes and zero Error/Warning bytes, and a whitespace-only segment between NULs
  may be omitted. Compare with either the full actual baseline or that baseline
  with only entire whitespace-only records omitted. Do not trim spaces inside
  nonblank baseline records; their bytes must remain exact.
- For the documented forced-whitespace-cut case, compare every non-whitespace
  byte and require the intended priority on every stored record.

These are storage-normalization limits, not content rewriting: the helper emits
every original payload byte, including whitespace, in both cases.

Classify existing calls by the fixed migration rule: a message starting with
`warning` or `warn:` (case-insensitive, after an optional bracketed module tag)
is Warning; otherwise an error path or a message starting with `error`, `fatal`,
`failed`, `cannot`, `could not` or `unable` is Error; everything else is Info.
In particular, a bare `WARN ` label alone is not the `warn:` spelling and does
not override an error path or promote an informational call. Keep message text
unchanged. IPC's tracing logger, schemas and bindings are outside this migration.

`cargo test -p cerastream-core --lib journal_level` checks stream identity matching
and rejection. `cargo test -p cerastream journal_level` checks flag-on/off formatting,
raw NUL, guarded priority tokens, control bytes, large UTF-8 chunks, forced
whitespace emission, original spaced-body reassembly, and real CLI output with
matching and redirected stderr. Prior systemd 257.13 verification compared the
original-emitter baseline with the shared formatter in a private container,
using a large baseline limit and the default 48 KiB formatted limit. Tiny-limit
conformance is not claimed. This is container evidence, not board qualification.
CI enforces the stderr macro policy with
`python3 scripts/check_loc.py gate --base origin/main`. It rejects bare
`eprintln!` in production source across the binary, core, HAL, transport and
bitrate crates, including feature-gated code. It uses the shared Rust lexer
and test classifier to exclude test/example paths and test-only modules.
Physical-board ingestion and volume are not claimed.

## Summary from the former README

Engine stderr diagnostics carry journal severity prefixes when `JOURNAL_STREAM`
matches stderr's device and inode. Errors use `<3>`, warnings use `<4>`, and
informational lines stay unprefixed unless `<6>` is needed to protect
priority-like message content.
Payload bytes, including raw NUL, stay unchanged. Long UTF-8 payloads use 32 KiB
chunks with one inserted LF at each boundary; small diagnostics remain one record.
Stored text is checked against an unprefixed journal baseline. Forced cuts inside
an over-budget whitespace run may change stored whitespace only; journald may
also omit wholly whitespace records after a priority prefix. The default
48 KiB journal line limit is supported; limits below the emitted chunk budget
are unsupported. Terminal and stdout bytes stay unchanged. See the
[journal severity contract](journal-severity.md).
