//! A new picture size from the encoder that runs.
//!
//! A replaced graph has to open the camera and the microphone again, and waiting for them
//! is most of the pause a viewer sees. Here every input keeps the size it was built for and
//! only the encoder changes, between two pictures. The mux, the connection and the handling
//! of a lost camera go on as they are.

use super::install::Proven;
use super::recovery::Route;
use super::*;
use crate::engine::change_policy::REASON_GATE_TIMEOUT;
use crate::engine::encode::{request_keyframe, streaming_status};
use crate::engine::intent::copy_live_controls;
use crate::engine::launch_watch::Watch;
use crate::engine::output_size::{pixels, shrinks_to, wire};
use crate::engine::preview_encode::preview_size;
use crate::engine::small_backup::OutputEdit;
use crate::engine::SessionMode;
use cerastream_core::graph::config_mapping::resolution_from_wire;
use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::graph::Resolution;
use gstreamer::{self as gst, prelude::*};
use std::sync::atomic::Ordering;

type Size = (u32, u32);

/// 1080p. No board has shown that its encoder can scale a larger picture in time.
const MOST_PIXELS: u32 = 1920 * 1080;

pub(super) struct Resize {
    from: Size,
    to: Size,
}

/// Whether the encoder says it can change its size while it plays.
fn changes_live(encoder: &gst::Element) -> bool {
    ["width", "height"].into_iter().all(|side| {
        encoder.find_property(side).is_some_and(|property| {
            property.value_type() == u32::static_type()
                && property.flags().contains(gst::PARAM_FLAG_MUTABLE_PLAYING)
        })
    })
}

fn alive(graph: &Watch) -> bool {
    let state = graph.state.lock();
    !state.ended && !state.retired
}

/// Whether what the mux writes goes straight to the connection.
fn sends(session: &Session) -> bool {
    let egress = &session.egress;
    let broken = [
        &egress.down,
        &egress.terminal,
        &egress.reconnect_in_flight,
        &session.reconnect_request,
    ];
    let spool = session.spool.as_ref();
    !session.draining
        && !broken.iter().any(|flag| flag.load(Ordering::Acquire))
        && spool.is_none_or(|spool| !spool.is_engaged())
}

/// The settings a size edit writes. The camera's own record goes with them: a later graph
/// looks there for the mode it opens.
fn copy_size(from: &StartParams, to: &mut StartParams) {
    to.resolution.clone_from(&from.resolution);
    to.locked_size.clone_from(&from.locked_size);
    to.orientation_owner.clone_from(&from.orientation_owner);
}

impl Inner {
    /// The change to make in the running encoder. `None` if it needs a new graph.
    pub(super) fn encoder_resize(
        &self,
        projection: &StartParams,
        route: Option<&Route>,
    ) -> Option<Resize> {
        let session = self.session.as_ref()?;
        let running = self.current_params.as_ref()?;
        if !self.rebuild.size_only
            || self.rebuild.output_edit != Some(OutputEdit::Encoded)
            || session.mode != SessionMode::Transcode
            || self.intent.unconfirmed
            || self.intent.projection_kind().is_some()
            || route.is_none_or(|route| route.unconfirmed || route.is_recovering())
            || projection
                .input_id
                .as_ref()
                .is_some_and(|id| *id != session.active)
            || !sends(session)
            || !alive(&session.picture.graph)
            || !session.encoder.as_ref().is_some_and(changes_live)
        {
            return None;
        }
        let mut only_resized = running.clone();
        copy_live_controls(projection, &mut only_resized);
        copy_size(projection, &mut only_resized);
        only_resized.input_id.clone_from(&projection.input_id);
        let to = match &projection.locked_size {
            Some(size) => pixels(size)?,
            None => resolution_from_wire(projection.resolution.as_deref()?)
                .map(Resolution::dims)
                .ok()?,
        };
        let from = pixels(&session.encode_resolution)?;
        let canvas = session.canvas;
        let preview = |size| preview_size(running.picture_shape.map(|_| size));
        (only_resized == *projection
            && to != from
            && shrinks_to(canvas, to)
            && canvas.0 * canvas.1 <= MOST_PIXELS
            && preview(to) == preview(canvas))
        .then_some(Resize { from, to })
    }
}

/// One size on its way into the encoder.
struct Cut {
    size: Size,
    pending: Arc<Mutex<Option<Size>>>,
    graph: Arc<Watch>,
}

impl Cut {
    /// Both sides change in front of one picture, so none has the new width and the old
    /// height.
    fn before_next_picture(session: &Session, size: Size) -> Option<Self> {
        let input = session.encoder.as_ref()?.static_pad("sink")?;
        let pending = Arc::new(Mutex::new(Some(size)));
        let graph = Arc::clone(&session.picture.graph);
        let (next, watch) = (Arc::clone(&pending), Arc::downgrade(&graph));
        input.add_probe(gst::PadProbeType::BUFFER, move |input, _| {
            let mut next = next.lock();
            if let (Some((width, height)), Some(encoder), Some(graph)) =
                (next.take(), input.parent_element(), watch.upgrade())
            {
                graph.follow((width, height));
                let written = encoder
                    .set_property_checked("width", width)
                    .and_then(|()| encoder.set_property_checked("height", height));
                if let Err(error) = written {
                    cerastream_core::jlog!(Error, "program encoder kept its size: {error}");
                }
            }
            gst::PadProbeReturn::Remove
        })?;
        Some(Self {
            size,
            pending,
            graph,
        })
    }

    fn runs_in(&self, session: &Session) -> bool {
        Arc::ptr_eq(&self.graph, &session.picture.graph) && alive(&self.graph)
    }

    /// Whether the connection has a whole keyframe of this size, so that every viewer can
    /// show it. To put the old size back, one from the mux is enough while the link is
    /// down: the reconnect sends it.
    fn delivered(&self, session: &Session, undo: bool) -> bool {
        let Some((first, last)) = self.graph.followed() else {
            return false;
        };
        let online = sends(session);
        let took = session.egress.ring.took(first, last);
        if took == Some(false) {
            self.graph.follow(self.size);
            return false;
        }
        if online {
            took == Some(true)
        } else {
            undo
        }
    }

    /// True if no picture reached the encoder, which then keeps its old size.
    fn cancel(&self) -> bool {
        self.pending.lock().take().is_some()
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        self.cancel();
        self.graph.unfollow();
    }
}

/// Why a size did not reach the connection.
enum Missed {
    /// A Stop came first.
    Decided(ChangeConfigResult),
    /// The encoder never saw it.
    Untouched,
    Unproven,
    /// The graph ended.
    Ended,
}

impl Engine {
    /// Change the encoder to `size`. `decide` runs in the same hold that saw the connection
    /// accept it.
    async fn encode_at<T>(
        &self,
        attempt: &str,
        size: Size,
        window: std::time::Duration,
        undo: bool,
        decide: impl FnOnce(&mut Inner) -> T,
    ) -> Result<T, Missed> {
        let start = Instant::now();
        let cut = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref();
            session.and_then(|session| Cut::before_next_picture(session, size))
        };
        let cut = cut.ok_or(Missed::Ended)?;
        let mut asked = false;
        loop {
            let encoder = {
                let mut inner = self.inner.lock();
                if let Some(stopped) = self.change_stopped_locked(&mut inner, attempt) {
                    return Err(Missed::Decided(stopped));
                }
                let Some(session) = inner.session.as_ref().filter(|s| cut.runs_in(s)) else {
                    return Err(Missed::Ended);
                };
                if cut.delivered(session, undo) {
                    return Ok(decide(&mut inner));
                }
                if start.elapsed() >= window {
                    return Err(if cut.cancel() {
                        Missed::Untouched
                    } else {
                        Missed::Unproven
                    });
                }
                // The change makes its own keyframe. Asking at once could make a second one.
                let ask = !asked && start.elapsed() >= window / 2;
                asked |= ask;
                session.encoder.clone().filter(|_| ask)
            };
            if let Some(encoder) = encoder {
                if !matches!(request_keyframe(&encoder), Ok(true)) {
                    cerastream_core::jlog!(Warning, "program encoder refused a resize keyframe");
                }
            }
            tokio::time::sleep(GATE_POLL).await;
        }
    }

    /// The change without a new graph. An encoder that cannot prove the new size goes back
    /// to the old one the same way. Only a graph that ended, or cannot go back either, is
    /// replaced through the ordinary rollback.
    pub(super) async fn resize_encoder(
        &self,
        attempt: &str,
        change: PreparedChange,
        resize: Resize,
        previous: Rollback,
        deadlines: ChangeDeadlines,
        route: Option<&Route>,
    ) -> ChangeConfigResult {
        let PreparedChange {
            intended,
            mut projection,
            claimed,
        } = change;
        let applied = Terminal {
            locked_size: intended.locked_size.clone(),
            phase: ConfigChangePhase::Applied,
            reason: None,
        };
        let window = deadlines.gate();
        let stage = |result: &str, cause: &str| {
            let inner = self.inner.lock();
            inner.rebuild.stage("resize", result, cause, "");
        };
        stage("enter", "");
        let tried = self
            .encode_at(attempt, resize.to, window, false, |inner| {
                // The stream as it runs now, with every live write since the change began.
                if let Some(running) = inner.current_params.as_mut() {
                    copy_size(&projection, running);
                    projection.clone_from(running);
                }
                let status = inner.session.as_mut().map(|session| {
                    session.encode_resolution = wire(resize.to);
                    streaming_status(
                        Some(session.active.clone()),
                        session.active_profile.clone(),
                        session.active_encode(),
                        session.preview_encoder_realized(),
                        session.audio_report(),
                    )
                });
                if let Some(status) = status {
                    self.publish_lifecycle(inner, status.with_attempt(inner.attempt_id()));
                }
                let proven = Proven {
                    attempt,
                    applied: applied.clone(),
                    before: claimed,
                    intended,
                    projection,
                    binding: inner.intent.bound_audio.clone(),
                    route,
                };
                self.install_change(inner, proven)
            })
            .await;
        let keep =
            |inner: &mut Inner| self.keep_original(inner, attempt, route, REASON_GATE_TIMEOUT);
        let cause = match tried {
            Ok(Some(decided)) | Err(Missed::Decided(decided)) => return decided,
            Ok(None) => {
                stage("applied", "");
                return self.finish_applied(attempt, applied).await;
            }
            Err(Missed::Untouched) => return keep(&mut self.inner.lock()),
            Err(Missed::Unproven) => {
                stage("undo", REASON_GATE_TIMEOUT);
                let undone = self.encode_at(attempt, resize.from, window, true, keep);
                match undone.await {
                    Ok(decided) | Err(Missed::Decided(decided)) => return decided,
                    Err(_) => REASON_GATE_TIMEOUT,
                }
            }
            Err(Missed::Ended) => "program ended before confirmation",
        };
        stage("replace", cause);
        self.rollback(attempt, cause, deadlines, previous, route)
            .await
    }
}
