//! Latest per-input readings share the program tap's existing publication cadence.
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::audio_level::{AudioInputLevel, AUDIO_LEVEL_FLOOR_DB};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

use super::super::{Session, PROGRAM_LEVEL_ELEMENT};
use super::graph::MixGraph;

#[derive(Default)]
struct StreamingLevels {
    /// With the running times its measured interval starts and ends at.
    program: Option<(AudioLevel, Option<(u64, u64)>)>,
    program_delivered: bool,
    inputs: Vec<(String, Option<AudioLevel>)>,
    worker: Option<Weak<AtomicBool>>,
    mix: Option<Weak<Mutex<MixGraph>>>,
}

pub(in crate::engine) struct MeterReadings {
    pub program_delivered: bool,
    pub frame: Option<(AudioLevel, Vec<AudioInputLevel>)>,
    worker: Option<Weak<AtomicBool>>,
    graph: Option<Weak<Mutex<MixGraph>>>,
    pub card: Option<String>,
}

impl MeterReadings {
    pub(in crate::engine) fn measured_by(&self, session: &Session) -> bool {
        // A single-device program has no mix graph, but still has its own bus worker.
        self.worker
            .as_ref()
            .is_some_and(|worker| std::ptr::eq(worker.as_ptr(), Arc::as_ptr(&session.bus_stop)))
            && match (&self.graph, &session.audio_mix) {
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
    pub(in crate::engine) fn configure(&self, session: Option<&Session>) {
        let mix = session.and_then(|session| session.audio_mix.as_ref());
        *self.0.lock() = StreamingLevels {
            program: None,
            program_delivered: false,
            inputs: mix
                .map(|mix| mix.input_ids.iter().map(|id| (id.clone(), None)).collect())
                .unwrap_or_default(),
            worker: session.map(|session| Arc::downgrade(&session.bus_stop)),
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
                Some((start, start.checked_add(duration)?))
            });
            latest.program = Some((level, span));
            latest.program_delivered = true;
        } else if let Some(input) = name
            .strip_prefix("a_in_level_")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| latest.inputs.get_mut(index))
        {
            input.1 = Some(level);
        }
    }

    pub(in crate::engine) fn take(&self) -> MeterReadings {
        let (measured, program_delivered, worker, graph) = {
            let mut latest = self.0.lock();
            // Do not invent a silent entry before an input has produced its first reading.
            let measured = latest.program.as_ref().and_then(|_| {
                latest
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
                    .collect::<Option<Vec<_>>>()
            });
            let measured = measured.and_then(|inputs| {
                let (level, span) = latest.program.take()?;
                Some(((level, inputs), span))
            });
            (
                measured,
                std::mem::take(&mut latest.program_delivered),
                latest.worker.clone(),
                latest.mix.clone(),
            )
        };
        #[cfg(test)]
        if program_delivered || measured.is_some() {
            self.pass_gate();
        }
        // By the level's own interval: a change since then must not lend it another card.
        let card = measured
            .as_ref()
            .and_then(|(_, span)| *span)
            .zip(graph.as_ref().and_then(Weak::upgrade))
            .and_then(|((start, end), graph)| graph.lock().card_between(start, end));
        MeterReadings {
            program_delivered,
            frame: measured.map(|(frame, _)| frame),
            worker,
            graph,
            card,
        }
    }
}
