<!-- No statistics dumps, no auto-generated changelogs, no diffstat blocks, no AI narration. -->

**Affected repo & language:** cerastream / Rust (+ TypeScript bindings)

## What

<!-- What changed? One paragraph, plain English. -->

## Why

<!-- Why does this change exist? Link issues / ADRs / specs if relevant. -->

## How to verify

<!-- Concrete steps a reviewer can follow:
     cargo test --all && cargo clippy --all-targets -- -D warnings && cargo fmt --check
     cd bindings/typescript && bun install && bun test -->

## Risks

<!-- What could break? Rollback plan if needed. "None" is fine if genuinely none. -->

---

**Checklist**

- [ ] Docs updated if behavior or structure changed (Rule A: AGENTS.md, README, docs/, ARCHITECTURE.md)
- [ ] User docs (Rule G): no user-visible change, OR ceralive-docs PR <link> updates English and Spanish, plus ceralive-website PR <link> if a landing claim changed
- [ ] Started from updated main; branch rebased on latest `main` (Rule B)
- [ ] Local orchestration scratch dir is referenced in no tracked file but `.gitignore` (Rule D); no `../`-escaping paths
- [ ] Crate count still ≤ 6 — a 7th crate carries written justification here and updates `docs/CRATES.md` + `docs/ARCHITECTURE.md` §1
- [ ] `tests/fixtures/pipelines/` untouched (or an intentional refresh with regenerated `fixtures.sha256` + new origin SHA)
- [ ] Full gate green: `cargo test --all`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `bun test` (bindings)
