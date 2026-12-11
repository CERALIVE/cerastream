use super::{gst, time_for, Capture};

#[path = "adaptive_pair.rs"]
mod adaptive_pair;

const SHIFT_TOLERANCE_NS: u64 = 1;
const PLACEMENT_TOLERANCE_FRAMES: usize = 1;

struct Scenario {
    name: &'static str,
    rate: u64,
    active_rate: Option<i32>,
    packets: Vec<(u64, u64)>,
    flush_before: Option<usize>,
}

struct Trace {
    pcm: Vec<u8>,
    times: Vec<gst::ClockTime>,
    end: gst::ClockTime,
    at_reset: Option<usize>,
    after_reset: Option<usize>,
}

#[test]
fn loss_shifts_only_the_timeline_of_paired_pcm() {
    let cases: Vec<_> = [
        ("startup", 24_000, None, 16, None),
        ("compensated", 48_000, Some(47_952), 2880, None),
        (
            "resampled and compensated",
            24_000,
            Some(47_952),
            1440,
            None,
        ),
        ("back-to-back first output", 24_000, None, 1, None),
        (
            "back-to-back through flush",
            24_000,
            Some(47_952),
            1440,
            Some(2),
        ),
    ]
    .into_iter()
    .map(|(name, rate, active_rate, first, flush_before)| {
        let normal = rate * 60 / 1000;
        let short = if first <= 16 || flush_before.is_some() {
            1
        } else {
            normal
        };
        let (third_loss, fourth_loss) = if flush_before.is_some() {
            (0, rate / 5)
        } else {
            (rate / 5, 0)
        };
        Scenario {
            name,
            rate,
            active_rate,
            packets: [
                (first, 0),
                (short, rate / 5),
                (normal, third_loss),
                (16, fourth_loss),
            ]
            .into_iter()
            .chain([211, normal, normal].into_iter().map(|frames| (frames, 0)))
            .collect(),
            flush_before,
        }
    })
    .collect();
    let mut failures = Vec::new();
    for case in cases {
        let intact = run(&case, false);
        let loss = run(&case, true);
        if case.rate == 48_000 && case.active_rate.is_some() {
            let input_frames: u64 = case.packets.iter().map(|(frames, _)| frames).sum();
            assert!(
                intact.times.len() as u64 > input_frames,
                "the intact control did not exercise non-unity compensation"
            );
        }
        let expected_shift = time_for(
            case.packets.iter().map(|(_, missing)| missing).sum(),
            case.rate,
        );
        let expected_end = intact.end + expected_shift;
        let pcm_equal = intact.pcm == loss.pcm;
        let end_error = loss.end.nseconds().abs_diff(expected_end.nseconds());
        let same_origin = loss.times[0]
            .nseconds()
            .abs_diff(intact.times[0].nseconds())
            <= SHIFT_TOLERANCE_NS;
        if !pcm_equal || end_error > SHIFT_TOLERANCE_NS || !same_origin {
            failures.push(format!(
                "{}: frames {} vs {}, byte equality {pcm_equal}, first {} vs {}, end {} vs expected {expected_end}",
                case.name, loss.pcm.len()/8, intact.pcm.len()/8, loss.times[0], intact.times[0], loss.end,
            ));
        } else if let Err(error) = check_positions(&case, &intact, &loss) {
            failures.push(format!("{}: {error}", case.name));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check_positions(case: &Scenario, intact: &Trace, loss: &Trace) -> Result<(), String> {
    let compare = |index: usize, shift: gst::ClockTime| {
        let expected = intact.times[index] + shift;
        loss.times[index].nseconds().abs_diff(expected.nseconds()) <= SHIFT_TOLERANCE_NS
    };
    if let Some(before) = intact.at_reset {
        let after = intact.after_reset.unwrap();
        if loss.at_reset != Some(before)
            || loss.after_reset != Some(after)
            || !(0..before).all(|i| compare(i, gst::ClockTime::ZERO))
            || !(before..after).all(|i| compare(i, time_for(case.packets[1].1, case.rate)))
        {
            return Err(
                "loss moved pre-reset PCM or did not follow held PCM into the new segment".into(),
            );
        }
        return Ok(());
    }
    let mut input = 0;
    let mut reports = Vec::new();
    for &(frames, missing) in &case.packets {
        if missing != 0 {
            let project =
                |frames, rate| usize::try_from((frames * 48_000 + rate / 2) / rate).unwrap();
            let normalized = project(input, case.rate);
            let projected = project(
                normalized as u64,
                u64::try_from(case.active_rate.unwrap_or(48_000)).unwrap(),
            );
            reports.push((projected, missing));
        }
        input += frames;
    }
    for index in 0..intact.times.len() {
        // Within one frame of a quantized boundary either adjacent shift is valid.
        let sum_at = |position| {
            reports
                .iter()
                .filter(|(at, _)| *at <= position)
                .map(|(_, n)| *n)
                .sum()
        };
        let low = sum_at(index.saturating_sub(PLACEMENT_TOLERANCE_FRAMES));
        let high = sum_at(index + PLACEMENT_TOLERANCE_FRAMES);
        if !compare(index, time_for(low, case.rate)) && !compare(index, time_for(high, case.rate)) {
            return Err(format!("unexpected timestamp at output frame {index}"));
        }
    }
    Ok(())
}

fn run(case: &Scenario, with_loss: bool) -> Trace {
    let capture = Capture::with_compensation(gst::ClockTime::ZERO, case.active_rate);
    capture.caps("F32LE", case.rate);
    let mut offset = 0;
    let mut delivered = 0;
    let mut reported = 0;
    let mut trace = Trace {
        pcm: Vec::new(),
        times: Vec::new(),
        end: gst::ClockTime::ZERO,
        at_reset: None,
        after_reset: None,
    };
    for (index, (frames, missing)) in case.packets.iter().copied().enumerate() {
        let reset = case.flush_before == Some(index);
        if reset {
            trace.collect(&capture);
            trace.at_reset = Some(trace.times.len());
            capture.event(gst::event::FlushStart::new());
            capture.event(gst::event::FlushStop::new(false));
            capture.segment(time_for(delivered, case.rate));
            offset = case.rate * 4;
        }
        let missing = if with_loss && !reset { missing } else { 0 };
        offset += missing;
        reported += missing;
        let pts = time_for(delivered + reported, case.rate);
        let duration = time_for(delivered + reported + frames, case.rate) - pts;
        let bytes = (delivered..delivered + frames)
            .flat_map(|frame| {
                let sample = ((frame % 89) as f32 - 44.0) / 64.0;
                [sample, -sample].into_iter().flat_map(f32::to_le_bytes)
            })
            .collect();
        capture.push_pcm(pts, offset, bytes, duration, missing != 0 || reset);
        if index == 0 && frames <= 16 {
            assert!(
                capture.pcm.try_recv().is_err(),
                "the first short packet must still be held when loss is reported"
            );
        }
        offset += frames;
        delivered += frames;
        if reset {
            trace.collect(&capture);
            trace.after_reset = Some(trace.times.len());
        }
    }
    capture.event(gst::event::Eos::new());
    trace.collect(&capture);
    assert!(!trace.pcm.is_empty(), "no PCM reached the adapter output");
    trace
}

impl Trace {
    fn collect(&mut self, capture: &Capture) {
        for buffer in capture.pcm.try_iter().filter(|buffer| buffer.size() != 0) {
            let pts = buffer.pts().unwrap();
            let bytes = buffer.map_readable().unwrap();
            for index in 0..u64::try_from(bytes.as_slice().len() / 8).unwrap() {
                self.times.push(pts + time_for(index, 48_000));
            }
            self.pcm.extend_from_slice(bytes.as_slice());
            self.end = pts + buffer.duration().unwrap();
        }
    }
}
