//! A clock private to the delayed-camera fixture, including late captures. A busy host can
//! keep any one of the camera's threads waiting; time then waits for that thread.
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

/// How long time waits for one packet. What takes longer is a fault, not a busy host.
const PATIENCE: gst::ClockTime = gst::ClockTime::from_mseconds(1000);

glib::wrapper! {
    pub struct FixtureClock(ObjectSubclass<imp::FixtureClock>)
        @extends gst::SystemClock, gst::Clock, gst::Object;
}

impl FixtureClock {
    /// From its first packet on, time runs at most `late` past the sound that passed `pad`.
    pub fn follow(&self, pad: &gst::Pad, late: gst::ClockTime) {
        self.follow_from(gst::ClockTime::MAX, pad, late);
    }

    /// Time also waits for the first packet, whose sound starts at `start`.
    pub fn follow_from(&self, start: gst::ClockTime, pad: &gst::Pad, late: gst::ClockTime) {
        let clock = self.clone();
        let point = {
            let mut elapsed = clock.imp().elapsed.lock();
            let point = elapsed.add_point();
            elapsed.expect_next_by(point, start.saturating_add(late));
            point
        };
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let buffer = info.buffer().unwrap();
            let end = buffer.pts().unwrap() + buffer.duration().unwrap();
            let base = pad.parent_element().unwrap().base_time().unwrap();
            let due = base + super::running_time(pad, end) + late;
            clock.imp().elapsed.lock().expect_next_by(point, due);
            gst::PadProbeReturn::Ok
        });
    }

    /// Whether time ever went on without a packet it had waited for.
    pub fn gave_up(&self) -> bool {
        self.imp().elapsed.lock().gave_up
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FixtureClock {
        pub(super) elapsed: Mutex<Elapsed>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FixtureClock {
        const NAME: &'static str = "CerastreamMixFixtureClock";
        type Type = super::FixtureClock;
        type ParentType = gst::SystemClock;
    }

    impl ObjectImpl for FixtureClock {}
    impl GstObjectImpl for FixtureClock {}
    impl SystemClockImpl for FixtureClock {}

    impl ClockImpl for FixtureClock {
        fn internal_time(&self) -> gst::ClockTime {
            let mut elapsed = self.elapsed.lock();
            elapsed.advance(self.parent_internal_time())
        }
    }
}

#[derive(Default)]
struct Elapsed {
    last: Option<gst::ClockTime>,
    media: gst::ClockTime,
    points: Vec<Point>,
    gave_up: bool,
}

/// A place the camera's packets pass, and how long time has waited for the next one there.
struct Point {
    due: gst::ClockTime,
    waited: gst::ClockTime,
}

impl Elapsed {
    fn add_point(&mut self) -> usize {
        self.points.push(Point {
            due: gst::ClockTime::MAX,
            waited: gst::ClockTime::ZERO,
        });
        self.points.len() - 1
    }

    fn expect_next_by(&mut self, point: usize, due: gst::ClockTime) {
        let waited = gst::ClockTime::ZERO;
        self.points[point] = Point { due, waited };
    }

    fn advance(&mut self, now: gst::ClockTime) -> gst::ClockTime {
        let Some(last) = self.last.replace(now) else {
            self.media = now;
            return now;
        };
        // No task consulted the shared clock in this interval. Advance by
        // at most one synthetic packet, not a burst of already stale PCM.
        let step = now
            .saturating_sub(last)
            .min(gst::ClockTime::from_mseconds(10));
        let awaited = self.points.iter().filter(|point| point.waited < PATIENCE);
        let room = awaited
            .map(|point| point.due.saturating_sub(self.media))
            .min();
        let taken = room.map_or(step, |room| step.min(room));
        self.media += taken;
        for point in &mut self.points {
            if point.due <= self.media {
                point.waited += step - taken;
                self.gave_up |= point.waited >= PATIENCE;
            }
        }
        self.media
    }
}

const fn ms(ms: u64) -> gst::ClockTime {
    gst::ClockTime::from_mseconds(ms)
}

fn started(at: u64) -> Elapsed {
    let mut clock = Elapsed::default();
    clock.advance(ms(at));
    clock
}

#[test]
fn a_shared_pause_does_not_age_the_next_camera_packet() {
    let mut clock = started(4198);
    assert_eq!(clock.advance(ms(4402)), ms(4208));
    assert_eq!(clock.advance(ms(4404)), ms(4210));
    assert_eq!(clock.advance(ms(4412)), ms(4218));
}

/// One of the camera's threads gets no CPU for 100 ms while the others read the clock.
#[test]
fn a_late_camera_thread_does_not_age_its_own_packets() {
    let mut clock = started(4000);
    let (bridge, leg) = (clock.add_point(), clock.add_point());
    clock.expect_next_by(bridge, ms(4025));
    clock.expect_next_by(leg, ms(4110));
    for now in 4001..=4100 {
        clock.advance(ms(now));
    }
    assert_eq!(clock.advance(ms(4101)), ms(4025));
    clock.expect_next_by(bridge, ms(4035));
    assert_eq!(clock.advance(ms(4102)), ms(4026), "no jump afterwards");
    assert!(!clock.gave_up);
}

#[test]
fn a_camera_that_stalls_for_longer_than_a_host_does_goes_stale() {
    let mut clock = started(4010);
    let bridge = clock.add_point();
    clock.expect_next_by(bridge, ms(4025));
    for now in 4011..=5510 {
        clock.advance(ms(now));
    }
    assert_eq!(clock.advance(ms(5510)), ms(4510));
    assert!(clock.gave_up);
}

/// GStreamer sleeps in host time, and must look at the clock again before it returns.
#[test]
fn a_wait_ends_when_the_clock_gets_there_and_not_before() {
    gst::init().unwrap();
    let clock = gst::glib::Object::new::<FixtureClock>();
    let start = clock.time();
    let waited = PATIENCE - ms(50);
    let held = Point { due: start, waited };
    clock.imp().elapsed.lock().points.push(held);
    let end = start + ms(5);
    let (result, _) = clock.new_single_shot_id(end).wait();
    assert_eq!(result, Ok(gst::ClockSuccess::Ok));
    assert!(clock.time() >= end);
    assert!(clock.gave_up(), "the wait must have outlasted the hold");
}
