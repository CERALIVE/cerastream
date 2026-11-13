<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## AUDIO SWITCHING (Phase 1.5)

Live audio source switching is implemented and wired end-to-end (Tasks 17–21):

- **`AudioSwitchGraph`** (`crates/cerastream-core/src/switching/audio_graph.rs`): caps-locked
  two-leg audio `fallbackswitch` graph with a gap meter (`switch_gap_ms()`). Built
  best-effort in `Session.audio_switch`; a build failure disables audio switching without
  affecting the video stream.
- **`switch-audio` IPC method** (additive, not in `V1_METHODS`): drives
  `AudioSwitchGraph::set_active()`; unknown `audio_input_id` → `cerastream.audio.device_not_found`
  (-32006). Schema: `switchAudioParamsSchema` / `switchAudioResultSchema`.
- **`switch.media_class`** on the `switch` event: additive optional field (`"video"` |
  `"audio"`); absent on legacy emitters. `switch-audio` emits `Some(Audio)`;
  `switch-input` emits `None` (behavior unchanged).
- **`reload-config.audio.delay_ms`** (additive): live A/V-sync delay on `Role::AudioDelay`
  (`identity name=a_delay`), applied as a source-pad running-time offset of
  `ms × 1_000_000` ns. Clamped to
  `AUDIO_DELAY_MAX_MS` (2000 ms). No-op on a graph without an `a_delay`
  element. A live raise leaves an audio gap equal to the difference; lowering
  drops the difference. Device, silence and embedded network audio use this
  delay; a late network audio pad and a session rebuild retain the last live
  value. Previously the unsynchronized identity's `ts-offset` moved no audio,
  so an existing nonzero saved delay starts shifting audio with this fix.
  Verified with synthetic live sources only; physical capture and board checks
  remain owed.
- **`get-capabilities.audio_live_switch`** flag: `Some(true)` when the audio switcher is
  present. CeraUI gates live-audio UI on this flag (G2 guardrail — never on version string).
- **A/V-sync harness** (`crates/cerastream-core/tests/avsync_audio_switch.rs`): three tests
  (happy-path pipeline, desync-detection, synthetic unit). Thresholds: `AUDIO_GAP_MAX_MS=40`,
  `AV_PTS_DELTA_MAX_MS=80`, `VIDEO_GAP_MAX_MS=67`. Skips gracefully without ffprobe.
- **Schema version**: `SCHEMA_VERSION = "0.18.0"`, synced in both `constants.rs` and
  `constants.ts` and NEVER moved on one side alone — a Rust-only stamp makes `hello`
  advertise a version whose TS counterpart does not exist. The release pair is engine
  `2026.9.3` / npm `2026.9.6` (schema `0.18.0`), replacing npm `2026.9.5`
  (schema `0.17.0`). Verify registry publication before consumption; a prepared
  version is not a published artifact. Full per-version history: [`docs/adr/schema.md`](../adr/schema.md)
  "Schema version history".

Where to look:

| Task | Location |
|------|----------|
| Audio switcher graph | `crates/cerastream-core/src/switching/audio_graph.rs` |
| Audio switch IPC dispatch | `crates/cerastream-ipc/src/dispatch.rs` (`switch-audio` arm) |
| Audio switch engine wiring | `crates/cerastream/src/engine.rs` (`drive_audio_switch`, `Session.audio_switch`) |
| A/V-sync harness | `crates/cerastream-core/tests/avsync_audio_switch.rs` |
| Audio switching tests | `crates/cerastream-core/tests/switching_audio.rs` |
| Audio delay constant | `crates/cerastream-ipc/src/constants.rs` (`AUDIO_DELAY_MAX_MS`) |

