<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## COMMANDS

```bash
bun install
bun run typecheck   # tsc --noEmit
bun run lint        # biome check . (shared @ceralive/biome-config canon)
bun test            # 6 guard suites (see TESTS); the live-engine suite self-skips
                    # unless an engine binary is present (see below)
bun run build       # emit dist/
```

The live-engine suite spawns a real control server. To run it, build the engine
example first (the CI `bindings-live` job does this):

```bash
cargo build -p cerastream-ipc --example ipc-echo-server   # from the repo root
cd bindings/typescript && bun test                        # live suite now runs
# or point at Task 29's real engine once its run-CLI is settled:
CERASTREAM_TEST_ENGINE=/path/to/cerastream bun test
```

