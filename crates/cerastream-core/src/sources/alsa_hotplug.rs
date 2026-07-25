//! ALSA capture-card hotplug — the re-scan GStreamer's `alsadeviceprovider`
//! cannot do for itself.
//!
//! [`monitor`](super::monitor) seeds the registry once from
//! `GstDeviceMonitor::devices()` and thereafter reacts only to `DeviceAdded` /
//! `DeviceRemoved` bus messages. That is sufficient for **video**:
//! `v4l2deviceprovider` runs a `GUdevClient` and posts those messages on every
//! hotplug. It is NOT sufficient for **audio**: gst-plugins-base's
//! `alsadeviceprovider` implements only the `probe` vfunc — it installs no
//! `start`/`stop`, watches nothing, and therefore posts *no bus message, ever*.
//!
//! The consequence measured on the RK3588 device image (no PulseAudio, no
//! PipeWire — `alsadeviceprovider` is the only `Audio/Source` provider): an ALSA
//! capture card that appears **after** the engine process starts is invisible for
//! the entire lifetime of that process. It is absent from `list-devices` and, in
//! turn, absent from the idle audio meter's candidate list — so an operator who
//! selects it in the audio-source picker gets a preference that silently cannot
//! bind, while the meter keeps reporting a different card's levels.
//!
//! The fix keeps the kernel as the authority on card PRESENCE and GStreamer as
//! the authority on card DESCRIPTION:
//!
//!   * `/proc/asound/cards` + `/proc/asound/pcm` give the set of card ids that
//!     currently own at least one capture PCM. Reading two small procfs tables is
//!     far cheaper than a probe, so it can run on a timer.
//!   * Only when that set **changes** is a fresh `alsadeviceprovider` probe run,
//!     and its devices go through the very same [`to_discovered`] normalization
//!     (exclusion list, `alsa_card_id`, naming, caps) the seed path uses.
//!
//! Being edge-triggered on the kernel set — rather than level-triggered on "the
//! registry is missing a card" — is load-bearing twice over. It bounds probing to
//! one pass per real hotplug, and it makes the reconcile safe against the probe's
//! own failure mode: `alsadeviceprovider` builds each device by `snd_pcm_open`ing
//! it, which returns `-EBUSY` for a card the meter or the program pipeline
//! already holds. A busy card is therefore MISSING from a probe while being
//! perfectly healthy. Removal is decided by the kernel set alone and never by the
//! probe result, so a card in use can never be evicted for being in use.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::device::{DeviceKind, DiscoveredDevice};
use super::registry::DeviceRegistry;

/// Kernel tables consulted for card presence.
const ALSA_CARDS_PROC: &str = "/proc/asound/cards";
const ALSA_PCM_PROC: &str = "/proc/asound/pcm";

/// How often the (cheap) procfs card scan runs. Well inside the registry's 2 s
/// hotplug-detection budget while costing ~1/10th of the monitor's bus cadence.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// The card ids that currently own at least one **capture** PCM.
///
/// `cards` is `/proc/asound/cards`, `pcm` is `/proc/asound/pcm`. The bracketed
/// token in the card table is the ALSA card id — the exact value
/// `alsadeviceprovider` publishes as `alsa.id` and the monitor stores as
/// [`DiscoveredDevice::alsa_card_id`], which is what makes the two sets
/// comparable.
#[must_use]
pub(super) fn capture_card_ids(cards: &str, pcm: &str) -> BTreeSet<String> {
    let capture: BTreeSet<u32> = pcm.lines().filter_map(pcm_capture_card).collect();
    cards
        .lines()
        .filter_map(card_entry)
        .filter(|(number, _)| capture.contains(number))
        .map(|(_, id)| id)
        .collect()
}

/// `" 5 [usbaudio       ]: USB-Audio - RØDE HDMI to USB-C"` → `(5, "usbaudio")`.
fn card_entry(line: &str) -> Option<(u32, String)> {
    let (number, rest) = line.trim_start().split_once(' ')?;
    let number: u32 = number.parse().ok()?;
    let open = rest.find('[')?;
    let close = rest.find(']')?;
    let id = rest.get(open + 1..close)?.trim();
    (!id.is_empty()).then(|| (number, id.to_string()))
}

/// `"05-00: USB Audio : USB Audio : capture 1"` → `Some(5)`.
///
/// The id and name fields are colon-delimited too, so "contains a field starting
/// with `capture`" is not enough — a card literally named `capture monitor` would
/// qualify. The stream-count fields are the only ones whose remainder is an
/// integer, and that is what is matched.
fn pcm_capture_card(line: &str) -> Option<u32> {
    let (number, rest) = line.trim_start().split_once('-')?;
    let number: u32 = number.parse().ok()?;
    rest.split(':')
        .filter_map(|field| field.trim().strip_prefix("capture "))
        .any(|count| count.trim().parse::<u32>().is_ok())
        .then_some(number)
}

/// Read the live kernel tables. `None` means "ALSA procfs is unreadable here"
/// (a non-Linux host, or a container without `/proc/asound`) — the caller must
/// then leave the registry completely alone rather than infer an empty set,
/// which would evict every audio device.
fn read_capture_card_ids() -> Option<BTreeSet<String>> {
    let cards = std::fs::read_to_string(ALSA_CARDS_PROC).ok()?;
    let pcm = std::fs::read_to_string(ALSA_PCM_PROC).ok()?;
    Some(capture_card_ids(&cards, &pcm))
}

/// Bring the registry's ALSA audio devices in line with `cards`, the kernel's
/// current capture-card set.
///
/// `probe` is a FRESH `alsadeviceprovider` enumeration and is invoked **only**
/// when `cards` names a card the registry has not committed — never merely to
/// refresh one already known.
pub(super) fn reconcile_alsa_cards(
    registry: &mut DeviceRegistry,
    cards: &BTreeSet<String>,
    probe: impl FnOnce() -> Vec<DiscoveredDevice>,
    now: Instant,
) {
    let known: BTreeMap<String, String> = registry
        .list()
        .into_iter()
        .filter(|device| device.kind == DeviceKind::Audio)
        .filter_map(|device| Some((device.alsa_card_id.clone()?, device.id.clone())))
        .collect();

    // Removal is the kernel's call alone: a card the probe could not open is
    // busy, not gone.
    for (card, id) in &known {
        if !cards.contains(card) {
            registry.observe_removed(id, now);
        }
    }

    if cards.iter().all(|card| known.contains_key(card)) {
        return;
    }
    for device in probe() {
        let is_new = device
            .alsa_card_id
            .as_ref()
            .is_some_and(|card| cards.contains(card) && !known.contains_key(card));
        if device.kind == DeviceKind::Audio && is_new {
            registry.observe_added(device, now);
        }
    }
}

/// Edge-triggered watcher over the kernel's capture-card set.
pub(super) struct AlsaHotplug {
    last: Option<BTreeSet<String>>,
    next_scan: Option<Instant>,
}

impl AlsaHotplug {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            last: None,
            next_scan: None,
        }
    }

    /// The card set when it is due to be scanned AND differs from the previous
    /// scan; `None` otherwise. The first call always reports, so a card that
    /// appeared between the monitor's seed and the first poll is not missed.
    fn changed(&mut self, cards: BTreeSet<String>, now: Instant) -> Option<BTreeSet<String>> {
        if self.next_scan.is_some_and(|due| now < due) {
            return None;
        }
        self.next_scan = Some(now + SCAN_INTERVAL);
        if self.last.as_ref() == Some(&cards) {
            return None;
        }
        self.last = Some(cards.clone());
        Some(cards)
    }
}

#[cfg(feature = "gst")]
mod gst_probe {
    use std::sync::Mutex;
    use std::time::Instant;

    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::prelude::*;

    use super::super::device::{DeviceKind, DiscoveredDevice};
    use super::super::monitor::{convert_guarded, lock_recover, to_discovered, MonitorConfig};
    use super::super::registry::DeviceRegistry;
    use super::{read_capture_card_ids, reconcile_alsa_cards, AlsaHotplug};

    /// GStreamer's ALSA provider factory name.
    const ALSA_PROVIDER: &str = "alsadeviceprovider";

    impl AlsaHotplug {
        /// One scan tick: reconcile the registry when the kernel's capture-card
        /// set has changed since the last one.
        pub(in super::super) fn poll(
            &mut self,
            registry: &Mutex<DeviceRegistry>,
            config: &MonitorConfig,
            now: Instant,
        ) {
            if !config.audio {
                return;
            }
            let Some(cards) = read_capture_card_ids() else {
                return;
            };
            let cards = cards
                .into_iter()
                .filter(|card| !config.is_excluded_audio(std::slice::from_ref(card)))
                .collect();
            let Some(cards) = self.changed(cards, now) else {
                return;
            };
            let mut guard = lock_recover(registry);
            reconcile_alsa_cards(&mut guard, &cards, || probe_alsa_audio(config), now);
        }
    }

    /// An ALSA provider instance that will actually re-probe.
    ///
    /// `gst_device_provider_factory_get()` caches ONE provider per factory and
    /// hands every caller a ref to it — and the running `GstDeviceMonitor` has
    /// already started that instance. `gst_device_provider_get_devices()`
    /// short-circuits on a started provider to the device list captured when it
    /// started, so asking the factory would return exactly the stale answer this
    /// module exists to correct. Instantiating the factory's `GType` directly
    /// sidesteps the cache; an unstarted provider runs its `probe` vfunc on every
    /// `devices()` call.
    fn fresh_alsa_provider() -> Option<gst::DeviceProvider> {
        let factory = gst::DeviceProviderFactory::find(ALSA_PROVIDER)?
            .load()
            .ok()?;
        glib::Object::with_type(factory.device_provider_type())
            .downcast::<gst::DeviceProvider>()
            .ok()
    }

    fn probe_alsa_audio(config: &MonitorConfig) -> Vec<DiscoveredDevice> {
        let Some(provider) = fresh_alsa_provider() else {
            return Vec::new();
        };
        provider
            .devices()
            .iter()
            .filter_map(|device| convert_guarded("alsa_probe", || to_discovered(device, config)))
            .filter(|device| device.kind == DeviceKind::Audio)
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Locks the bug that made the first cut of this module a no-op on real
        /// hardware: the rescan reused the factory's cached provider, which the
        /// device monitor had already started, so every "fresh" probe replayed the
        /// list captured at startup and no hotplugged card was ever seen.
        #[test]
        fn the_rescan_provider_is_not_the_factorys_started_singleton() {
            gst::init().expect("gst init");
            let Some(factory) = gst::DeviceProviderFactory::find(ALSA_PROVIDER) else {
                return;
            };
            let Some(singleton) = factory.get() else {
                return;
            };
            let started = singleton.start().is_ok();

            let fresh = fresh_alsa_provider().expect("a provider instance off the factory GType");
            assert_ne!(
                fresh, singleton,
                "the rescan must own its own provider, never the started singleton"
            );

            // Proof it re-probes rather than replaying a cache: two calls hand back
            // two distinct sets of `GstDevice` objects.
            let first = fresh.devices();
            let second = fresh.devices();
            assert_eq!(first.len(), second.len());
            for (a, b) in first.iter().zip(second.iter()) {
                assert_ne!(a, b, "each devices() call must run the probe vfunc again");
            }

            if started {
                singleton.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::event::NullSink;
    use super::*;

    /// `/proc/asound/cards` exactly as the RK3588 device image prints it, with a
    /// DJI Mic Mini attached in its USB-Audio personality (card 6).
    const BOARD_CARDS: &str = "\
 0 [rockchiphdmi0  ]: rockchip-hdmi0 - rockchip-hdmi0
                      rockchip-hdmi0
 3 [rockchiphdmiin ]: rockchip_hdmiin - rockchip,hdmiin
                      rockchip,hdmiin
 4 [rockchipes8316 ]: rockchip-es8316 - rockchip-es8316
                      rockchip-es8316
 5 [usbaudio       ]: USB-Audio - RØDE HDMI to USB-C
                      RØDE RØDE HDMI to USB-C at usb-xhci-hcd.17.auto-1, super speed
 6 [MINI           ]: USB-Audio - DJI MIC MINI
                      DJI Technology Co., Ltd. DJI MIC MINI at usb-fc8c0000.usb-1, full speed
";

    const BOARD_PCM: &str = "\
00-00: rockchip-hdmi0 i2s-hifi-0 : rockchip-hdmi0 i2s-hifi-0 : playback 1
03-00: rockchip,hdmiin i2s-hifi-0 : 
04-00: dailink-multicodecs ES8316 HiFi-0 : dailink-multicodecs ES8316 HiFi-0 : playback 1 : capture 1
05-00: USB Audio : USB Audio : capture 1
06-00: USB Audio : USB Audio : capture 1
";

    fn registry() -> DeviceRegistry {
        DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink))
    }

    fn card(id: &str) -> DiscoveredDevice {
        DiscoveredDevice::audio(id, &format!("hw:CARD={id}")).with_alsa_card_id(id)
    }

    fn commit(registry: &mut DeviceRegistry, devices: &[DiscoveredDevice], now: Instant) {
        for device in devices {
            registry.observe_added(device.clone(), now);
        }
        registry.flush(now);
    }

    fn cards(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    fn committed_cards(registry: &DeviceRegistry) -> Vec<String> {
        registry
            .list()
            .into_iter()
            .filter_map(|device| device.alsa_card_id.clone())
            .collect()
    }

    #[test]
    fn only_cards_owning_a_capture_pcm_are_reported() {
        let found = capture_card_ids(BOARD_CARDS, BOARD_PCM);

        assert_eq!(
            found,
            cards(&["MINI", "rockchipes8316", "usbaudio"]),
            "playback-only (hdmi0) and PCM-less (hdmiin) cards are not capture cards"
        );
    }

    /// A card whose *name* contains the word must not pass for a capture PCM —
    /// the count is its own colon-delimited field.
    #[test]
    fn a_card_named_capture_is_not_mistaken_for_one() {
        let table = " 7 [capture        ]: USB-Audio - capture thing\n";
        let pcm = "07-00: capture monitor : capture monitor : playback 1\n";

        assert!(capture_card_ids(table, pcm).is_empty());
    }

    /// THE REGRESSION. `alsadeviceprovider` posts no bus message when a card
    /// appears, so a card plugged in after the engine started was invisible until
    /// the process was restarted — the DJI Mic Mini's USB-Audio personality
    /// enumerating 28 s after `cerastream.service` came up is exactly this.
    #[test]
    fn a_card_that_appears_after_startup_is_discovered() {
        let now = Instant::now();
        let mut registry = registry();
        commit(&mut registry, &[card("usbaudio")], now);

        reconcile_alsa_cards(
            &mut registry,
            &cards(&["usbaudio", "MINI"]),
            || vec![card("usbaudio"), card("MINI")],
            now,
        );
        registry.flush(now);

        assert_eq!(
            committed_cards(&registry),
            vec!["MINI".to_string(), "usbaudio".to_string()],
            "the newly attached card joins the one that was already there"
        );
    }

    /// The other half the missing bus messages cost us: an unplugged card was
    /// never withdrawn either.
    #[test]
    fn a_card_that_disappears_is_removed() {
        let now = Instant::now();
        let mut registry = registry();
        commit(&mut registry, &[card("usbaudio"), card("MINI")], now);

        reconcile_alsa_cards(&mut registry, &cards(&["usbaudio"]), Vec::new, now);
        registry.flush(now);

        assert_eq!(committed_cards(&registry), vec!["usbaudio".to_string()]);
    }

    /// The safety property that lets this run against a live meter: the provider
    /// builds every device by `snd_pcm_open`ing it, so the card the meter is
    /// holding comes back `-EBUSY` and is simply ABSENT from the probe. Presence
    /// is the kernel's verdict, never the probe's, so that card must survive.
    #[test]
    fn a_busy_card_absent_from_the_probe_is_never_removed() {
        let now = Instant::now();
        let mut registry = registry();
        commit(&mut registry, &[card("usbaudio")], now);

        // The kernel still lists usbaudio; the probe cannot open it and returns
        // only the newcomer.
        reconcile_alsa_cards(
            &mut registry,
            &cards(&["usbaudio", "MINI"]),
            || vec![card("MINI")],
            now,
        );
        registry.flush(now);

        assert_eq!(
            committed_cards(&registry),
            vec!["MINI".to_string(), "usbaudio".to_string()],
            "the in-use card is kept; only the kernel may retire a card"
        );
    }

    /// A card the kernel lists but the probe declines to normalize — an excluded
    /// onboard codec, say — must not be forced into the registry.
    #[test]
    fn a_card_the_probe_declines_is_not_added() {
        let now = Instant::now();
        let mut registry = registry();

        reconcile_alsa_cards(&mut registry, &cards(&["rockchipes8316"]), Vec::new, now);
        registry.flush(now);

        assert!(committed_cards(&registry).is_empty());
    }

    #[test]
    fn an_unchanged_card_set_is_never_probed() {
        let now = Instant::now();
        let mut registry = registry();
        commit(&mut registry, &[card("usbaudio")], now);

        reconcile_alsa_cards(
            &mut registry,
            &cards(&["usbaudio"]),
            || panic!("a card set that matches the registry must not trigger a probe"),
            now,
        );

        assert_eq!(committed_cards(&registry), vec!["usbaudio".to_string()]);
    }

    #[test]
    fn the_first_scan_always_reports_then_only_changes_do() {
        let mut watch = AlsaHotplug::new();
        let now = Instant::now();

        assert_eq!(
            watch.changed(cards(&["usbaudio"]), now),
            Some(cards(&["usbaudio"])),
            "the first scan reports, closing the seed-to-first-poll race"
        );

        let due = now + SCAN_INTERVAL;
        assert_eq!(
            watch.changed(cards(&["usbaudio"]), due),
            None,
            "an unchanged set reports nothing"
        );
        assert_eq!(
            watch.changed(cards(&["usbaudio", "MINI"]), due + SCAN_INTERVAL),
            Some(cards(&["usbaudio", "MINI"]))
        );
    }

    #[test]
    fn scans_are_rate_limited_to_the_scan_interval() {
        let mut watch = AlsaHotplug::new();
        let now = Instant::now();
        assert!(watch.changed(cards(&["usbaudio"]), now).is_some());

        assert_eq!(
            watch.changed(cards(&["usbaudio", "MINI"]), now + SCAN_INTERVAL / 2),
            None,
            "a change inside the interval waits for the next due scan"
        );
        assert_eq!(
            watch.changed(cards(&["usbaudio", "MINI"]), now + SCAN_INTERVAL),
            Some(cards(&["usbaudio", "MINI"]))
        );
    }
}
