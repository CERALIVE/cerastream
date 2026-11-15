# Audio clock and hand-over characterization

This opt-in integration target records current host behavior [EXISTS]. It does
not qualify physical HDMI, USB or Bluetooth capture, board clock drift, or long
running A/V synchronization. It changes no engine clock, buffer, timestamp,
startup budget or ownership policy.

Run from the repository root:

```sh
CERASTREAM_RUN_REAL_PIPEWIRE=required cargo test -p cerastream --test real_pipewire -- --nocapture
```

Without the environment variable, all four cases print `SKIP` and return before
opening GStreamer or starting a process. In required mode, missing tools are a
failure. Prerequisites are PipeWire, WirePlumber 0.5, `pw-dump`, `pw-top`,
`inotifywait`, GNU `timeout`, and GStreamer's `pipewiresrc`, `interaudiosink`,
`interaudiosrc`, audio conversion and test-source plugins. The stock configuration
files must exist under `/usr/share/pipewire` and `/usr/share/wireplumber`.

Each case runs in a fresh child process so GStreamer's cached PipeWire connection
cannot cross cases. Its private temporary directory owns `PIPEWIRE_RUNTIME_DIR`,
`XDG_RUNTIME_DIR`, configuration, state and cache. Stock configurations are copied
there; a `pipewire.conf.d` fragment adds exactly one virtual capture source.
WirePlumber runs its policy profile with hardware monitors and D-Bus disabled.
Neither ALSA devices nor the user's running audio server are used. Inherited
PipeWire configuration overrides are removed.

The socket watcher subscribes before the daemon starts. `pw-dump -m` supplies
node-appeared and running-state events; GStreamer state transitions and sample
delivery also have bounded waits. There are no sleep-based synchronization
windows. Every private test has a 40-second process-group timeout, including its
daemons. Normal teardown sets GStreamer pipelines to NULL, kills and reaps each
daemon and observer, joins reader threads and removes the directory. Receipts
and exit statuses appear in `--nocapture` output.

The driver observations parse the parent/child grouping in `pw-top -b -n 2`,
using registry IDs to distinguish the stream, virtual source and Dummy-Driver:
both `+` and `=` mark followers (`=` denotes asynchronous nodes).

- C1: the virtual source has `node.driver = true`, `priority.driver = 2000`,
  and no group override. Both source and capture stream follow that source.
- C2: only `pipewiresrc` gets
  `stream-properties="props,node.group=(string)pipewire.dummy"`. The printed
  PASS/FAIL means whether **both** source and stream follow Dummy-Driver.
- C4: only the virtual source gets `node.group = pipewire.dummy` and
  `priority.driver = 0`; there is no stream property. PASS/FAIL has the same
  meaning as C2.

C3 starts a live `audiotestsrc` through the engine's actual capture-bridge builder.
Capture buffers carry a source-time PCM marker after conversion, immediately
before `interaudiosink`. Five seconds of capture-buffer events elapse before
starting the program side through the engine's actual `interaudiosrc` builder.
The first non-silent delivered marker gives sample age against the same
monotonic clock. This deliberately does not use the rewritten program PTS as
the capture timestamp. Generated silence is excluded from sample-age measurement.
The characterization expects today's roughly one-second backlog (800-1400 ms).
Its printed FAIL denotes exceeding the desired 100 ms hand-over bound; the test
passes when it reproduces the current behavior.

Recorded on November 14, 2026, with PipeWire 1.6.11, WirePlumber 0.5.19 and
GStreamer 1.28.9, against main `bad62e3996f1473f1e46939a3937706e643dea6e`:

| Observation | Result in three consecutive required runs |
| --- | --- |
| C1 | PASS: source and stream are driven by `cerastream-test-source` |
| C2 | PASS: stream grouping makes both follow `Dummy-Driver` |
| C3 | FAIL against the desired 100 ms bound: sample ages 1024, 1031, 1033 ms |
| C4 | PASS: source grouping and priority zero make both follow `Dummy-Driver` |

All five tests (four characterizations plus the driver-output parser regression)
passed in each run. C3's FAIL is the observed latency defect, not a failed
characterization assertion. C2 selects the engine stream-property approach for
the clocking follow-up; these observations do not qualify physical capture.

The shared builders and element helpers were moved without changing their
properties, link order or error mapping. The three-second capture-open wait and
capture ownership remain in `engine/audio.rs`. The test includes these real
builder modules instead of copying their topology or exporting a test-only API.

Follow-up clocking work should select its implementation from the recorded C2
and C4 observations, then replace the C2/C3 characterization expectations with
the new requirements. Source grouping is a generic image-policy alternative
only when stream grouping fails and source grouping passes. Both failing
requires investigation before a clocking change.
