//! Live proof that the idle meter's `alsasrc → level → fakesink` sidecar
//! (ADR-0007) hands the engine a reading off a REAL ALSA capture card — the half
//! of the always-on meter that `audio_meter_wiring`'s fake sidecar can only
//! assume, and that `meter_sidecar`'s own in-module tests prove hermetically on a
//! substituted tone source.
//!
//! Nothing is substituted here: [`build_meter_sidecar_spec`]'s exact elements and
//! properties, the real `RealizedGraph`, the real [`MeterSidecarPipeline`], the
//! real [`AudioMeterHost`], on the first capture card `/proc/asound` reports.
//! Skipped where no capture card exists (CI runners, headless builders) — the
//! hermetic in-module pair is the gate, this is the hardware confirmation.
//!
//! The bug it confirms fixed (F16 correction, board `192.168.78.131`): the DJI
//! Osmo Pocket 3's card was clocking audio perfectly — `arecord` on
//! `hw:CARD=DJIPocket3,DEV=0` produced 80.5% non-zero PCM, and
//! `/proc/asound/card5/pcm0c/sub0/status` showed `state: RUNNING` with `hw_ptr`
//! advancing under cerastream's OWN pid — while the meter reported nothing,
//! because the sidecar's error poll was destroying the `level` backlog before the
//! level poll could read it.

#![cfg(feature = "gst")]

use std::path::Path;
use std::time::{Duration, Instant};

use cerastream_core::preview::{
    AudioMeterHost, MeterObservation, MeterSidecar, MeterSidecarPipeline,
};
use cerastream_testkit::skip;

use gstreamer as gst;

/// How long a test waits for the first reading. Two orders of magnitude over the
/// `level` element's 100 ms post interval, so only a real stall trips it.
const DELIVERY_BUDGET: Duration = Duration::from_secs(5);

/// Gap between polls, comfortably longer than the `level` post interval so a
/// healthy sidecar always has a reading queued when it is asked.
const POLL: Duration = Duration::from_millis(150);

/// How many polls in an unbroken row must each yield a reading. One is not
/// evidence — the bus keeps filling from the streaming thread, so even a starved
/// poller can pick up a message posted between its two calls. A run is evidence.
const CONSECUTIVE_DELIVERIES: usize = 10;

/// `hw:CARD=<id>` for every ALSA card exposing a capture PCM, read the same way
/// the engine's own device discovery reads it. Sorted so a run is reproducible.
fn capture_cards() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc/asound") else {
        return Vec::new();
    };
    let mut cards: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| has_capture_pcm(p))
        .filter_map(|p| std::fs::read_to_string(p.join("id")).ok())
        .map(|id| format!("hw:CARD={}", id.trim()))
        .filter(|d| !d.ends_with('='))
        .collect();
    cards.sort();
    cards
}

/// A `/proc/asound/cardN` directory holding at least one capture PCM (`pcm*c`).
fn has_capture_pcm(card: &Path) -> bool {
    card.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("card") && n.len() > 4)
        && std::fs::read_dir(card).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("pcm") && n.ends_with('c'))
            })
        })
}

/// `Some(sidecar)` when this host has a capture card the sidecar can actually
/// open. `None` (with a reason) otherwise.
fn open_sidecar() -> Option<MeterSidecarPipeline> {
    gst::init().expect("gst init");
    for factory in ["alsasrc", "level", "fakesink"] {
        if gst::ElementFactory::find(factory).is_none() {
            skip!("meter_sidecar_live: '{factory}' is not installed");
            return None;
        }
    }
    let candidates = capture_cards();
    for device in &candidates {
        match MeterSidecarPipeline::realize_open(device) {
            Ok(sidecar) if sidecar.is_open() => {
                eprintln!("metering ALSA capture device '{device}'");
                return Some(sidecar);
            }
            // Busy, or a card whose capture PCM will not take the sidecar's caps.
            // Another card may still serve.
            _ => eprintln!("'{device}' would not open for capture; trying the next card"),
        }
    }
    // Real hardware, so not `skip!`: no CI runner has a capture card.
    eprintln!("SKIP meter_sidecar_live: no openable ALSA capture card among {candidates:?}");
    None
}

/// The sidecar polled EXACTLY as `AudioMeterHost::tick` polls it — the device
/// error first, then the level — must keep delivering off real hardware.
#[test]
fn a_real_capture_card_keeps_delivering_levels_when_polled_in_the_hosts_order() {
    let Some(mut sidecar) = open_sidecar() else {
        return;
    };

    let deadline = Instant::now() + DELIVERY_BUDGET;
    let mut run = 0usize;
    let mut errored = false;
    let mut delivered = 0usize;
    let mut polls = 0usize;

    while Instant::now() < deadline && run < CONSECUTIVE_DELIVERIES {
        // The production order, verbatim, with nothing between the two calls.
        errored |= sidecar.take_device_error();
        polls += 1;
        match sidecar.poll_level() {
            Some(level) => {
                assert!(
                    !level.rms_db.is_empty() && !level.peak_db.is_empty(),
                    "a reading must carry per-channel values, got {level:?}"
                );
                assert!(
                    level.is_valid(),
                    "a reading must be real dBFS (<= 0, not NaN), got {level:?}"
                );
                run += 1;
                delivered += 1;
            }
            None => run = 0,
        }
        std::thread::sleep(POLL);
    }

    assert_eq!(
        run, CONSECUTIVE_DELIVERIES,
        "delivered {delivered} level(s) in {polls} poll(s) and never managed \
         {CONSECUTIVE_DELIVERIES} in a row (device error seen: {errored}). A running ALSA \
         card must reach the meter on EVERY poll."
    );
}

/// The whole production chain end to end: an [`AudioMeterHost`] ticking a real
/// sidecar must record delivery and publish a real `Level`.
///
/// `has_produced_level()` is the exact predicate the engine's ADR-0007 §10
/// delivery confirmation demotes on. With the bus starved it stayed false forever,
/// so the engine demoted a healthy card after its 2 s probe window and re-probed it
/// 10 s later — the ~12 s open/close cycle measured on the board, which no amount
/// of watchdog re-asserting could break.
#[test]
fn the_host_records_delivery_and_publishes_a_level_from_a_real_card() {
    let Some(sidecar) = open_sidecar() else {
        return;
    };
    let mut host = AudioMeterHost::new(sidecar, Some("card:test".to_string()));

    let deadline = Instant::now() + DELIVERY_BUDGET;
    let mut published = Vec::new();
    while Instant::now() < deadline && !host.has_produced_level() {
        host.tick(Instant::now());
        published.extend(host.drain());
        std::thread::sleep(POLL);
    }

    assert!(
        host.has_produced_level(),
        "a running ALSA card must be recorded as DELIVERING, or the engine demotes it \
         as untriggered and loops on it forever; published {published:?}"
    );
    assert!(
        host.is_metering(),
        "the lease must still be metering, not parked, got {:?}",
        host.state()
    );
    assert!(
        published
            .iter()
            .any(|o| matches!(o, MeterObservation::Level { .. })),
        "a delivered reading must reach the wire as a Level observation, got {published:?}"
    );
}
