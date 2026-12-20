//! A clock private to the delayed-camera fixture, including late captures.
use gst::glib;
use gst::subclass::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

glib::wrapper! {
    pub struct FixtureClock(ObjectSubclass<imp::FixtureClock>)
        @extends gst::SystemClock, gst::Clock, gst::Object;
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FixtureClock {
        elapsed: Mutex<Option<Elapsed>>,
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
            let mut state = self.elapsed.lock();
            let now = self.parent_internal_time();
            state
                .get_or_insert(Elapsed {
                    last: now,
                    media: now,
                })
                .advance(now)
        }
    }
}

struct Elapsed {
    last: gst::ClockTime,
    media: gst::ClockTime,
}

impl Elapsed {
    fn advance(&mut self, now: gst::ClockTime) -> gst::ClockTime {
        // No task consulted the shared clock in this interval. Advance by
        // at most one synthetic packet, not a burst of already stale PCM.
        self.media += now
            .saturating_sub(self.last)
            .min(gst::ClockTime::from_mseconds(10));
        self.last = now;
        self.media
    }
}

#[test]
fn a_shared_pause_does_not_age_the_next_camera_packet() {
    let ms = gst::ClockTime::from_mseconds;
    let mut clock = Elapsed {
        last: ms(4198),
        media: ms(4198),
    };
    assert_eq!(clock.advance(ms(4402)), ms(4208));
    assert_eq!(clock.advance(ms(4404)), ms(4210));
    assert_eq!(clock.advance(ms(4412)), ms(4218));
}
