<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## PIPEWIRE CAPTURE IS A CONFIGURATION, SO ITS TOKEN IS TOO (2026-08-28) [EXISTS]

The section above is the ALSA arm's answer to a Bluetooth microphone: CeraUI hands the
engine an opaque `bluealsa:` string and the engine never learns what it means. That path
is **untouched and stays the rollback hatch**. This is the PipeWire arm's answer, and the
point is that it needed almost nothing.

**A Bluetooth microphone is an ordinary PipeWire node.** It publishes a `node.name` and
an `object.serial` and no `api.alsa.*` property at all. Todo 25's `pw_identity` matched a
selection ONLY through ALSA card aliases, so such a node was openable by the graph
(`target_object()` answered) and yet unreachable from a persisted selection — nothing to
match on. `resolve_target` now runs two passes over the node list: **card aliases across
the whole list first**, then a node's **own address** (`node.name`, or `object.serial`).
That ordering is load-bearing, not cosmetic — a single pass would let registry order
decide whether a card selection landed on the card that owns it. Everything downstream
follows from that one function: `monitor::to_discovered` gives a card-less node its
`node.name` as its `id` (an `object.path` id would NAME the node without being able to
OPEN it, and the removal chain in `device_id` mirrors it element for element or the node
could never be evicted), `registry::pipewire_target` resolves it for the program leg, and
`meter_select` makes it an idle-meter candidate. Persistence is `node.name` ONLY —
`object.serial` is re-issued per node creation, so persisting it names a different node
after the next reconnect, while still being accepted as a live address.

**Program-audio presence uses that resolver too.** `ProgramAudioBranch::device_present`
is backend-aware: the ALSA arm keeps its physical-card/opaque-PCM classification
unchanged, while the PipeWire arm re-runs `registry::pipewire_target` against the
CURRENT committed node identities. Classifying both arms through `AlsaPcmSpec` turns a
bare `node.name` into a physical-card id and then searches only `alsa_card_id`; every
card-less node consequently looks absent, so the actuator selects silence and skips the
rebuild forever. Presence, initial resolution, and rebuild eligibility must therefore
share `resolve_target`'s true-card-id-first, compatibility-alias-second,
node-address-last answer on PipeWire.

**Still no Bluetooth vocabulary anywhere in the engine.** No MAC parsing, no BlueZ or
D-Bus dependency, no re-promote RPC — the rule the section above states is intact, and
this arm honours it by having nothing to say about Bluetooth at all. A card-less node is
just a node whose card fields are empty; a network or virtual source resolves identically
with no further work. (Transport classification is deliberately NOT extended either:
reading a `bluez5` hint to badge the row `bluetooth` would be exactly the vocabulary this
forbids. That is CeraUI's call from its own registry.)

**One property key is READ, and reading it is not vocabulary.** `sources/props.rs` carries
`api.bluez5.address` as a candidate for `device_address`, projected onto the additive
optional `list-devices.device.device_address`. That is a candidate-list lookup exactly like
`device.path` or `device.serial` — the engine does not parse the value, does not classify a
device by its presence, and does not branch on it anywhere, so carrying an address changes
NO other field on the record (asserted, not reviewed:
`a_node_that_advertises_a_device_address_carries_it_verbatim`). It exists because CeraUI
owns the Bluetooth registry — pairing, MAC vocabulary, `bt:<underscored-MAC>` persisted ids
— and had nothing on the wire relating a row it already owned to the node the engine lists.
The line to hold is the one that has always been there: reading a named key opaquely is
allowed, DERIVING anything from it is not.

**The `pipewire-capture` feature token describes the RUNNING configuration.** It is the
first token that does. `ENGINE_FEATURES` is the CATALOG; `capabilities_impl` filters it
through `advertised_features(…)`, emitting `pipewire-capture` only when `[audio] backend
= "pipewire"` AND `graph::audio_backend_available` — the graph builder's OWN factory
check, deliberately reused rather than re-probed — confirms the image installs
`pipewiresrc`. A consumer gates fail-closed on the wire array exactly as it does for
`audio-pcm-spec`, so advertising the catalog unconditionally would invite a call the
engine refuses: the same failure the token exists to prevent, inverted. `SCHEMA_VERSION`
does not move — the array is an existing field and the token is a new value in it.

Regression coverage: two-pass resolution and its negative controls
(`sources::pw_identity`), the id/removal chains and the registry round-trip
(`sources::monitor`), per-arm candidate selection (`engine::meter_select`), the filter
both ways plus a real per-arm `get-capabilities` (`engine/tests/general.rs`), and the
catalog itself (`cerastream-ipc::constants`, mirrored by the TS parity suite). Program
presence and full loss→silence→rebuild→fresh-delivery→re-promotion are locked by
`a_cardless_pipewire_node_recovers_through_program_audio_presence_and_actuation`.

