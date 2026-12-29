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
//! The kernel-set edge starts reconciliation. If the provider omits a card because
//! its inspection open returns `-EBUSY`, the procfs record supplies the same stable
//! identity and a directly-openable `hw:N,D` path immediately. Removal is still
//! decided by the kernel set alone and never by the probe result, so a card in use
//! can never be evicted for being in use.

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
#[cfg(test)]
fn capture_card_ids(cards: &str, pcm: &str) -> BTreeSet<String> {
    capture_cards(cards, pcm).into_keys().collect()
}

#[derive(Debug, Clone)]
struct KernelCaptureCard {
    number: u32,
    device: u32,
    id: String,
    display_name: String,
}

fn capture_cards(cards: &str, pcm: &str) -> BTreeMap<String, KernelCaptureCard> {
    let capture: BTreeMap<u32, u32> = pcm.lines().filter_map(pcm_capture_device).fold(
        BTreeMap::new(),
        |mut devices, (card, device)| {
            devices.entry(card).or_insert(device);
            devices
        },
    );
    let lines: Vec<&str> = cards.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let (number, id) = card_entry(line)?;
            let device = *capture.get(&number)?;
            let display_name = lines
                .get(index + 1)
                .map(|line| line.trim())
                .filter(|line| !line.is_empty() && card_entry(line).is_none())
                .unwrap_or(&id)
                .to_string();
            Some((
                id.clone(),
                KernelCaptureCard {
                    number,
                    device,
                    id,
                    display_name,
                },
            ))
        })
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

/// Resolve a physical ALSA selection against the kernel card table.
///
/// Exact stable ids outrank numeric compatibility aliases.
#[must_use]
pub fn kernel_alsa_card_id(selection: &str, cards: &str) -> Option<String> {
    let spec = super::alsa_pcm::AlsaPcmSpec::classify(selection);
    let alias = spec.card_id()?;
    cards
        .lines()
        .filter_map(card_entry)
        .find(|(_, id)| id == alias)
        .or_else(|| {
            let index = alias.parse::<u32>().ok()?;
            cards
                .lines()
                .filter_map(card_entry)
                .find(|(number, _)| *number == index)
        })
        .map(|(_, id)| id)
}

pub(super) fn alsa_card_id_from_index(index: &str) -> Option<String> {
    let number = index.parse::<u32>().ok()?;
    let cards = std::fs::read_to_string(ALSA_CARDS_PROC).ok()?;
    cards.lines().find_map(|line| {
        let (candidate, id) = card_entry(line)?;
        (candidate == number).then_some(id)
    })
}

/// `"05-00: USB Audio : USB Audio : capture 1"` → `Some(5)`.
///
/// The id and name fields are colon-delimited too, so "contains a field starting
/// with `capture`" is not enough — a card literally named `capture monitor` would
/// qualify. The stream-count fields are the only ones whose remainder is an
/// integer, and that is what is matched.
fn pcm_capture_device(line: &str) -> Option<(u32, u32)> {
    let (card, rest) = line.trim_start().split_once('-')?;
    let (device, fields) = rest.split_once(':')?;
    let card: u32 = card.parse().ok()?;
    let device: u32 = device.parse().ok()?;
    fields
        .split(':')
        .filter_map(|field| field.trim().strip_prefix("capture "))
        .any(|count| count.trim().parse::<u32>().is_ok())
        .then_some((card, device))
}

/// Read the live kernel tables. `None` means "ALSA procfs is unreadable here"
/// (a non-Linux host, or a container without `/proc/asound`) — the caller must
/// then leave the registry completely alone rather than infer an empty set,
/// which would evict every audio device.
fn read_capture_cards() -> Option<BTreeMap<String, KernelCaptureCard>> {
    let cards = std::fs::read_to_string(ALSA_CARDS_PROC).ok()?;
    let pcm = std::fs::read_to_string(ALSA_PCM_PROC).ok()?;
    Some(capture_cards(&cards, &pcm))
}

fn known_cards(registry: &DeviceRegistry) -> BTreeMap<String, String> {
    registry
        .list()
        .into_iter()
        .filter(|device| device.kind == DeviceKind::Audio)
        .filter_map(|device| Some((device.alsa_card_id.clone()?, device.id.clone())))
        .collect()
}

/// Only apply owned values here. Native enumeration must not hold the registry.
fn reconcile_alsa_cards(
    registry: &mut DeviceRegistry,
    cards: &BTreeMap<String, KernelCaptureCard>,
    devices: Vec<DiscoveredDevice>,
    now: Instant,
) {
    let known = known_cards(registry);

    // Removal is the kernel's call alone: a card the probe could not open is
    // busy, not gone.
    for (card, id) in &known {
        if !cards.contains_key(card) {
            registry.observe_removed(id, now);
        }
    }

    let mut unresolved: BTreeSet<String> = cards
        .keys()
        .filter(|card| !known.contains_key(*card))
        .cloned()
        .collect();
    if unresolved.is_empty() {
        return;
    }
    for device in devices {
        if device.kind != DeviceKind::Audio {
            continue;
        }
        let new_card = device
            .alsa_card_id
            .as_ref()
            .filter(|card| unresolved.contains(*card))
            .cloned();
        let Some(new_card) = new_card else {
            continue;
        };
        unresolved.remove(&new_card);
        registry.observe_added(device, now);
    }

    for card in unresolved {
        let Some(card) = cards.get(&card) else {
            continue;
        };
        let path = format!("hw:{},{}", card.number, card.device);
        let device = DiscoveredDevice::audio(&card.display_name, &path)
            .with_id(&card.display_name)
            .with_alsa_card_id(&card.id);
        registry.observe_added(device, now);
    }
}

/// Edge-triggered watcher over the kernel's capture-card set.
pub(super) struct AlsaHotplug {
    last: Option<BTreeSet<String>>,
    next_scan: Option<Instant>,
    settles_at: Option<Instant>,
}

impl AlsaHotplug {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            last: None,
            next_scan: None,
            settles_at: None,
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

    fn record_reconciliation(&mut self, now: Instant, debounce: Duration) {
        self.settles_at = Some(now + debounce);
    }

    fn is_settled(&self, now: Instant) -> bool {
        self.settles_at.is_some_and(|settles_at| now >= settles_at)
    }
}

#[cfg(feature = "gst")]
mod gst_probe {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Instant;

    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::prelude::*;

    use super::super::device::{DeviceKind, DiscoveredDevice};
    use super::super::monitor::{convert_guarded, lock_recover, to_discovered, MonitorConfig};
    use super::super::registry::DeviceRegistry;
    use super::{
        known_cards, read_capture_cards, reconcile_alsa_cards, AlsaHotplug, KernelCaptureCard,
    };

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
        ) -> bool {
            if !config.uses_alsa_hotplug() {
                return true;
            }
            let Some(cards) = read_capture_cards() else {
                return true;
            };
            let cards: BTreeMap<_, _> = cards
                .into_iter()
                .filter(|(card, _)| !config.is_excluded_audio(std::slice::from_ref(card)))
                .collect();
            let card_ids = cards.keys().cloned().collect();
            if self.changed(card_ids, now).is_some() {
                self.reconcile(registry, &cards, || probe_alsa_audio(config), now);
            }
            self.is_settled(now)
        }

        pub(super) fn reconcile(
            &mut self,
            registry: &Mutex<DeviceRegistry>,
            cards: &BTreeMap<String, KernelCaptureCard>,
            probe: impl FnOnce() -> Vec<DiscoveredDevice>,
            now: Instant,
        ) {
            let mut guard = lock_recover(registry);
            let known = known_cards(&guard);
            let devices = if cards.keys().any(|card| !known.contains_key(card)) {
                let generation = guard.audio_generation();
                drop(guard);
                // Stay on the monitor worker so its release receipt covers the probe.
                let devices = probe();
                guard = lock_recover(registry);
                if guard.audio_generation() != generation {
                    return;
                }
                devices
            } else {
                Vec::new()
            };
            reconcile_alsa_cards(&mut guard, cards, devices, now);
            self.record_reconciliation(now, guard.debounce());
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
        use cerastream_testkit::skip;

        /// Locks the bug that made the first cut of this module a no-op on real
        /// hardware: the rescan reused the factory's cached provider, which the
        /// device monitor had already started, so every "fresh" probe replayed the
        /// list captured at startup and no hotplugged card was ever seen.
        #[test]
        fn the_rescan_provider_is_not_the_factorys_started_singleton() {
            gst::init().expect("gst init");
            let Some(singleton) =
                gst::DeviceProviderFactory::find(ALSA_PROVIDER).and_then(|factory| factory.get())
            else {
                skip!("rescan provider: '{ALSA_PROVIDER}' unavailable");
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
    use std::sync::{mpsc, Arc, Mutex};

    use super::super::event::{CollectingSink, NullSink};
    use super::super::monitor::MonitorConfig;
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

    fn kernel_cards(ids: &[&str]) -> BTreeMap<String, KernelCaptureCard> {
        ids.iter()
            .enumerate()
            .map(|(number, id)| {
                (
                    (*id).to_string(),
                    KernelCaptureCard {
                        number: u32::try_from(number).expect("fixture card number"),
                        device: 0,
                        id: (*id).to_string(),
                        display_name: (*id).to_string(),
                    },
                )
            })
            .collect()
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

        let registry = Mutex::new(registry);
        AlsaHotplug::new().reconcile(
            &registry,
            &kernel_cards(&["usbaudio", "MINI"]),
            || vec![card("usbaudio"), card("MINI")],
            now,
        );
        let mut registry = registry.into_inner().unwrap();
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

        reconcile_alsa_cards(&mut registry, &kernel_cards(&["usbaudio"]), Vec::new(), now);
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
            &kernel_cards(&["usbaudio", "MINI"]),
            vec![card("MINI")],
            now,
        );
        registry.flush(now);

        assert_eq!(
            committed_cards(&registry),
            vec!["MINI".to_string(), "usbaudio".to_string()],
            "the in-use card is kept; only the kernel may retire a card"
        );
    }

    #[test]
    fn a_kernel_present_card_omitted_by_the_provider_is_materialized_immediately() {
        let now = Instant::now();
        let mut registry = registry();
        let cards = capture_cards(
            " 3 [Microphone     ]: USB-Audio - Yeti Stereo Microphone\n\
                              Blue Microphones Yeti Stereo Microphone at usb-0000:00:14.0-10.1, full speed\n",
            "03-00: USB Audio : USB Audio : playback 1 : capture 1\n",
        );

        reconcile_alsa_cards(&mut registry, &cards, Vec::new(), now);
        registry.flush(now);

        let devices = registry.list();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0].id,
            "Blue Microphones Yeti Stereo Microphone at usb-0000:00:14.0-10.1, full speed"
        );
        assert_eq!(devices[0].alsa_card_id.as_deref(), Some("Microphone"));
        assert_eq!(devices[0].path.as_deref(), Some("hw:3,0"));
    }

    /// A card the kernel lists but the probe declines to normalize — an excluded
    /// onboard codec, say — must not be forced into the registry.
    #[test]
    fn a_card_the_probe_declines_is_not_added() {
        let now = Instant::now();
        let mut registry = registry();

        let config = MonitorConfig::default();
        let accepted: BTreeMap<_, _> = kernel_cards(&["rockchipes8316"])
            .into_iter()
            .filter(|(id, _)| !config.is_excluded_audio(std::slice::from_ref(id)))
            .collect();
        reconcile_alsa_cards(&mut registry, &accepted, Vec::new(), now);
        registry.flush(now);

        assert!(committed_cards(&registry).is_empty());
    }

    #[test]
    fn an_unchanged_card_set_is_never_probed() {
        let now = Instant::now();
        let mut registry = registry();
        commit(&mut registry, &[card("usbaudio")], now);

        let registry = Mutex::new(registry);
        AlsaHotplug::new().reconcile(
            &registry,
            &kernel_cards(&["usbaudio"]),
            || panic!("a card set that matches the registry must not trigger a probe"),
            now,
        );

        let registry = registry.into_inner().unwrap();
        assert_eq!(committed_cards(&registry), vec!["usbaudio".to_string()]);
    }

    #[test]
    fn parked_probe_leaves_registry_readable_and_cannot_reseed_retired_audio() {
        let now = Instant::now();
        let sink = Arc::new(CollectingSink::default());
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, sink.clone());
        commit(&mut registry, &[card("old")], now);
        let registry = Arc::new(Mutex::new(registry));
        let worker_registry = Arc::clone(&registry);
        let (entered, parked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut watch = AlsaHotplug::new();
            watch.reconcile(
                &worker_registry,
                &kernel_cards(&["late", "fallback"]),
                || {
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    vec![card("late")]
                },
                now,
            );
            assert!(!watch.is_settled(now));
        });

        parked.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let guard = registry
                .try_lock()
                .expect("provider blocked registry readers");
            assert_eq!(committed_cards(&guard), ["old"]);
            assert_eq!(guard.pipewire_target("hw:CARD=old"), None);
        }
        DeviceRegistry::clear_shared_audio(&registry);
        commit(&mut registry.lock().unwrap(), &[card("replacement")], now);
        release.send(()).unwrap();
        worker.join().unwrap();

        let mut guard = registry.lock().unwrap();
        assert_eq!(guard.flush(now), 0);
        assert_eq!(committed_cards(&guard), ["replacement"]);
        assert_eq!(
            sink.tags(),
            ["device-added", "device-removed", "device-added"]
        );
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

    #[test]
    fn a_reconciled_kernel_card_set_settles_without_retry() {
        let mut watch = AlsaHotplug::new();
        let now = Instant::now();
        let debounce = Duration::from_millis(100);
        let kernel_cards = cards(&["Yeti", "usbaudio"]);

        assert_eq!(
            watch.changed(kernel_cards.clone(), now),
            Some(kernel_cards.clone())
        );
        watch.record_reconciliation(now, debounce);
        let before_deadline = (now + debounce)
            .checked_sub(Duration::from_nanos(1))
            .expect("a positive debounce exceeds one nanosecond");
        assert!(!watch.is_settled(before_deadline));
        assert!(watch.is_settled(now + debounce));

        let next_scan = now + SCAN_INTERVAL;
        assert_eq!(
            watch.changed(kernel_cards, next_scan),
            None,
            "the kernel fallback resolves the card on the first scan, so no retry is needed"
        );
    }
}
