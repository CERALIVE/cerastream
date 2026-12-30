<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## OPAQUE ALSA PCM SPECS (2026-08-21) [EXISTS — ALSA ARM ONLY]

**Backend scoping.** Everything in this section describes `[audio] backend = "alsa"`,
and it stays the rollback hatch for a Bluetooth microphone: the whole `bluealsa:`
route, its one-handle lease and its `audio-pcm-spec` gate are untouched and fully
functional. On the PipeWire arm the same hardware is reached as an ordinary node
instead (see [PipeWire tokens](pipewire-capture-is-a-configuration-so-its-token-is-too-2026.md)), and the one-handle lease
around an opaque PCM is retired — ADR-0010 §1.1 classifies it exclusivity-only. What
carries over unchanged is the vocabulary rule: an explicitly named target that does
not resolve fails typed and never substitutes another device.

**Image boundary.** The BlueALSA example below describes older installations,
not the shipped PipeWire/WirePlumber image. See [ADR-0010](../adr/ADR-0010-pipewire-capture.md).

`sources::AlsaPcmSpec` is the shared seam for physical ALSA cards versus plugin-defined
PCM addresses. `Card { device, card_id }` retains the existing stable-card identity
behavior (`hw:CARD=…`, `plughw:CARD=…,DEV=…`, and bare card ids). `Opaque(String)`
carries addresses such as `bluealsa:DEV=…,PROFILE=sco` byte-for-byte to every
`alsasrc` open. Opaque PCMs are not in `/proc/asound`, so the idle meter treats an
explicit opaque preference as its own non-card target rather than waiting for a
registry row that can never exist; physical-card hotplug cannot evict it.

The existing ADR-0007 lease remains the ownership authority: sidecar release precedes
program open, no meter capture opens for launch/session/teardown (ADR-0007 §14), and the
same sidecar identity reacquires after stop. Program open still preflights and returns
the typed `audio-device-unavailable:` failure when the plugin PCM is absent. Mid-stream
loss still uses the device→silence actuator and 3 s rebuild cadence; repeated opaque
rebuild errors are logged at most once per 30 s. Capability negotiation is the exact
`audio-pcm-spec` token in `ENGINE_FEATURES`; no IPC field or schema shape changed.

Regression coverage spans classifier/card-key rejection, override/source projection,
typed missing-device failure, retry-log rate limiting, capability emission, and one
single-handle lease test covering opaque sidecar → program → loss/failover/rebuild/
recovery → sidecar.

**Who consumes this seam, and what the engine deliberately does NOT own.** Its first
real consumer is CeraUI's Bluetooth microphone: the device half enumerates
`org.bluealsa` capture PCMs, hands the engine
`bluealsa:DEV=<MAC>,PROFILE=sco` through `AudioConfig.device`, and gates the offering
on the `audio-pcm-spec` token in this engine's `features` array. The engine sees an
opaque string and nothing more — **it has no Bluetooth vocabulary, no BlueZ dependency,
and no re-promote RPC.** Mid-stream loss recovery is entirely the audio actuator's
(device→silence at 1100 ms, rebuild on the 3 s cadence); CeraUI only *narrates* it to
the operator. Keep it that way: teaching the engine what a MAC address means would
duplicate a registry that already lives one layer up, and adding a re-promote call
would give two components authority over one handle. See the [CeraUI microphone contract](https://github.com/CERALIVE/CeraUI/blob/main/docs/agents/the-bt-microphone-is-a-source-not-a-special-case.md#the-bt-microphone-is-a-source-not-a-special-case-exists) for the device half.

Because the token is the whole contract, a consumer pinned to an older binding whose
`ENGINE_FEATURES` constant predates `audio-pcm-spec` still works — the gate reads the
wire field, not the constant — and fails **closed** on the minimal-safe fallback rung,
which carries no `features` at all.

