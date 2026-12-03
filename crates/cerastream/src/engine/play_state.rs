use cerastream_ipc::EngineError;
use gst::prelude::*;
use gstreamer as gst;

use std::time::{Duration, Instant};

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
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| EngineError::Internal(format!("set PLAYING: {error}")))?;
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
    match (result, current, pending) {
        (
            gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll,
            gst::State::Playing,
            gst::State::VoidPending,
        ) => Ok(()),
        _ => Err(EngineError::Internal(format!(
            "pipeline did not reach PLAYING within {timeout}: result={result:?}, current={current:?}, pending={pending:?}"
        ))),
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
