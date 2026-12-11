use gst::prelude::MulDiv;
use gstreamer as gst;

#[derive(Clone, Copy)]
struct Delivery {
    wall: gst::ClockTime,
    clean: gst::ClockTime,
    media: gst::ClockTime,
}

#[derive(Default)]
pub(super) struct DeliveryClock {
    first: Option<Delivery>,
    last: Option<Delivery>,
}

impl DeliveryClock {
    pub(super) fn reset_cadence(&mut self) {
        // A new capture epoch discards the cadence estimate, not time already removed.
        self.first = None;
    }

    pub(super) fn observe(&mut self, wall: gst::ClockTime, packet: gst::ClockTime, loss: bool) {
        let clean = match (loss, self.last, self.first) {
            (true, Some(last), first) => {
                // Reject the entire contaminated interval. Estimate only the time
                // for the delivered packet from the preceding clean cadence.
                let packet = first
                    .and_then(|first| {
                        let media = last.media.saturating_sub(first.media).nseconds();
                        if media == 0 {
                            return None;
                        }
                        packet
                            .mul_div_round(last.clean.saturating_sub(first.clean).nseconds(), media)
                    })
                    .unwrap_or(packet);
                last.clean.saturating_add(packet)
            }
            _ => self.translate(wall),
        };
        let media = self
            .last
            .map_or(packet, |last| last.media.saturating_add(packet));
        let delivery = Delivery { wall, clean, media };
        self.first.get_or_insert(delivery);
        self.last = Some(delivery);
    }

    pub(super) fn translate(&self, now: gst::ClockTime) -> gst::ClockTime {
        let Some(last) = self.last else { return now };
        if now >= last.wall {
            last.clean.saturating_add(now - last.wall)
        } else {
            last.clean.saturating_sub(last.wall - now)
        }
    }
}
