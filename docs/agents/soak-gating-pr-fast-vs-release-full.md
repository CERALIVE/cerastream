<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## SOAK GATING (PR-fast vs release-full)

The two long lifecycle soaks — `tests/e2e_stream.rs` (a real-SRT stream, **60 s** by
default) and `tests/store_and_forward.rs` (deliberate pre-/post-roll settle windows
around the outage) — read one shared knob, `CERASTREAM_E2E_SECS`, via
`tests/common/mod.rs` (`soak_secs` / `soak_settle`):

- **PR CI** (`ci.yml`, on `pull_request`): the `test` step sets `CERASTREAM_E2E_SECS=5`,
  so the e2e soak runs 5 s and the store-and-forward settle windows scale to a 500 ms
  floor. PR-CI soak wall-clock drops ~76 s → ~17 s.
- **Release-full** (push to main / a default local run): the knob is unset (the CI
  expression yields `""`, which the tests parse as absent), so the soaks run their full
  60 s / 2 s+3 s duration. The `publish-release.yml` `.deb` job runs `cargo build` only,
  not the soaks.

The knob shortens **only deliberate soak sleeps**. Every assertion still runs in both
modes, and the `wait_until` budgets (12 s / 30 s / 45 s) are safety ceilings that return
early — they are NOT soaks and are never gated. Coverage is identical in both modes
(Rule E). Never replace the default with a permanently short value.

