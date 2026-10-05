<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CONVENTIONS

- **Zod-first**, following the ceracoder bindings convention (`z.object` /
  `z.enum` / `z.infer`). snake_case domain field names — never engine internals.
- **Additive-only** within protocol major `cerastream-ipc/1` (ADR-0002 §4): new
  optional fields / methods / events are minor; any removal or semantic change
  bumps both the protocol major and the npm major. Exported surface is **frozen**.
- **No `any`.** Strict TS (`noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`).
- **Bun-native runtime.** The client/transport use Bun sockets only — no
  node-gyp/native deps, no `gst`/FFI. Keep the published surface dependency-free.

