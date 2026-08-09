//! Live (GStreamer-backed) halves of the idle preview: the realized capture
//! pipeline and its sidecar fMP4 muxer.
//!
//! Split out of [`super`] so the pure `GraphSpec` surgery stays readable and the
//! module stays inside the pure-LOC bound. Everything here needs a real
//! `gst::Pipeline`, so the whole module is behind the `gst` feature.

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::graph::spec::GraphSpec;
use crate::graph::{GraphError, RealizedGraph};

/// The result of bringing the idle pipeline to PLAYING with a bounded wait —
/// enough to distinguish a capture that opened from a device that is held
/// (V4L2 `EBUSY`) or otherwise failed, so the engine can surface a typed
/// failure to the preview client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayOutcome {
    /// Reached (or is asynchronously prerolling toward) PLAYING with no error.
    Playing,
    /// The capture device is held elsewhere — a V4L2 `Busy` resource error.
    Busy,
    /// The pipeline errored for any other reason (missing element, caps, …).
    Failed,
}

/// A realized, self-contained idle-preview pipeline. Built on demand when a
/// preview client connects to an idle engine, torn down when the last consumer
/// leaves or a stream session claims the capture device. It optionally owns a
/// sidecar [`IdleMseMuxer`] fed by its WebCodecs appsink, whose lifetime is
/// tied to this pipeline (torn down together).
pub struct IdlePreviewPipeline {
    realized: RealizedGraph,
    mse_muxer: Option<IdleMseMuxer>,
}

impl IdlePreviewPipeline {
    /// Realize `spec` (built by [`super::build_idle_preview_spec`]) into a live
    /// pipeline. Does not start it — the caller attaches the appsink to the
    /// preview publisher first, then calls [`IdlePreviewPipeline::play`].
    ///
    /// # Errors
    /// Propagates [`GraphError`] from realization (missing element, build,
    /// caps, or link failure).
    pub fn realize(spec: &GraphSpec) -> Result<Self, GraphError> {
        Ok(Self {
            realized: RealizedGraph::realize(spec)?,
            mse_muxer: None,
        })
    }

    /// Attach the sidecar MSE muxer whose lifetime this pipeline owns.
    pub fn set_mse_muxer(&mut self, muxer: IdleMseMuxer) {
        self.mse_muxer = Some(muxer);
    }

    /// The underlying pipeline (state introspection / teardown checks).
    #[must_use]
    pub fn pipeline(&self) -> &gst::Pipeline {
        self.realized.pipeline()
    }

    /// The pipeline's `appsink` (the preview publisher pumps from it). `None`
    /// only if the spec somehow lacks the ProgramSink appsink — a build bug.
    #[must_use]
    pub fn sink(&self) -> Option<gst_app::AppSink> {
        self.realized
            .program_sink()
            .and_then(|h| h.element().clone().dynamic_cast::<gst_app::AppSink>().ok())
    }

    /// Bring the pipeline to PLAYING. Non-blocking (does not wait for the state
    /// transition to complete); a source that never pre-rolls simply produces
    /// no frames and the client's media watchdog surfaces that.
    ///
    /// # Errors
    /// [`gst::StateChangeError`] if the state change is rejected outright.
    pub fn play(&self) -> Result<(), gst::StateChangeError> {
        self.realized.pipeline().set_state(gst::State::Playing)?;
        Ok(())
    }

    /// Bring the pipeline to PLAYING and classify the outcome within `timeout`.
    /// A confirmed PLAYING (or an async preroll with no error posted) is
    /// [`PlayOutcome::Playing`]; a V4L2 `Busy` bus error is
    /// [`PlayOutcome::Busy`]; any other error is [`PlayOutcome::Failed`]. The
    /// bounded wait only lengthens how long we watch for an async open error —
    /// a slow-prerolling capture still resolves to `Playing`, preserving the
    /// non-blocking [`play`](Self::play) contract.
    #[must_use]
    pub fn play_bounded(&self, timeout: Duration) -> PlayOutcome {
        let pipeline = self.realized.pipeline();
        let set = pipeline.set_state(gst::State::Playing);
        let clock =
            gst::ClockTime::from_nseconds(u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX));
        let (res, current, _pending) = pipeline.state(clock);
        if set.is_ok() && res.is_ok() && current == gst::State::Playing {
            return PlayOutcome::Playing;
        }
        if let Some(outcome) = self.first_bus_error() {
            return outcome;
        }
        // No error posted and not yet confirmed PLAYING: an async preroll in
        // flight — treat as Playing (a capture that never prerolls surfaces
        // later via the client media watchdog, like `play`).
        if set.is_ok() {
            PlayOutcome::Playing
        } else {
            PlayOutcome::Failed
        }
    }

    /// Drain the pipeline bus for the first error and classify it (V4L2 `Busy`
    /// vs any other failure). `None` when no error is queued.
    fn first_bus_error(&self) -> Option<PlayOutcome> {
        let bus = self.realized.pipeline().bus()?;
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                if err.error().kind::<gst::ResourceError>() == Some(gst::ResourceError::Busy) {
                    return Some(PlayOutcome::Busy);
                }
                return Some(PlayOutcome::Failed);
            }
        }
        None
    }

    /// Return the pipeline to NULL, releasing the capture device. Idempotent.
    /// Also tears down the sidecar MSE muxer so no orphan pipeline survives.
    pub fn stop(&self) {
        if let Some(muxer) = &self.mse_muxer {
            muxer.stop();
        }
        let _ = self.realized.pipeline().set_state(gst::State::Null);
    }

    /// Suspend the pipeline to NULL with a bounded join, returning `true` only
    /// if it reached NULL (device released) within `timeout`. The NULL
    /// transition can block on a wedged v4l2 close, so it runs on a scratch
    /// thread joined with a deadline — on timeout the engine fails the capture
    /// handoff closed rather than racing the program graph into an `EBUSY`
    /// (Todo 10 item 6: bounded-NULL fail-closed).
    ///
    /// Also the DROP path: a discarded pipeline whose device vanished must not block
    /// the engine's supervision thread; a timed-out scratch thread still reaches NULL.
    #[must_use]
    pub fn stop_bounded(&self, timeout: Duration) -> bool {
        if let Some(muxer) = &self.mse_muxer {
            muxer.stop();
        }
        let pipeline = self.realized.pipeline().clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let reached = pipeline.set_state(gst::State::Null).is_ok()
                && pipeline.current_state() == gst::State::Null;
            let _ = tx.send(reached);
        });
        matches!(rx.recv_timeout(timeout), Ok(true))
    }
}

impl Drop for IdlePreviewPipeline {
    fn drop(&mut self) {
        let _ = self.stop_bounded(Duration::from_secs(3));
    }
}

/// A standalone, non-live fragmented-MP4 muxer pipeline
/// (`appsrc → h264parse → mp4mux → appsink`, [`super::mse_muxer_spec`]). It is
/// fed the Annex-B access units the capture pipeline's WebCodecs appsink
/// emits and produces the fMP4 an MSE `SourceBuffer` consumes. Running it as a
/// separate pipeline keeps the fMP4 muxer's fragment buffering and aggregator
/// startup off the live capture path.
pub struct IdleMseMuxer {
    realized: RealizedGraph,
    src: gst_app::AppSrc,
}

impl IdleMseMuxer {
    /// Realize and START the muxer pipeline. It is non-live, so it reaches
    /// PLAYING immediately and processes each pushed access unit on demand.
    ///
    /// # Errors
    /// Propagates [`GraphError`] from realization, or returns
    /// [`GraphError::MissingElement`] if the `appsrc` is not present.
    pub fn start(spec: &GraphSpec) -> Result<Self, GraphError> {
        let realized = RealizedGraph::realize(spec)?;
        let src = realized
            .pipeline()
            .by_name("mse_src")
            .and_then(|e| e.dynamic_cast::<gst_app::AppSrc>().ok())
            .ok_or_else(|| GraphError::MissingElement("appsrc".to_string()))?;
        realized
            .pipeline()
            .set_state(gst::State::Playing)
            .map_err(|_| GraphError::MissingElement("mp4mux".to_string()))?;
        Ok(Self { realized, src })
    }

    /// The muxer's fMP4 `appsink` — the publisher pumps its byte stream to
    /// MSE-tier consumers.
    #[must_use]
    pub fn sink(&self) -> Option<gst_app::AppSink> {
        self.realized
            .pipeline()
            .by_name("mse_appsink")
            .and_then(|e| e.dynamic_cast::<gst_app::AppSink>().ok())
    }

    /// A clone of the muxer's `appsrc` — the capture pipeline's WebCodecs
    /// appsink callback pushes Annex-B access units into it.
    #[must_use]
    pub fn src(&self) -> gst_app::AppSrc {
        self.src.clone()
    }

    /// Return the muxer pipeline to NULL. Idempotent.
    pub fn stop(&self) {
        let _ = self.src.end_of_stream();
        let _ = self.realized.pipeline().set_state(gst::State::Null);
    }
}

impl Drop for IdleMseMuxer {
    fn drop(&mut self) {
        self.stop();
    }
}
