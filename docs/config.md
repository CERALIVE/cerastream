# cerastream configuration

cerastream's native config format is **TOML**, parsed with `serde` in
`cerastream-core` (module `cerastream_core::config`). The legacy ceracoder **INI**
format is read **only for migration** — there is no YAML/JSON format and no new
persisted file location.

The schema mirrors ceracoder's `src/core/config.c` and extends it with three
cerastream-only sections. Defaults match `config.c:config_init_defaults`; field
names align with the `@ceralive/cerastream` IPC contract
([`adr/schema.md`](adr/schema.md)).

## Schema

```toml
[general]
min_bitrate = 300        # Kbps   (default 300; ceracoder DEF_MIN_BITRATE)
max_bitrate = 6000       # Kbps   (default 6000)
balancer    = "adaptive" # adaptive | fixed | aimd

[srt]
latency = 2000           # ms     (default 2000; range 100..=10000)

[adaptive]
incr_step      = 30      # Kbps
decr_step      = 100     # Kbps
incr_interval  = 500     # ms
decr_interval  = 200     # ms
loss_threshold = 0.5     # 0.0..=1.0

[aimd]
incr_step     = 50       # Kbps
decr_mult     = 0.75     # (0.0, 1.0]
incr_interval = 500      # ms
decr_interval = 200      # ms

[ipc]                    # ADR-0002 §3
socket_dir = "/run/cerastream"   # control.sock / preview.sock live here

[preview]                # ADR-0002 §5
enabled = true
tier    = "webcodecs"    # webcodecs | webrtc

[switching]              # ARCHITECTURE §4
mode = "manual"          # manual | auto
```

`[general] [srt] [adaptive] [aimd]` are carried 1:1 from ceracoder. `[ipc]`,
`[preview]`, and `[switching]` are new cerastream sections with the defaults shown.

## Semantics

- **Missing keys → defaults.** Any absent table or key resolves to its default
  (ceracoder's missing-key behaviour). A config of `{}` equals `Config::default()`.
- **Invalid values → typed error, never a silent default.** An out-of-range or
  malformed value produces a [`ConfigError`] carrying one [`FieldError`] per
  violation, each addressed by its dotted path (e.g. `srt.latency`). Range checks:
  `latency ∈ 100..=10000`, `min_bitrate ≤ max_bitrate`, bitrate/interval fields
  `≥ 1`, `loss_threshold ∈ 0.0..=1.0`, `decr_mult ∈ (0.0, 1.0]`. Field paths map
  onto the IPC `cerastream.params.invalid` error (ADR-0002).
- **Unknown keys/sections are ignored** (ceracoder semantics; also keeps the schema
  additive — ADR-0002 §4).
- **Reload** is `Config::reload(path)` — an atomic re-read used by the
  `reload-config` IPC request and the transitional `SIGHUP` shim (ADR-0002). It
  returns the new config or a typed error; the caller's current config is never
  partially mutated.

## INI → TOML migration

```bash
cerastream migrate-config --in ceracoder.conf --out cerastream.toml
```

The subcommand detects INI by extension (anything not `.toml`), logs a deprecation
notice, validates, and writes canonical TOML. It is the path the `.deb` postinst
uses to migrate an existing `ceracoder.conf` on upgrade. A migrated file re-parses
to an equal struct (round-trip stable); an out-of-range legacy value is rejected
with a field-path error rather than silently migrated.

Library entry points (`cerastream_core::config`): `Config::from_toml_str`,
`Config::from_ini_str`, `Config::to_toml_string`, `Config::load`,
`Config::reload`, `Config::validate`, and `migrate_file`.

## Tests

`crates/cerastream-core/tests/config_tests.rs` — defaults transcribed from
ceracoder `tests/test_integration.c`, INI/TOML round-trip equality against the
fixtures in `tests/fixtures/` (`ceracoder.conf.example`, `cerastream.toml`,
`ceracoder.conf.invalid`), and field-path validation cases.
