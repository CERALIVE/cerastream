<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## PURE-LOC GATE + LEGACY DEBT REGISTER (Todo 6)

A per-file **pure-LOC** gate keeps the engine/builder split (Todos 7-11) honest.
The counter (`scripts/check_loc.py`, stdlib-only Python) reports two numbers per
Rust file:

- **physical** LOC (`wc -l`) and **pure** LOC — production lines only: physical
  minus every line inside a `#[cfg(test)]` block, minus whole files under a
  `tests/` directory, minus generated files. `#[cfg_attr(test, …)]` and
  `#[cfg(not(test))]` are production (never excluded); `#[cfg(test)]`-lookalike
  text in comments / raw strings / char literals is never misclassified.

```bash
python3 scripts/check_loc.py count --all           # physical+pure per file (repo scan)
python3 scripts/check_loc.py gate --base origin/main       # PR gate (CI)
python3 scripts/check_loc.py check-register --base origin/main   # monotonicity only
python3 -m unittest discover -s scripts/tests      # counter fixture tests
```

Gate (PURE LOC): **WARN > 750, FAIL > 1000** — a file at exactly 1000 PASSES. The
FAIL gate is enforced **only for files the PR touches** (`git diff --name-only
origin/main...`), so a legacy violator a PR does not touch never fails it.

**The bounds were 300/400 until 2026-08-22.** That was well under what idiomatic
Rust actually looks like — a module holding one cohesive concern routinely runs
past 400 lines once its doc comments and error paths are counted — and it had
started to cost more than it bought: it forced splits whose only justification was
the counter, and it kept nine ordinary files parked in the debt register. 750/1000
puts the warn line where a file genuinely starts to want a second look and the fail
line where it has stopped being one unit of anything. The gate's MECHANISM is
unchanged; only the two constants moved.

[`legacy-loc-debt.txt`](../../legacy-loc-debt.txt) registers the current violators
(every file with pure LOC > 1000 — measured, cross-checked repo-wide), each with
`ceiling=<measured pure LOC at registration>`. A registered file may **shrink but
never grow** past its ceiling (no-regrowth). Ceilings are **monotonic**: a ceiling
may be lowered when a file shrinks, but `check-register` **rejects any raise**
versus git history. A file **leaves** the register once its pure LOC is ≤ 1000 (the
default gate then governs it). The [`loc-gate` CI job](../../.github/workflows/ci.yml)
runs the fixture tests, the monotonicity check, and the touched-files gate.

**The register is currently EMPTY**, by that rule rather than by forgiveness: its
nine rows topped out at `engine.rs` (711 pure), so the raise put every one of them
under the default gate. Each is now held to the default 1000 ceiling — STRICTER
than the bespoke per-file ceiling it used to carry — and still WARNs above 750. The
first file to genuinely exceed 1000 earns a row exactly as before.

The engine/builder splits those bounds originally drove (Todos 7-11) all stand:
`engine.rs` remains the coordinator/facade that dispatches to the `engine/*` concern
modules, and `engine/preview.rs` / `engine/session.rs` remain split into
`preview` + `preview_leg` + `preview_publish` and `session` + `build` + `lifecycle`.
Those cuts follow real seams and are worth keeping on their own merits — a threshold
that would now permit the un-split file is not a reason to undo one.

The `cerastream-core` graph builder split the same way (Todos 10-11, behavior-frozen):
`graph/builder.rs` keeps the DSL (`Ctx`/`Seq`) + assembly (`build`/`build_capture_leg`/
`build_passthrough`), while the per-platform pipeline templates moved behind the platform
enum into `graph/templates/{generic,jetson,n100,rk3588}.rs` (+ `templates/mod.rs` shared
vocabulary and `templates/encoders.rs` codec-encoder factories). The formerly-hardcoded
device nodes and ALSA card strings now resolve through the pure `graph/device_selection.rs`
probe seam (override > probe-identity > typed refusal for island capture;
legacy platforms retain their defaults), and `graph/render.rs`
(`render_launch_string`) is the single production renderer the `dump-pipeline` diagnostic
and the fixture matrix both go through. All template + selection modules sit well inside
the default gate (unregistered); the 64-cell `tests/fixtures/pipeline-matrix/` corpus is
the byte-freeze tripwire. Builder unit tests live in `graph/builder/tests.rs`.
The additional `tests/fixtures/render-freeze/` corpus [EXISTS] pins every byte of
the builder render for all 126 golden fixture inputs, with unsupported builds
recorded as `UNSUPPORTED: <error>`. `tests/fixture_decode/mod.rs` supplies the
same inputs to `golden_fixtures` and `fixture_render_freeze`; the former's
signature assertions remain unchanged. Run
`cargo nextest run -p cerastream-core --test fixture_render_freeze --test golden_fixtures`.
Only `UPDATE_FIXTURES=1` rewrites the new snapshots; normal runs compare them
and report the first differing line.
[`docs/PIPELINES.md`](../PIPELINES.md) is generated from real builder graphs,
with one-line shapes plus the lossless renderer output; `pipelines_doc` fails on
byte drift. Phase-7 retirement decisions and scope are in
[`docs/media-island/ledger/phase7.md`](../media-island/ledger/phase7.md).

There is intentionally **no `clippy::file_length` lint** (it does not exist) — the
script IS the per-file gate. Two complementary complexity lints are enabled in the
workspace lint table (`Cargo.toml [workspace.lints.clippy]`, thresholds in
[`clippy.toml`](../../clippy.toml)): `too_many_lines` (300) and `cognitive_complexity`
(30), set just above today's worst case and ratcheted down by the refactor todos.

The workspace also enables one bounded six-lint pedantic/nursery subset:
`suspicious_operation_groupings`, `unchecked_time_subtraction`,
`significant_drop_in_scrutinee`, `redundant_clone`, `needless_collect`, and
`nonminimal_bool`. The complete warn-only discovery inventory, accepted/rejected
rationale, panic-shortcut audit, and dead-code/dependency results are recorded in
[`docs/notes/static-quality-audit.md`](../notes/static-quality-audit.md). Do not
turn on the whole `pedantic` or `nursery` group as a follow-on cleanup; widen the
set only through a separately bounded review. `scripts/check_unwrap_audit.sh` is
the production `.unwrap()` gate and reuses `check_loc.py`'s cfg-aware Rust lexer.

