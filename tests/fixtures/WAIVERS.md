# Golden-fixture equivalence waivers

The `golden_fixtures` corpus test (`crates/cerastream-core/tests/golden_fixtures.rs`)
checks that the `cerastream-core::graph` builder reproduces every one of the 126
read-only ceracoder pipelines under the normalized graph signature (see
`crates/cerastream-core/src/graph/signature.rs` for what the signature captures and
what it deliberately abstracts).

A waiver is allowed only when a fixture's **exact structural** reproduction would
mean copying a one-off inconsistency from the hand-maintained ceracoder corpus that
cerastream deliberately normalizes. Waivers are capped at **12 (≤10% of 126)** and
each must appear in the `WAIVERS` list in the corpus test.

| Fixture | Why waived |
|---------|-----------|
| `n100/h265_v4l_mjpeg_720p30` | Carries a one-off `audioresample sinc-filter-mode=full` + `audiochannelmix left-to-right=1.0` pair in its audio leg that **no other** n100 fixture has (every n100 v4l_mjpeg sibling — 720p/720p50/720p60/1080p* — uses the plain `alsasrc → a_delay → volume → audioconvert → voaacenc` chain). The builder emits the canonical n100 audio chain; reproducing this lone experiment would special-case a single resolution. Deliberate normalization. |

**Count: 1 of 12 budget used.**
