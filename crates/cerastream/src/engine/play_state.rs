use cerastream_ipc::EngineError;
use gst::prelude::*;
use gstreamer as gst;

#[cfg(test)]
use std::time::{Duration, Instant};

fn prepare(element: &gst::Element, wanted: gst::State) -> Result<(), EngineError> {
    element
        .set_state(wanted)
        .map_err(|e| EngineError::Internal(format!("set {wanted:?}: {e}")))?;
    match element.state(gst::ClockTime::ZERO) {
        (
            Ok(gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll),
            current,
            gst::State::VoidPending,
        ) if current == wanted => Ok(()),
        other => Err(EngineError::Internal(format!(
            "incomplete {wanted:?}: {other:?}"
        ))),
    }
}

pub(super) fn request(
    pipeline: &gst::Element,
    selection: Option<(gst::Element, gst::Pad)>,
    cancel: Option<&cerastream_transport::ReconnectCancel>,
) -> Result<(), EngineError> {
    let check = || {
        if cancel.is_some_and(|c| c.check().is_err()) {
            Err(EngineError::StartCancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    if let Some((switch, pad)) = selection {
        prepare(pipeline, gst::State::Ready)?;
        check()?;
        if switch.parent().as_ref() != Some(pipeline.upcast_ref::<gst::Object>()) {
            return Err(EngineError::Internal(
                "selected switch is not in the program".into(),
            ));
        }
        let selection = super::launch_watch::Selection::begin(&switch, &pad)?;
        // Only the selector crosses its reset. No producer can run in READY.
        prepare(&switch, gst::State::Paused)?;
        selection.apply()?;
        check()?;
    }
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| EngineError::Internal(format!("set PLAYING: {e}")))?;
    Ok(())
}

pub(super) fn settled(
    result: gst::StateChangeSuccess,
    current: gst::State,
    pending: gst::State,
) -> bool {
    matches!(
        (result, current, pending),
        (
            gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll,
            gst::State::Playing,
            gst::State::VoidPending
        )
    )
}

pub(super) fn timeout_error(
    timeout: gst::ClockTime,
    result: gst::StateChangeSuccess,
    current: gst::State,
    pending: gst::State,
) -> EngineError {
    EngineError::Internal(format!(
        "pipeline did not reach PLAYING within {timeout}: result={result:?}, current={current:?}, pending={pending:?}"
    ))
}

#[cfg(test)]
pub(super) fn start(
    pipeline: &gst::Pipeline,
    timeout: gst::ClockTime,
    cancel: Option<&cerastream_transport::ReconnectCancel>,
) -> Result<(), EngineError> {
    let check = || {
        if cancel.is_some_and(|cancel| cancel.check().is_err()) {
            return Err(EngineError::StartCancelled);
        }
        Ok(())
    };
    check()?;
    request(pipeline.upcast_ref(), None, cancel)?;
    let end = Instant::now() + Duration::from_nanos(timeout.nseconds());
    let (result, current, pending) = loop {
        check()?;
        let remaining = end.saturating_duration_since(Instant::now());
        let slice = if cancel.is_some() {
            remaining.min(Duration::from_millis(20))
        } else {
            remaining
        };
        let state = pipeline.state(gst::ClockTime::from_nseconds(slice.as_nanos() as u64));
        if !matches!(state.0, Ok(gst::StateChangeSuccess::Async)) || Instant::now() >= end {
            break state;
        }
    };
    let result = result.map_err(|error| {
        EngineError::Internal(format!("pipeline did not reach PLAYING: {error}"))
    })?;
    if settled(result, current, pending) {
        Ok(())
    } else {
        Err(timeout_error(timeout, result, current, pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(gst::Pipeline);

    impl Fixture {
        fn new(description: &str) -> Self {
            gst::init().unwrap();
            Self(gst::parse::launch(description).unwrap().downcast().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.0.set_state(gst::State::Null).unwrap();
        }
    }

    #[test]
    fn unfinished_async_transition_is_a_bounded_start_failure() {
        let fixture = Fixture::new("appsrc ! appsink");
        let result = start(&fixture.0, gst::ClockTime::from_mseconds(50), None);
        assert!(result.is_err(), "an unprerolled pipeline is not streaming");
        assert_ne!(fixture.0.current_state(), gst::State::Playing);
    }

    #[test]
    fn completed_playing_transition_is_accepted() {
        let fixture = Fixture::new("fakesrc num-buffers=1 ! fakesink sync=false");
        start(&fixture.0, gst::ClockTime::SECOND, None).unwrap();
        assert_eq!(fixture.0.current_state(), gst::State::Playing);
    }

    #[test]
    fn genuine_state_transition_failure_is_preserved() {
        let fixture = Fixture::new("filesrc location=/dev/null/nonexistent ! fakesink");
        assert!(start(&fixture.0, gst::ClockTime::SECOND, None).is_err());
    }
}
