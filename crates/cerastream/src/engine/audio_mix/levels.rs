//! Latest per-input readings share the program tap's existing publication cadence.
use std::sync::{Arc, Weak};

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::audio_level::{AudioInputLevel, AUDIO_LEVEL_FLOOR_DB};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::PROGRAM_LEVEL_ELEMENT;
use super::graph::MixGraph;
use super::ProgramAudioMix;

#[derive(Default)]
struct StreamingLevels {
    /// With the running times its measured interval starts and ends at.
    program: Option<(AudioLevel, Option<(u64, u64)>)>,
    inputs: Vec<(String, Option<AudioLevel>)>,
    mix: Option<Weak<Mutex<MixGraph>>>,
}

/// One program level with what the graph that measured it knows about it.
pub(in crate::engine) struct ProgramReading {
    pub level: AudioLevel,
    pub inputs: Vec<AudioInputLevel>,
    /// The mix that measured it, or none for a single-device program.
    graph: Option<Weak<Mutex<MixGraph>>>,
    /// The card of that mix's first leg, when it alone carried the whole level.
    pub card: Option<String>,
}

impl ProgramReading {
    /// Whether a program running `mix` (or, without one, a single device) measured this.
    pub(in crate::engine) fn measured_by(&self, mix: Option<&ProgramAudioMix>) -> bool {
        match (&self.graph, mix) {
            (Some(graph), Some(mix)) => std::ptr::eq(graph.as_ptr(), Arc::as_ptr(&mix.graph)),
            (None, None) => true,
            _ => false,
        }
    }
}

/// Reports that a meter tick reached its gate, and lets it go on.
#[cfg(test)]
type ReadGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

/// Latest-wins handoff from the session bus to the engine's meter tick.
#[derive(Clone, Default)]
pub(crate) struct StreamingLevelTap(
    Arc<Mutex<StreamingLevels>>,
    #[cfg(test)] Arc<Mutex<Option<ReadGate>>>,
);

impl StreamingLevelTap {
    /// Holds the next meter tick between its level and its card.
    #[cfg(test)]
    pub(crate) fn gate_next_read(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        *self.1.lock() = Some((entered_tx, resume_rx));
        (entered, resume)
    }

    #[cfg(test)]
    fn pass_gate(&self) {
        let gate = self.1.lock().take();
        if let Some((entered, resume)) = gate {
            let _ = entered.send(());
            let _ = resume.recv_timeout(std::time::Duration::from_secs(20));
        }
    }

    /// Take levels from a new graph, forgetting the previous one's.
    pub(in crate::engine) fn configure(&self, mix: Option<&ProgramAudioMix>) {
        *self.0.lock() = StreamingLevels {
            program: None,
            inputs: mix
                .map(|mix| mix.input_ids.iter().map(|id| (id.clone(), None)).collect())
                .unwrap_or_default(),
            mix: mix.map(|mix| Arc::downgrade(&mix.graph)),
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
            let span = message.structure().and_then(|structure| {
                let start: u64 = structure.get("running-time").ok()?;
                let duration: u64 = structure.get("duration").ok()?;
                Some((start, start + duration))
            });
            latest.program = Some((level, span));
        } else if let Some(input) = name
            .strip_prefix("a_in_level_")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| latest.inputs.get_mut(index))
        {
            input.1 = Some(level);
        }
    }

    pub(in crate::engine) fn take(&self) -> Option<ProgramReading> {
        let (level, span, inputs, mix) = {
            let mut latest = self.0.lock();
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
                .collect::<Option<Vec<_>>>()?;
            let (level, span) = latest.program.take()?;
            (level, span, inputs, latest.mix.clone())
        };
        #[cfg(test)]
        self.pass_gate();
        // By the level's own interval: a change since then must not lend it another card.
        let card = mix
            .as_ref()
            .and_then(Weak::upgrade)
            .zip(span)
            .and_then(|(graph, (start, end))| graph.lock().card_between(start, end));
        Some(ProgramReading {
            level,
            inputs,
            graph: mix,
            card,
        })
    }
}
