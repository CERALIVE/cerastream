//! Latest per-input readings share the program tap's existing publication cadence.
use std::sync::Arc;

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::audio_level::{AudioInputLevel, AUDIO_LEVEL_FLOOR_DB};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::PROGRAM_LEVEL_ELEMENT;

#[derive(Default)]
struct StreamingLevels {
    program: Option<AudioLevel>,
    program_delivered: bool,
    inputs: Vec<(String, Option<AudioLevel>)>,
}

pub(crate) struct MeterReadings {
    pub(crate) program_delivered: bool,
    pub(crate) frame: Option<(AudioLevel, Vec<AudioInputLevel>)>,
}

/// Latest-wins handoff from the session bus to the engine's meter tick.
#[derive(Clone, Default)]
pub(crate) struct StreamingLevelTap(Arc<Mutex<StreamingLevels>>);

impl StreamingLevelTap {
    pub(crate) fn configure(&self, input_ids: &[String]) {
        *self.0.lock() = StreamingLevels {
            program: None,
            program_delivered: false,
            inputs: input_ids.iter().map(|id| (id.clone(), None)).collect(),
        };
    }

    pub(crate) fn note_message(&self, message: &gst::MessageRef) {
        let Some(level) = message.structure().and_then(AudioLevel::from_structure) else {
            return;
        };
        let Some(source) = message.src() else { return };
        let name = source.name();
        let mut latest = self.0.lock();
        if name == PROGRAM_LEVEL_ELEMENT {
            latest.program = Some(level);
            latest.program_delivered = true;
        } else if let Some(input) = name
            .strip_prefix("a_in_level_")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| latest.inputs.get_mut(index))
        {
            input.1 = Some(level);
        }
    }

    pub(crate) fn take(&self) -> MeterReadings {
        let mut latest = self.0.lock();
        let mut readings = MeterReadings {
            program_delivered: std::mem::take(&mut latest.program_delivered),
            frame: None,
        };
        if latest.program.is_none() {
            return readings;
        }
        // Do not invent a silent entry before an input has produced its first reading.
        let inputs = latest
            .inputs
            .iter()
            .map(|(id, level)| {
                let level = level.as_ref()?;
                let finite = |db: &f64| {
                    if db.is_finite() {
                        *db
                    } else {
                        AUDIO_LEVEL_FLOOR_DB
                    }
                };
                Some(AudioInputLevel {
                    input_id: id.clone(),
                    channels: u8::try_from(level.rms_db.len().max(level.peak_db.len()))
                        .unwrap_or(u8::MAX),
                    rms_db: level.rms_db.iter().map(finite).collect(),
                    peak_db: level.peak_db.iter().map(finite).collect(),
                })
            })
            .collect::<Option<Vec<_>>>();
        readings.frame = inputs.and_then(|inputs| Some((latest.program.take()?, inputs)));
        readings
    }
}
