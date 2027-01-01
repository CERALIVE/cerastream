//! Devices this engine currently holds open through libuvc, whose v4l2 node is
//! therefore legitimately absent from the hotplug registry.
//!
//! `libuvch264src` does not read `/dev/videoN` — it drives the USB device through
//! libuvc, which detaches the kernel `uvcvideo` driver for the whole session (see
//! `docs/agents/uvc-device-selection-libuvch264src-index-2026-07-27.md` "UVC DEVICE SELECTION"). The node consequently DISAPPEARS the
//! moment the leg opens the camera, and `GstDeviceMonitor` reports that as a
//! device removal — indistinguishable, to the registry, from an unplug.
//!
//! That is a self-inflicted absence, and reading it as a disconnect cost the
//! operator the source twice over: `capture_rebind_tick` tore the leg down as
//! "device vanished mid-stream" seconds after `start` (so the stream failed over
//! to another input), and `list-devices` dropped the camera entirely (so CeraUI
//! showed it as `Lost` / "Device disconnected" while it was in fact streaming).
//!
//! The correct authority for a libuvc-driven leg is the ELEMENT, not the v4l2
//! registry: only the element holds the device, so only its bus error can report
//! a real disconnect — and that path already exists
//! (`capture_rebind::bus_error`). This module is the seam that keeps the registry
//! from overruling it.
//!
//! Scope is deliberately narrow: the suppression lasts exactly as long as the leg
//! does. It is keyed on the leg's own resolved [`InputKind`], never on a vendor,
//! product or model, and a device with NO live leg is reported lost exactly as
//! before — so a genuine unplug of the same camera while it is idle still
//! surfaces immediately.

use std::collections::BTreeSet;
use std::time::Instant;

use cerastream_core::graph::GraphSpec;
use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_core::sources::{
    attachment_stands, carry_mode_ladders, carry_physical_identity, same_physical_group,
    stable_identity, uvc_device_selector, DiscoveredDevice, InputKind, UVC_SOURCE_FACTORY,
};
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::events::SuspensionKind;
use cerastream_ipc::messages::{ListDevicesResult, StartParams};
use gstreamer::prelude::*;

use super::build::{finish_standby_start, initial_selection};
use super::capture::{capture_intent_for_device, resolve_input_kind_in_mode, CaptureLegBuild};
use super::capture_rebind::{none_reached_playing, CameraEdits, CaptureRebindCtx};
use super::capture_resilience::recovery_lanes::should_reset_on_added;
use super::capture_resilience::StartOrigin;
use super::composition::composition_capture_unavailable;
use super::devices::{capture_video_devices, map_devices_except};
use super::intent::Suspension;
use super::kept_link::{KeptLink, KnownUplink};
use super::mic_routes::CameraKeys;
use super::small_backup::RunningGeometry;
use super::stream_cameras::{Picks, Place, StreamCameras};
use super::{Engine, Inner, Leg, Session};

mod apart;
mod closed;
mod rebuild;
mod twins;
pub(super) use apart::{beside, keep_name};
use apart::{name_apart, name_of};
pub(super) use closed::{beside_closed, listed_as, Closed, SharedClosed};
pub(super) use twins::Returns;

/// Whether a capture leg of this kind drives its device through libuvc, and so
/// releases the v4l2 node for the leg's whole lifetime.
///
/// Every other capture family (`HdmiV4l2`, `Mjpeg`, `Camlink`) opens
/// `/dev/videoN` directly and keeps the node alive, so its absence IS a real
/// disconnect for them.
pub(crate) fn releases_v4l2_node(kind: &InputKind) -> bool {
    matches!(kind, InputKind::UvcH264 { .. } | InputKind::UvcH265 { .. })
}

/// Whether the USB unit discovery verified for `device` no longer stands at its
/// port, or is not the model the record names. A libuvc leg opens that unit's
/// exact address (`sources::uvc_selector`), so once it moved the address names
/// nothing there, or another unit.
pub(crate) fn attachment_moved(device: &DiscoveredDevice) -> bool {
    device.usb_attachment.is_some()
        && !attachment_stands(&super::capture::resolve::sysfs_root(), device)
}

/// `source-changed` for a libuvc leg whose verified USB attachment moved: its
/// exact route is refused rather than opened, and the camera rejoins once
/// discovery lists it again.
pub(crate) fn moved_route(spec: &GraphSpec, device: &DiscoveredDevice) -> Option<CaptureCause> {
    let libuvc = spec
        .elements
        .iter()
        .any(|element| element.factory == UVC_SOURCE_FACTORY);
    (libuvc && attachment_moved(device)).then_some(CaptureCause::SourceChanged)
}

/// [`moved_route`] for a leg already built from its spec, checked just before its
/// camera opens: the probe's own checks ran before the leg existed.
pub(crate) fn moved_leg(
    elements: &[gstreamer::Element],
    device: &DiscoveredDevice,
) -> Option<CaptureCause> {
    let libuvc = elements.iter().any(|element| {
        element
            .factory()
            .is_some_and(|factory| factory.name() == UVC_SOURCE_FACTORY)
    });
    (libuvc && attachment_moved(device)).then_some(CaptureCause::SourceChanged)
}

/// A Start's refusal of `device` for `cause`; `why` says it in words.
pub(crate) fn camera_unavailable(device: &str, cause: CaptureCause, why: &str) -> EngineError {
    EngineError::CaptureUnavailable {
        message: format!("capture-source-unavailable: '{device}' {why}"),
        capture_causes: vec![CaptureCauseEntry {
            device: device.to_string(),
            cause,
        }],
    }
}

/// The [`InputKind`] one device resolves to under a build context — the same
/// resolution `capture_leg_spec` performs, factored out so this module can ask
/// what a leg will actually DRIVE the device with (v4l2 node vs libuvc) without
/// rebuilding its spec. Pure.
pub(crate) fn leg_input_kind(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Result<InputKind, EngineError> {
    let intent = capture_intent_for_device(build.intent, build.selected, device);
    resolve_input_kind_in_mode(
        intent,
        device,
        build.overrides,
        build.video,
        build.mode_for(device),
    )
}

/// The snapshot a leg for `device` should hold, when realizing it under `build`
/// means driving the device through libuvc.
///
/// Best-effort by design: a device whose [`InputKind`] cannot be resolved holds
/// nothing. Claiming to hold a device whose leg then fails to build would keep a
/// genuinely absent device listed for the rest of the session, which is the very
/// failure mode this module exists to avoid; the realize path surfaces that error
/// on its own.
pub(crate) fn held_for(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Option<Box<DiscoveredDevice>> {
    leg_input_kind(build, device)
        .ok()
        .filter(releases_v4l2_node)
        .map(|_| Box::new(device.clone()))
}

/// What a live rebuild carries over from the stream it replaces, for the change in
/// flight only.
#[derive(Default)]
pub(super) struct Rebuild {
    pub(super) trace: Option<super::launch_watch::diagnostics::Trace>,
    /// Last projection of a live rollback. Keep routes but open no inputs.
    pub(super) device_free: bool,
    pub(super) prior_passthrough: bool,
    pub(super) prior_size: Option<String>,
    /// Every graph the change tries starts with the same pre-change cameras.
    pub(super) cameras: StreamCameras,
    /// The camera that was on air then.
    pub(super) on_air: Option<String>,
    /// Capture constraints and program geometry before either replacement attempt.
    pub(super) ran_with: Option<RunningGeometry>,
    /// The graph being built stands in for the stream the operator asked for, whose pick stays.
    pub(super) stands_in: bool,
    /// It runs in the mode of the backup that the stream adapted to, not in the one that is set.
    pub(super) adapted: bool,
    /// It stands in for passthrough, which lost its camera.
    pub(super) suspends_passthrough: bool,
    pub(super) passthrough_return: Option<(UsbAttachment, Instant)>,
    /// The first camera of the suspended layout this stream stands in for. Only a rejoin
    /// opens it: that times its return and moves the layout to the number it returns under.
    pub(super) layout_primary: Option<String>,
    /// The cameras the replaced stream had open through libuvc, or had just closed. No leg
    /// holds them from its retirement until the next graph is live.
    pub(super) held: Vec<DiscoveredDevice>,
    /// The cameras the operator picks with this change, by number.
    pub(super) picked: Vec<String>,
    /// The operator's pick under the ID a mode switch followed it to.
    pub(super) followed: Option<String>,
    /// The change asks for another resolution.
    pub(super) resized: bool,
    /// It asks for nothing else.
    pub(super) size_only: bool,
    /// The change asks for another frame rate.
    pub(super) new_rate: bool,
    /// Actual route before a live output edit, never inferred from saved policy.
    pub(super) output_edit: Option<super::small_backup::OutputEdit>,
    /// Only this Apply's explicit format, never the absent camera's inherited preset.
    pub(super) cover_format: Option<&'static str>,
    pub(super) previous_cover_format: Option<&'static str>,
    /// The change is restoring its proven settings, which never refuse their camera.
    pub(super) restoring: bool,
    /// All rollback graphs, their handoffs and picture proof share one start budget.
    pub(super) rollback_until: Option<Instant>,
    /// That restore found the camera of its passthrough or picture-in-picture gone, and runs
    /// what the live loss of that camera falls back to.
    pub(super) stood_in: bool,
    /// The main camera of a layout, if that restore runs it alone. Its loss allows one more stand-in.
    pub(super) main_alone: Option<String>,
    /// That restore keeps the backup on air while camera recovery is pending.
    pub(super) backing_up: bool,
    /// During Apply on a fallback, the primary still owns the capture preset.
    pub(super) mode_owner: Option<String>,
    /// The stream's connection, between the graph that had it and the next one. `None` if
    /// every graph of this change connects anew.
    pub(super) link: Option<KeptLink>,
    /// Decides what a graph does without that connection.
    pub(super) uplink: KnownUplink,
}

/// Which camera each ID of a stream means. An ID is the number the camera had first, and
/// the kernel gives any free number to the camera plugged in next, the number of one open
/// through libuvc too: that one has no node. So a stream's camera can have the number that
/// is the ID of another one, and only its identity and its path tell.
impl StreamCameras {
    /// Discovery's `rows` under these IDs, and which of them fill a place. A camera on the
    /// path it was opened by keeps its ID, and so does one that returns on a number that is the
    /// ID of another camera, open or listed. It is opened by its path or its USB address, never by
    /// its ID.
    ///
    /// No other row gets the ID of a camera that is open on another path, or its unplug would
    /// not show. A camera the stream does not know is listed by its identity instead, or by its
    /// USB port if it reports none or one of the `known` cameras has it. A row on the port of
    /// that one is left out: it is discovery's old one. So is that camera itself, replugged so
    /// quickly that its dead leg is still `live`.
    fn apply(&self, rows: Vec<DiscoveredDevice>, live: bool) -> (Vec<DiscoveredDevice>, Returns) {
        let known = &self.known();
        let open = self.paths();
        // An open camera that was replugged is back by a rejoin. So is one that was passed through,
        // also once a change has closed it: only the stream that stands in for it has backups.
        let rejoins = live || self.passes_through();
        let waits = |id: &str| !(rejoins && self.place(id).is_some_and(Place::is_open));
        let opened = |id: &str| open.get(id).copied().flatten();
        let elsewhere = |row: &DiscoveredDevice| {
            opened(&row.id).is_some_and(|path| Some(path) != row.path.as_ref())
        };
        // The engine has not noticed yet that this one was replugged, and it has the number of another
        // open camera.
        let replugged = |row: &DiscoveredDevice, place: Option<&Place>| {
            let own = place.filter(|own| live && own.is_open() && own.id() != row.id);
            own.is_some() && self.place(&row.id).is_some_and(Place::is_open)
        };
        let filled = self.fill(&rows);
        // Another row is the camera with this ID.
        let anothers = |row: &DiscoveredDevice, place: Option<&Place>| {
            place.is_none() && filled.iter().flatten().any(|own| own.id() == row.id)
        };
        let identities: Vec<_> = rows.iter().map(stable_identity).collect();
        let own_id = |at: usize| {
            filled[at]
                .filter(|_| identities[at].is_some())
                .map(Place::id)
        };
        let mut taken = BTreeSet::new();
        let mut own: Vec<Option<String>> = Vec::new();
        for (at, row) in rows.iter().enumerate() {
            // Under a free number the rejoin moves every stored name to that instead.
            let twins = self.place(&row.id).map(Place::identity) == Some(identities[at].as_ref());
            let id = own_id(at).filter(|id| {
                opened(id).is_some_and(|path| Some(path) == row.path.as_ref())
                    || waits(id) && (*id == row.id || twins)
            });
            own.push(
                id.filter(|id| taken.insert((*id).to_owned()))
                    .map(str::to_owned),
            );
        }
        // An ID given here can be the number of a row before it, which then needs its own.
        let mut given = usize::MAX;
        while given != taken.len() {
            given = taken.len();
            for (at, row) in rows.iter().enumerate() {
                let anothers = open.contains_key(row.id.as_str()) || taken.contains(&row.id);
                if own[at].is_none() && anothers {
                    let id = own_id(at).filter(|id| waits(id) && !taken.contains(*id));
                    own[at] = id.map(str::to_owned);
                    taken.extend(own[at].clone());
                }
            }
        }
        let mut returns = Returns::default();
        let named = rows.into_iter().zip(identities).zip(own).zip(&filled);
        let named = named.filter_map(|(((mut row, identity), own), place)| {
            if let Some(id) = own {
                row.id = id;
            } else if taken.contains(&row.id)
                || elsewhere(&row)
                || replugged(&row, *place)
                || anothers(&row, *place)
            {
                // One without an identity of its own is known by its USB port.
                let own = known.iter().find(|own| renumbered(&row, own));
                if let Some(own) = own.filter(|own| taken.insert(own.id.clone())) {
                    row.id.clone_from(&own.id);
                } else {
                    // Also those beside a camera that is passed through.
                    let twins = self
                        .places()
                        .filter(|own| own.identity() == identity.as_ref());
                    let twins: Vec<_> = twins.filter(|_| identity.is_some()).collect();
                    let shared = !twins.is_empty();
                    let mut own = twins.iter().filter_map(|own| own.last_seen()).peekable();
                    let twin = own.peek().is_some() && own.all(|own| another_camera(&row, own));
                    if shared && !twin || live && place.is_some_and(Place::is_open) {
                        return None;
                    }
                    let used = |id: &String| self.place(id).is_some() || taken.contains(id);
                    let id = name_of(&row, shared, used);
                    taken.insert(id.clone());
                    row.id = id;
                }
            }
            returns.add(&row, place.map(Place::id));
            Some(row)
        });
        (named.collect(), returns)
    }
}

/// What opens a camera that no leg holds yet. Each ends only what it opened itself: a swap
/// can be refused while a rejoin still has that very camera open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Opener {
    Rejoin,
    Swap,
}

/// A camera a rejoin or a live swap opens through libuvc, which no leg holds until that is
/// committed, or the one a swap has just closed.
pub(crate) struct Reopening {
    pub(super) camera: Box<DiscoveredDevice>,
    pub(super) by: Opener,
    /// When the rejoin or swap ended, whatever came of it.
    pub(super) ended: Option<Instant>,
}

impl CaptureRebindCtx {
    /// Keeps `camera` listed while it is opened, or once it is closed, from `ended` on. One
    /// whose USB unit discovery did not verify is not kept.
    pub(super) fn keep_listed(
        &mut self,
        camera: Box<DiscoveredDevice>,
        by: Opener,
        ended: Option<Instant>,
    ) {
        if let Some(unit) = camera.usb_attachment.clone() {
            self.reopening.insert(unit, Reopening { camera, by, ended });
        }
    }
}

impl Inner {
    /// Whether the graph being built applies a live change of size or rate, not that
    /// change's rollback.
    pub(super) fn editing_output(&self) -> bool {
        let edited = self.rebuild.resized || self.rebuild.new_rate;
        self.change_in_flight && edited && !self.rebuild.restoring
    }

    /// The stream's cameras: those of the graph that runs, or, between the two graphs of a change,
    /// those from before it.
    pub(super) fn cameras(&self) -> &StreamCameras {
        let session = self.session.as_ref();
        session.map_or(&self.rebuild.cameras, |session| &session.cameras)
    }

    /// The camera of the passthrough that a stream stands in for, or will once it is built.
    pub(super) fn suspended_pick(&self) -> Option<&Place> {
        let absent =
            |own: Suspension| own.suspension_kind == SuspensionKind::PassthroughSourceAbsent;
        let suspended = self.intent.suspension.is_some_and(absent);
        let pick = self.cameras().pick();
        pick.filter(|_| suspended || self.rebuild.suspends_passthrough)
    }

    /// The graph being built has one camera on air in place of another one, not of a layout.
    pub(super) fn stands_in_for_one_camera(&self) -> bool {
        let intended = self.recovery_params();
        self.rebuild.stands_in && intended.is_none_or(|own| own.composition.is_none())
    }

    /// The graph of `session` runs `params` from now on, and its cameras are the stream's.
    pub(super) fn join_cameras(&self, session: &mut Session, params: &StartParams) {
        session.failover_rate_policy = self.failover_rate_policy;
        let picks = match &params.composition {
            Some(layout) => {
                Picks::Layout([session.active.clone(), layout.secondary_input_id.clone()])
            }
            None if self.rebuild.stands_in => Picks::Keep,
            None => Picks::Home,
        };
        let graph = std::mem::take(&mut session.cameras);
        session.cameras = self.rebuild.cameras.with_graph(graph, &picks);
        let rebuild = &self.rebuild;
        let waits = rebuild.stands_in && !rebuild.adapted;
        // A layout opens the camera that the settings are for in exactly them, whatever the operator
        // switched to or named, and any other one in a mode of its own.
        let for_layout = waits && !self.stands_in_for_one_camera();
        session.cameras.for_layout = for_layout || params.composition.is_some();
        let named = if for_layout { &[] } else { rebuild.named() };
        session.cameras.program_output = rebuild.program_output();
        session.mark_stand_in(for_layout, rebuild.adapted, named);
        if for_layout {
            session.ask_as_the_layout();
        } else if waits && self.suspended_pick().is_some() {
            return rebuild.join_passthrough_pick(session);
        }
        // A stream that adapted to a backup can have opened the pick again, and so can one that stands
        // in for a layout, which waits for that camera also while it is on air alone.
        let pick = session.cameras.pick().map(|own| own.id().to_owned());
        if let Some(id) = pick.filter(|id| for_layout || session.cameras.home_id() != Some(id)) {
            super::rate_adapt::count_as_back(session, &id);
        }
    }

    /// Gives discovery's rows the IDs the stream knows its cameras by. That reads the USB ports, so
    /// call the answer without the engine lock.
    fn own_names(&self) -> impl FnOnce(Vec<DiscoveredDevice>) -> (Vec<DiscoveredDevice>, Returns) {
        let live = self.session.is_some();
        let cameras = self.cameras().clone();
        let cameras = cameras.picked_by_number(&self.rebuild.picked);
        move |rows| cameras.apply(rows, live)
    }
}

impl Session {
    /// The rejoin or swap that opened camera `id` is over, whatever came of it.
    pub(super) fn opening_over(&mut self, id: &str, by: Opener) {
        if let Some(ctx) = self.rebind.as_mut() {
            let now = ctx.now();
            let mut openings = ctx.reopening.values_mut();
            let mine = |o: &&mut Reopening| o.camera.id == id && o.by == by && o.ended.is_none();
            if let Some(opening) = openings.find(mine) {
                opening.ended = Some(now);
            }
        }
    }

    /// The cameras discovery misses because a rejoin or a live swap opens or closes them:
    /// until it ends, and as long after as discovery adding one again is still our own
    /// doing. They are in [`Engine::present_devices`], so a settings change or a swap in
    /// that time can open one before discovery has it back, as it can any camera
    /// `list-devices` names. A rejoin cannot: it is planned from what discovery lists.
    fn reopening_devices(&self) -> Vec<DiscoveredDevice> {
        let Some(ctx) = &self.rebind else {
            return Vec::new();
        };
        let now = ctx.now();
        ctx.reopening
            .values()
            .filter(|opening| {
                let ended = opening.ended;
                ended.is_none_or(|ended| !should_reset_on_added(now, Some(ended)))
            })
            .map(|opening| (*opening.camera).clone())
            .collect()
    }

    /// Every device this session currently holds open through libuvc. Derived
    /// from the live legs, or the passthrough session itself, so it can never
    /// outlive them.
    pub(super) fn held_devices(&self) -> Vec<DiscoveredDevice> {
        self.legs
            .iter()
            .filter_map(|leg: &Leg| leg.held_device.as_deref())
            .chain(self.passthrough_camera.as_deref())
            .cloned()
            .collect()
    }

    /// A failed open can precede USB removal. A layout has two sources
    /// that can end the graph, so preserve which one failed.
    pub(super) fn rollback_camera_error(&self) -> Option<EngineError> {
        let graph = &self.picture.graph;
        // A V4L2 camera opens, and can fail, before the switch selects it.
        let on_air = self.leg_pad(&self.active).and_then(|pad| graph.token(pad));
        let state = graph.state.lock();
        let selected = state.selected.or(on_air);
        let selected = selected.is_some_and(|id| state.lost().contains(&id));
        let failed = if selected {
            &self.active
        } else {
            let inset = self.composition.as_ref().map(|c| &c.secondary_input_id);
            let camera = state.failed_camera.as_ref()?;
            if camera != &self.active && Some(camera) != inset {
                return None;
            }
            camera
        };
        Some(camera_unavailable(
            failed,
            CaptureCause::NoSignal,
            "stopped sending video",
        ))
    }

    pub(super) fn moved_passthrough(&self) -> Option<EngineError> {
        let camera = self.passthrough_camera.as_deref()?;
        attachment_moved(camera).then(|| {
            camera_unavailable(
                &camera.id,
                CaptureCause::SourceChanged,
                "left its verified USB attachment",
            )
        })
    }

    /// A launch's last check before the program plays: the probe, and then the
    /// transport connect, ran since each camera was resolved. A verified camera that
    /// has left its attachment, or whose node opened another one
    /// ([`super::play_state::open_nodes`]), is refused here as `source-changed`, and the
    /// launch ends as if its probe had refused it: the camera waits in the order one
    /// refusal pass over the same cameras gives (which one leaves standby first
    /// follows from it), and the camera the operator intends, the codec reported, the
    /// leg on air and the transport's pace are decided again; or the launch fails when
    /// no camera is left. `origin` is the launch's [`Engine::camera_origin`]: only a
    /// fresh Start, or a change to a new camera, refuses its unavailable pick or fails
    /// with no camera left.
    pub(super) fn refuse_moved_cameras(
        &mut self,
        origin: StartOrigin,
        requested: Option<&str>,
    ) -> Result<(), EngineError> {
        let cameras = self
            .rebind
            .as_mut()
            .map(|ctx| std::mem::take(&mut ctx.cameras))
            .unwrap_or_default();
        if let Some(error) = self.moved_passthrough() {
            return Err(error);
        }
        let unproved = super::play_state::unproved(&self.picture.graph);
        let moved: Vec<String> = self
            .legs
            .iter()
            .filter(|leg| {
                leg.held_device.as_deref().is_some_and(attachment_moved)
                    || unproved.contains(&leg.id)
            })
            .map(|leg| leg.id.clone())
            .collect();
        // The placeholder used to assemble a graph is never program content.
        // Decide over both checks so the failure names every refused camera.
        let refused_pick = self.switch.is_some()
            && origin == StartOrigin::Operator
            && requested
                .is_some_and(|id| self.cameras.is_lost(id) || moved.iter().any(|lost| lost == id));
        if moved.is_empty() && !refused_pick {
            return Ok(());
        }
        if let Some(primary) = self.composition.as_ref().map(|c| &c.primary_input_id) {
            if moved.contains(primary) {
                return Err(composition_capture_unavailable(
                    primary,
                    CaptureCause::SourceChanged,
                ));
            }
        }
        let mut refused = self.cameras.lost();
        refused.extend(moved.iter().cloned());
        refused.sort_by_key(|id| {
            let listed = cameras.iter().position(|camera| &camera.id == id);
            listed.unwrap_or(cameras.len())
        });
        let playable = |leg: &Leg| leg.is_capture && !moved.contains(&leg.id);
        if self.switch.is_some()
            && origin == StartOrigin::Operator
            && (refused_pick || !self.legs.iter().any(playable))
        {
            let causes = self.rebind.as_ref().map(|ctx| &ctx.capture_causes);
            let refused = refused.into_iter().filter_map(|device| {
                let at_probe = causes.and_then(|causes| causes.get(&device).copied());
                let changed = moved.contains(&device);
                let cause = at_probe.or(changed.then_some(CaptureCause::SourceChanged))?;
                Some(CaptureCauseEntry { device, cause })
            });
            return Err(if refused_pick && self.legs.iter().any(playable) {
                EngineError::CaptureUnavailable {
                    message: "capture-source-unavailable: selected camera unavailable".into(),
                    capture_causes: refused.collect(),
                }
            } else {
                none_reached_playing(refused.collect())
            });
        }
        self.cameras.set_lost(&refused);
        if let Some(ctx) = self.rebind.as_mut() {
            let changed = |id: &String| (id.clone(), CaptureCause::SourceChanged);
            ctx.capture_causes.extend(moved.iter().map(changed));
        }
        let mut edits = CameraEdits::default();
        for id in &moved {
            edits.take(self, id, true);
        }
        edits.run(None, None);
        let Some(switch) = self.switch.clone() else {
            for id in &moved {
                self.switch_engine.remove_source(id).map_err(|error| {
                    EngineError::Internal(format!("composition secondary refused: {error}"))
                })?;
            }
            return Ok(());
        };
        if self.rebind.is_some() {
            self.cameras.restart_home(requested, &cameras);
        }
        let (active, switch_engine) = initial_selection(
            origin,
            requested,
            &switch,
            &self.legs,
            &self.cameras.lost(),
            self.rebind.as_mut(),
        )?;
        self.record_active_input(&active);
        self.switch_engine = switch_engine;
        finish_standby_start(self);
        self.pace_from_ceiling();
        Ok(())
    }
}

impl Inner {
    /// The camera behind each number the stream uses or has lost one under, also while a
    /// rebuild has no graph. A lost one's number is not its own once the operator picks what
    /// `list-devices` shows there, by `picked` or by the change that is running.
    fn known_cameras(&self, picked: &[String]) -> Vec<DiscoveredDevice> {
        let cameras = self.cameras().clone().picked_by_number(picked);
        cameras.picked_by_number(&self.rebuild.picked).known()
    }
}

impl Engine {
    /// The whole `list-devices` projection: the registry snapshot PLUS the devices
    /// this engine holds open through libuvc, whose v4l2 node the registry
    /// therefore cannot see. Dropping the held ones is what made CeraUI badge a
    /// camera `Lost` while the engine was streaming from it.
    pub(crate) fn list_devices_result(&self) -> ListDevicesResult {
        self.list_devices_with_dv_probe(cerastream_core::sources::probe_dv_timings)
    }

    pub(super) fn list_devices_with_dv_probe(
        &self,
        probe: impl Fn(&str) -> cerastream_core::sources::DvProbe + Copy,
    ) -> ListDevicesResult {
        let present = self.present_devices();
        let held: Vec<String> = present
            .iter()
            .filter(|device| self.camera_retained(device, super::mic_routes::RELEASE_WAIT))
            .map(|device| device.id.clone())
            .collect();
        ListDevicesResult {
            devices: map_devices_except(&present, &held, |path| {
                self.kept_capture
                    .read_inventory_timings(path, || probe(path))
                    .unwrap_or(cerastream_core::sources::DvProbe::Unsupported)
            }),
        }
    }

    /// Whether the release owner still holds `device`: an element opened on it,
    /// or on a row this session knows by its stable identity, is not confirmed
    /// closed. Every camera open asks this first.
    pub(super) fn camera_held(&self, device: &DiscoveredDevice) -> bool {
        self.kept_capture.camera_limit() || self.kept_capture.holds(&self.release_keys(device))
    }

    /// For discovery admission and `list-devices`: the release owner still keeps
    /// `device` without a verified release. Waits at most `wait`, so a retained
    /// camera whose native state cannot be read never stalls either of them.
    pub(super) fn camera_retained(
        &self,
        device: &DiscoveredDevice,
        wait: std::time::Duration,
    ) -> bool {
        self.kept_capture.retains(&self.release_keys(device), wait)
    }

    fn release_keys(&self, device: &DiscoveredDevice) -> CameraKeys {
        let mut ids = vec![device.id.clone()];
        ids.extend(device.path.iter().cloned());
        let identity = stable_identity(device);
        if let Some(identity) = &identity {
            let inner = self.inner.lock();
            let session = inner.session.as_ref();
            if let Some(session) = session.filter(|session| session.rebind.is_some()) {
                let places = session.cameras.places();
                let own = places.filter(|place| place.identity() == Some(identity));
                ids.extend(own.map(|place| place.id().to_owned()));
            }
        }
        CameraKeys { ids, identity }
    }

    /// Why a camera open is refused at its entry: busy while an earlier close
    /// of it is unconfirmed; a rejoin opens only the discovery row it was
    /// planned from.
    pub(super) fn refuse_open(
        &self,
        device: &DiscoveredDevice,
        rejoin: bool,
    ) -> Result<Option<CaptureCause>, EngineError> {
        if self.camera_held(device) {
            return Ok(Some(CaptureCause::DeviceBusy));
        }
        if rejoin && !self.still_committed(device) {
            return Err(EngineError::Internal(format!(
                "capture rejoin '{}' left discovery before its probe",
                device.id
            )));
        }
        Ok(None)
    }

    /// Whether discovery still commits `device`'s row, with the same identity. The row is
    /// found by its path: the ID can be the number of another camera
    /// ([`StreamCameras::apply`]).
    pub(super) fn still_committed(&self, device: &DiscoveredDevice) -> bool {
        let registry = self.device_registry_guard();
        let row = device.path.as_deref().and_then(|path| registry.get(path));
        row.or_else(|| registry.get(&device.id))
            .is_some_and(|row| stable_identity(row) == stable_identity(device))
    }

    /// The cameras a graph can be built from, in discovery's order: its rows, plus those
    /// a fresh Start picked, or found although this engine has just closed them, or, when
    /// the graph replaces a live one, that were here before. Only opening one again can
    /// tell whether it is still there.
    pub(super) fn build_cameras(&self) -> Vec<DiscoveredDevice> {
        let present = capture_video_devices(&self.device_registry_guard());
        let present = self.with_closed(present);
        let mut present = self.without_takers(present, &[]);
        let inner = self.inner.lock();
        // A fresh Start must check the unit it picked, not a replacement that
        // discovery published under the same node since.
        present.retain(|row| inner.still_picked(row));
        let picked = inner
            .start_picks
            .iter()
            .filter(|pick| pick.listed && present.iter().all(|row| row.id != pick.row.id));
        let known: Vec<_> = inner
            .rebuild_cameras
            .iter()
            .chain(picked.map(|pick| &pick.row))
            .cloned()
            .collect();
        put_back(present, &known)
    }

    /// The cameras a Start builds its legs from, in discovery's order: [`Self::build_cameras`],
    /// plus the camera this Start's own GOP probe just opened and closed, or, when a
    /// suspended passthrough stream is rebuilt, the one it lost. Only opening that
    /// one again can tell whether it is still there.
    pub(super) fn start_cameras(&self, probed: Option<&DiscoveredDevice>) -> Vec<DiscoveredDevice> {
        if self.inner.lock().rebuild.device_free {
            return Vec::new();
        }
        let present = self.build_cameras();
        let suspended = {
            let inner = self.inner.lock();
            let camera = inner.suspended_pick().and_then(Place::camera).cloned();
            // A new Start knows nothing of a camera that an ended stream had lost.
            camera.filter(|_| inner.change_in_flight)
        };
        let known = probed.cloned().or(suspended);
        put_back(present, known.as_slice())
    }

    /// Shared presence snapshot, before current-signal/capability projection.
    pub(super) fn present_devices(&self) -> Vec<DiscoveredDevice> {
        self.with_closed(self.listed_devices())
    }

    /// What discovery lists, and what this engine has open.
    pub(super) fn listed_devices(&self) -> Vec<DiscoveredDevice> {
        let present = self.discovered_devices();
        let name = self.inner.lock().own_names();
        self.with_open_devices(name(present).0)
    }

    /// [`Self::present_devices`] for a change of the running stream, which picks the cameras
    /// `picked`. A number is the stream's own camera, not another one that has it now
    /// ([`Self::without_takers`]).
    pub(super) fn stream_devices(&self, picked: &[String]) -> Vec<DiscoveredDevice> {
        self.with_open_devices(self.without_takers(self.discovered_devices(), picked))
    }

    fn discovered_devices(&self) -> Vec<DiscoveredDevice> {
        let registry = self.device_registry_guard();
        registry.list().into_iter().cloned().collect()
    }

    /// `present` without the cameras that have the number of one the running stream uses, or
    /// lost, while that one is still plugged in, unless `picked` or the running change names
    /// them as `list-devices` does. The kernel gives an open camera's number to the next one
    /// plugged in, and a graph or a rejoin that asks for the number means the stream's camera.
    /// Once that is unplugged, whatever has its number takes its place. Two cameras of the
    /// stream can have traded numbers, so each gets its own ID first.
    ///
    /// A stream that takes the place of another one opens every camera, so while it is built the
    /// others stay, under the names `list-devices` has for them. They are backups then.
    pub(super) fn without_takers(
        &self,
        present: Vec<DiscoveredDevice>,
        picked: &[String],
    ) -> Vec<DiscoveredDevice> {
        let (name, known, asked, opens_all) = {
            let inner = self.inner.lock();
            let known = inner.known_cameras(picked);
            let asked = [picked, &inner.rebuild.picked].concat();
            let opens_all = inner.session.is_none();
            (inner.own_names(), known, asked, opens_all)
        };
        let (mut present, _) = name(present);
        let mut takers = name_apart(&mut present, &known, &known);
        // One plugged in beside a camera that is passed through has its name already.
        let unused = present
            .iter()
            .filter(|row| known.iter().all(|own| own.id != row.id))
            .filter(|row| {
                let number = row.path.as_ref();
                number.is_some() && known.iter().any(|own| own.path.as_ref() == number)
            });
        takers.extend(unused.map(|row| row.id.clone()));
        present.retain(|row| opens_all || !takers.contains(&row.id) || asked.contains(&row.id));
        present
    }

    /// `present` with the cameras this engine has open, or had a moment ago.
    fn with_open_devices(&self, mut present: Vec<DiscoveredDevice>) -> Vec<DiscoveredDevice> {
        let (mut held, mut released, mut reopening, known) = {
            let inner = self.inner.lock();
            let known = inner.known_cameras(&[]);
            match &inner.session {
                Some(session) => (
                    session.held_devices(),
                    Vec::new(),
                    session.reopening_devices(),
                    known,
                ),
                // One the replaced stream had lost is only waited for, as before the change.
                None => {
                    let lost =
                        |camera: &DiscoveredDevice| inner.rebuild.cameras.is_lost(&camera.id);
                    let held = inner.rebuild.held.iter().cloned();
                    let (reopening, released) = held.partition(lost);
                    (Vec::new(), released, reopening, known)
                }
            }
        };
        // A live change closes its camera and opens it again, and a rejoin or a swap opens
        // one no leg holds yet. Discovery misses the camera all that time. Only its verified
        // USB unit, read here without the engine lock, tells that from an unplug.
        let root = super::capture::resolve::sysfs_root();
        released.retain(|camera| attachment_stands(&root, camera));
        // The IDLE preview opens a capture device too, and for a libuvc family it
        // detaches `uvcvideo` exactly like a streaming leg does. It is not a
        // `Session` leg, so `Session::held_devices` cannot see it — without this
        // the camera vanished from `list-devices` for as long as its own preview
        // was on screen, and CeraUI dropped the row.
        held.extend(self.preview_leg.present_device());
        // One that is open has no node. A row for the node it was opened from, or for one that is
        // gone, is only late, but the USB device can have another input, with a node of its own.
        present.retain(|row| {
            let own = |camera| renumbered(row, camera);
            let late = |camera: &DiscoveredDevice| {
                row.path == camera.path || UsbAttachment::for_node(&root, row).is_none()
            };
            !held.iter().any(|camera| own(camera) && late(camera))
        });
        let present = drop_renumbered(present, &released);
        held.extend(released);
        // The next rejoin opens the row discovery has by then, under whatever number.
        reopening.retain(|camera| {
            attachment_stands(&root, camera) && !present.iter().any(|row| renumbered(row, camera))
        });
        merge_held(beside(present, &held, &known), &reopening)
    }
}

/// The registry's view of present capture devices, plus the devices this engine
/// itself is holding open through libuvc.
///
/// The registry entry wins on a collision: while a device is held its node is
/// normally gone, but a re-enumeration can bring a node back under the same id
/// mid-session and the fresher record is the registry's.
///
/// Fresher is not more complete, though. That re-enumeration ran while libuvc
/// still had the `uvcvideo` driver detached, so its physical-group walk had no
/// class entry to start from and answered `None` — and letting that win erases
/// the group of the very camera the engine is streaming from, unbinding Auto
/// audio from its ALSA card mid-session.
///
/// A held camera's number is free, though, and the kernel can give it to the next
/// camera plugged in. Nothing is carried into the row of that one, and [`beside`]
/// names it apart first, or the held camera would have no row.
pub(crate) fn merge_held(
    mut present: Vec<DiscoveredDevice>,
    held: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    for device in held {
        match present.iter_mut().find(|p| p.id == device.id) {
            Some(fresh) if another_camera(fresh, device) => {}
            Some(fresh) => {
                carry_physical_identity(fresh, device);
                carry_mode_ladders(fresh, device);
            }
            None => present.push(device.clone()),
        }
    }
    present
}

/// `present` with the cameras in `known` put back. This engine had them open a moment
/// ago, and discovery lists a camera again only about half a second after its close.
/// Each is built once, under the ID the build was asked for. If that is the ID of a camera that is
/// not in `known` by now, it keeps the name it has in `present`.
pub(super) fn put_back(
    present: Vec<DiscoveredDevice>,
    known: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    let others = drop_renumbered(present.clone(), known);
    let known = known.iter().filter(|camera| !taken(&others, camera));
    let known: Vec<_> = known.cloned().collect();
    let mut cameras = merge_held(drop_renumbered(present, &known), &known);
    cameras.sort_by(|left, right| left.id.cmp(&right.id));
    cameras
}

/// `present` without the rows that are a camera in `known` under a new number.
fn drop_renumbered(
    mut present: Vec<DiscoveredDevice>,
    known: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    present.retain(|row| !known.iter().any(|camera| renumbered(row, camera)));
    present
}

/// Whether `row`, which has `camera`'s number, is another camera: another model, or on
/// another USB port. A row that names no port does not tell: its node was going away
/// when discovery read it. On the same port, one that names no model does not either.
pub(super) fn another_camera(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    let port = row.physical_group_id.as_deref();
    let held = camera.physical_group_id.as_deref();
    let (model, own) = (uvc_device_selector(row), uvc_device_selector(camera));
    if port.is_none() || held.is_none() {
        return model != own;
    }
    !same_physical_group(port, held) || model.zip(own).is_some_and(|(model, own)| model != own)
}

/// Whether another camera is listed under `camera`'s number.
fn taken(present: &[DiscoveredDevice], camera: &DiscoveredDevice) -> bool {
    let mut rows = present.iter();
    rows.any(|row| row.id == camera.id && another_camera(row, camera))
}

/// Whether `row` is `camera` under a new number. Its microphone is on the same USB port and
/// can report the same model. A camera of that model with another serial is another one.
fn renumbered(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    let serials = row
        .portable_serial
        .as_ref()
        .zip(camera.portable_serial.as_ref());
    row.id != camera.id && at_port(row, camera) && serials.is_none_or(|(row, own)| row == own)
}

/// Whether `row` is a camera of the same model on the USB port of `camera`.
pub(super) fn at_port(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    row.kind == camera.kind
        && same_physical_group(
            row.physical_group_id.as_deref(),
            camera.physical_group_id.as_deref(),
        )
        && uvc_device_selector(row) == uvc_device_selector(camera)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::graph::{Framerate, Resolution};
    use cerastream_core::sources::CapsEntry;

    fn uvc_h264() -> InputKind {
        InputKind::UvcH264 {
            index: Some("2ca3:0023".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        }
    }

    #[test]
    fn libuvc_driven_kinds_release_the_v4l2_node() {
        assert!(releases_v4l2_node(&uvc_h264()));
        assert!(releases_v4l2_node(&InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        }));
    }

    #[test]
    fn v4l2_driven_kinds_keep_their_node() {
        assert!(!releases_v4l2_node(&InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        }));
        assert!(!releases_v4l2_node(&InputKind::Mjpeg {
            device: Some("/dev/video1".to_string()),
            resolution: None,
            framerate: None,
        }));
        assert!(!releases_v4l2_node(&InputKind::Camlink {
            device: Some("/dev/video2".to_string()),
        }));
        assert!(!releases_v4l2_node(&InputKind::TestPattern {
            resolution: Resolution::P1080,
            framerate: Framerate::F30,
        }));
    }

    #[test]
    fn a_held_device_missing_from_the_registry_is_added_back() {
        let held = DiscoveredDevice::video("DJIPocket3", "/dev/video1");
        let merged = merge_held(
            vec![DiscoveredDevice::video("HDMI", "/dev/video0")],
            &[held],
        );
        let ids: Vec<&str> = merged.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["/dev/video0", "/dev/video1"]);
    }

    #[test]
    fn a_held_device_still_in_the_registry_is_not_duplicated() {
        let present = vec![
            DiscoveredDevice::video("HDMI", "/dev/video0"),
            DiscoveredDevice::video("DJIPocket3", "/dev/video1"),
        ];
        let merged = merge_held(
            present,
            &[DiscoveredDevice::video("DJIPocket3", "/dev/video1")],
        );
        assert_eq!(merged.len(), 2);
    }

    /// The registry record wins a collision because it is FRESHER — but fresher is
    /// not more complete. A re-enumeration that lands while libuvc still has the
    /// camera's `uvcvideo` driver detached carries no physical group at all, and
    /// letting that win erases the group of the very device the engine is streaming
    /// from — which unbinds Auto audio from the camera's own ALSA card mid-session.
    #[test]
    fn a_group_less_registry_record_never_erases_the_held_devices_group() {
        let held =
            DiscoveredDevice::video("DJIPocket3", "/dev/video1").with_physical_group_id("usb:5-1");
        let merged = merge_held(
            vec![DiscoveredDevice::video("DJIPocket3", "/dev/video1")],
            &[held],
        );

        assert_eq!(merged.len(), 1, "still one row, not a duplicate");
        assert_eq!(merged[0].physical_group_id.as_deref(), Some("usb:5-1"));
    }

    /// A refresh can miss the IDs of the model. That alone does not make it another camera.
    #[test]
    fn only_a_known_other_model_or_port_is_another_camera() {
        let unit = |product: Option<&str>, port: &str| {
            let mut camera =
                DiscoveredDevice::video("DJIPocket3", "/dev/video1").with_physical_group_id(port);
            camera.platform_hints.vendor_id = Some("2ca3".into());
            camera.platform_hints.product_id = product.map(Into::into);
            camera
        };
        let own = unit(Some("0023"), "usb:5-1");
        for (product, port, other) in [
            (Some("0023"), "usb:5-1", false),
            (None, "usb:5-1", false),
            (Some("0080"), "usb:5-1", true),
            (Some("0023"), "usb:5-2", true),
            (None, "usb:5-2", true),
        ] {
            let row = unit(product, port);
            assert_eq!(another_camera(&row, &own), other, "{product:?} {port}");
            assert_eq!(another_camera(&own, &row), other, "{product:?} {port}");
        }
    }

    #[test]
    fn holding_nothing_leaves_the_registry_untouched() {
        let present = vec![DiscoveredDevice::video("HDMI", "/dev/video0")];
        assert_eq!(merge_held(present.clone(), &[]), present);
    }

    /// The Osmo's two REAL ladders, one entry per `VIDIOC_ENUM_FMT` format, as
    /// measured on the shipping board (2026-07-31). Only the geometry that
    /// separates them is modelled here; the full ladder lives in
    /// `deliverable.rs`.
    fn dual_format_entries() -> Vec<CapsEntry> {
        vec![
            CapsEntry::new("image/jpeg")
                .dims(3840, 2160)
                .framerate("30/1"),
            CapsEntry::new("video/x-h264")
                .dims(3840, 2160)
                .framerate("30/1"),
        ]
    }

    /// The same failure as the physical-group one directly above, one level up,
    /// and the reason the ladders must be CACHED rather than re-derived.
    ///
    /// Board-measured 2026-07-31: while the engine holds a camera through
    /// libuvc, `uvcvideo` is fully detached — `/dev/video1`, `/dev/video2` and
    /// their `/sys/class/video4linux` entries are all GONE and `v4l2-ctl`
    /// cannot open the node. So a re-enumeration landing in that window can
    /// enumerate NO format at all, and letting that capless record win erases
    /// BOTH mode ladders of the very camera being streamed — the operator's
    /// MJPEG modes disappear mid-session with the device still listed.
    #[test]
    fn a_capless_registry_record_never_erases_the_held_devices_mode_ladders() {
        let held = DiscoveredDevice::video("DJIPocket3", "/dev/video1")
            .with_caps_entries(dual_format_entries());
        let merged = merge_held(
            vec![DiscoveredDevice::video("DJIPocket3", "/dev/video1")],
            &[held],
        );

        assert_eq!(merged.len(), 1, "still one row, not a duplicate");
        assert_eq!(
            merged[0].caps_entries,
            dual_format_entries(),
            "a held camera must keep BOTH ladders across a capless re-observation",
        );
    }

    /// A fresh observation that DID enumerate a media type is the truth for
    /// that media type — the camera really can change what it offers. The rule
    /// may only ever refuse to ERASE, never refuse to UPDATE, or the projection
    /// latches a ladder the hardware no longer has.
    ///
    /// It is applied per media type, so the H.264 half this partial re-read
    /// never answered for is still carried: dropping it would be the same
    /// vanishing-ladder defect as above, only in the other direction.
    #[test]
    fn a_registry_record_that_did_enumerate_wins_for_the_type_it_answered() {
        let narrowed = CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("30/1");
        let merged = merge_held(
            vec![DiscoveredDevice::video("DJIPocket3", "/dev/video1")
                .with_caps_entries(vec![narrowed.clone()])],
            &[DiscoveredDevice::video("DJIPocket3", "/dev/video1")
                .with_caps_entries(dual_format_entries())],
        );

        let by_type = |media_type: &str| {
            merged[0]
                .caps_entries
                .iter()
                .filter(|e| e.media_type == media_type)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(by_type("image/jpeg"), vec![narrowed], "the fresh read wins");
        assert_eq!(
            by_type("video/x-h264"),
            vec![dual_format_entries()[1].clone()],
            "an unanswered media type is still carried, not erased",
        );
    }

    /// A camera as discovery lists it: its ID, its USB port and its product.
    fn plugged(id: &str, port: &str, product: &str) -> DiscoveredDevice {
        let mut camera = DiscoveredDevice::video(product, id).with_physical_group_id(port);
        camera.platform_hints.vendor_id = Some("2ca3".into());
        camera.platform_hints.product_id = Some(product.into());
        camera
    }

    /// The number of a camera the engine has open is free for the next one plugged in.
    /// Only a row that can still be the held camera gets what a re-read lost.
    #[test]
    fn only_the_held_cameras_own_row_gets_its_port_and_formats() {
        let two = "/dev/video2";
        let held = [plugged(two, "usb:5-1", "0023").with_caps_entries(dual_format_entries())];
        let h265 = vec![CapsEntry::new("video/x-h265")];
        let no_port = DiscoveredDevice {
            physical_group_id: None,
            ..plugged(two, "usb:5-1", "0023")
        };
        for (case, row) in [
            ("no port and no formats", no_port),
            ("no formats", plugged(two, "usb:5-1", "0023")),
        ] {
            assert_eq!(
                merge_held(vec![row], &held),
                held,
                "the held camera, {case}"
            );
        }
        for (case, row) in [
            ("another model", plugged(two, "usb:7-1", "0044")),
            ("another model on its port", plugged(two, "usb:5-1", "0044")),
            ("its twin on another port", plugged(two, "usb:7-1", "0023")),
            ("no USB camera", DiscoveredDevice::video("HDMI", two)),
        ] {
            for row in [row.clone(), row.with_caps_entries(h265.clone())] {
                assert_eq!(merge_held(vec![row.clone()], &held), [row], "{case}");
            }
        }
    }

    #[test]
    fn a_camera_put_back_keeps_its_id_and_is_there_once() {
        let known = [
            plugged("/dev/video2", "usb:5-1", "0023"),
            plugged("/dev/video3", "usb:6-1", "0023"),
        ];
        for (case, listed) in [
            ("not listed yet", vec![]),
            ("listed as before", known.to_vec()),
            (
                "listed under a lower number",
                vec![plugged("/dev/video1", "usb:6-1", "0023"), known[0].clone()],
            ),
            (
                "two of one model swapped numbers",
                vec![
                    plugged("/dev/video2", "usb:6-1", "0023"),
                    plugged("/dev/video3", "usb:5-1", "0023"),
                ],
            ),
        ] {
            assert_eq!(put_back(listed, &known), known, "{case}");
        }
    }

    #[test]
    fn only_a_camera_that_was_here_is_put_back() {
        let a = plugged("/dev/video2", "usb:5-1", "0023");
        // Another model on its port, its model on another port, and no USB at all.
        for new in [
            plugged("/dev/video1", "usb:5-1", "0044"),
            plugged("/dev/video1", "usb:7-1", "0023"),
            DiscoveredDevice::video("HDMI", "/dev/video0"),
        ] {
            assert_eq!(
                put_back(vec![new.clone()], std::slice::from_ref(&a)),
                [new, a.clone()]
            );
        }
        let nodes = [a, plugged("/dev/video3", "usb:5-1", "0023")];
        assert_eq!(
            put_back(nodes.to_vec(), &nodes),
            nodes,
            "two nodes of one camera"
        );
    }
}
