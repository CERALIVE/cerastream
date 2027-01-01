//! What viewers get, read from the pictures that go into the encoder of the program.
//!
//! Each simulated camera draws its own number and a running count into its pictures. So a test sees which camera
//! a picture is from and how old it is, wherever it ends up: as the whole picture or in the box of a layout. A
//! tracer finds every encoder as it is made, so no picture is missed while the engine changes its pipeline.
//!
//! [`expect`] says what the cameras that work can give. From then on the picture may only get better, and the
//! first one that is wrong is kept, whatever comes after it.

use super::super::super::recorded_camera::{Marks, Recording};
use super::*;
use crate::engine::composition::DRAWS_ALONE;
use crate::engine::encode::VIDEO_COMPOSITOR_NAME;
use crate::engine::hardware::VIDEO_SWITCH_NAME;
use gstreamer::glib;
use gstreamer_base::{self as gst_base, prelude::*};
use gstreamer_video::{self as gst_video, prelude::*};
use std::fmt;

const NAMES: [&str; 3] = ["front", "rear", "third"];
/// A camera counts its pictures up to this number, and starts again. That takes two seconds, and the queue in
/// front of the encoder holds one.
const COUNTS: usize = 64;
/// The number and the count are in the left half of the picture, which the box of a layout leaves free.
const COLUMNS: usize = 4;
const ROWS: usize = 3;
const DARK: u8 = 90;
const BRIGHT: u8 = 200;
/// Darker than anything a camera sends.
const BLACK: u8 = 45;
/// The box of a layout. GStreamer's own compositor knows no presets, and would draw one camera over the other.
fn inset_box() -> [(&'static str, i32); 4] {
    // Before the inset draws, its background must be outside the main mark.
    let x = if WIDE.load(Ordering::SeqCst) {
        960
    } else {
        640
    };
    [("xpos", x), ("ypos", 0), ("width", 160), ("height", 90)]
}
static WIDE: AtomicBool = AtomicBool::new(false);
/// A picture repeats when a slower camera is on air, but never that often while its camera sends new ones.
pub(super) const REPEATS: usize = 10;

/// The pictures that each camera has sent, over all the times it was opened.
static SENT: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
type Drawn = (usize, (u32, u32), Vec<gst::Buffer>);
static DRAWN: parking_lot::Mutex<Vec<Drawn>> = parking_lot::Mutex::new(Vec::new());
static WATCH: parking_lot::Mutex<Watch> = parking_lot::Mutex::new(Watch::new());
static NEWS: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// What viewers see: the camera that fills the picture, and the one in the box. Without both it is black.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Look {
    pub(super) main: Option<usize>,
    pub(super) inset: Option<usize>,
}

impl Look {
    pub(super) const BLACK: Self = Self {
        main: None,
        inset: None,
    };

    pub(super) const fn one(at: usize) -> Self {
        Self {
            main: Some(at),
            inset: None,
        }
    }
}

impl fmt::Display for Look {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        to.write_str(self.main.map_or("black", |at| NAMES[at]))?;
        self.inset
            .map_or(Ok(()), |at| write!(to, " with {} in the box", NAMES[at]))
    }
}

#[derive(Clone, Copy)]
struct Last {
    number: usize,
    /// How many pictures the camera had sent when this one first went out.
    sent: usize,
    times: usize,
}

struct Watch {
    shown: Option<Look>,
    /// What was on air before the last event. Pictures of it can still be on their way.
    before: Option<Look>,
    /// What may be on air, and how good that is.
    now: Vec<(u8, Look)>,
    reached: Option<u8>,
    last: [Option<Last>; 3],
    pictures: usize,
    /// How many black pictures may still come between those of a camera.
    black: usize,
    wrong: Option<String>,
}

impl Watch {
    const fn new() -> Self {
        Self {
            shown: None,
            before: None,
            now: Vec::new(),
            reached: None,
            last: [None; 3],
            pictures: 0,
            black: 0,
            wrong: None,
        }
    }

    fn rank(&self, look: Option<Look>) -> Option<u8> {
        let mut now = self.now.iter();
        now.find(|(_, own)| Some(*own) == look)
            .map(|(rank, _)| *rank)
    }

    /// The picture is the next one, not an older one or the same one again.
    fn counts(&mut self, at: usize, count: usize) -> Result<(), String> {
        let sent = SENT[at].load(Ordering::SeqCst);
        // The newest picture with that count.
        let number = (sent + COUNTS - 1 - count) / COUNTS * COUNTS + count - COUNTS;
        let name = NAMES[at];
        match &mut self.last[at] {
            Some(last) if last.number % COUNTS == count => {
                last.times += 1;
                if last.times > REPEATS && sent > last.sent + REPEATS {
                    return Err(format!("the picture of {name} does not move"));
                }
            }
            Some(last) if number < last.number => {
                return Err(format!(
                    "picture {number} of {name} is sent after {}",
                    last.number
                ));
            }
            last => {
                *last = Some(Last {
                    number,
                    sent,
                    times: 1,
                });
            }
        }
        Ok(())
    }

    fn judge(&mut self, look: Look) -> Result<(), String> {
        if look == Look::BLACK && self.black > 0 {
            self.black -= 1;
            return Ok(());
        }
        let last = self.shown.replace(look);
        let Some(rank) = self.rank(Some(look)) else {
            if self.before == Some(look) {
                return Ok(());
            }
            let all: Vec<_> = self.now.iter().map(|(_, own)| own.to_string()).collect();
            return Err(format!("viewers see {look}, not {}", all.join(" or ")));
        };
        self.before = None;
        let worse = self.reached.is_some_and(|reached| rank < reached);
        // Two backups are as good as each other, but one that works stays.
        let swapped = self.reached == Some(rank) && last != Some(look);
        if worse || swapped {
            let last = last.map(|own| own.to_string()).unwrap_or_default();
            return Err(format!("viewers see {look} after {last}, which works"));
        }
        self.reached = Some(rank);
        Ok(())
    }

    /// The main camera of a layout is on air without the box. That is right until the box has its first picture,
    /// and for the last ones of a pipeline that is being closed.
    fn has_no_box_yet(&self, look: Look) -> bool {
        let mut now = self.now.iter();
        now.any(|(_, own)| own.inset.is_some() && own.main == look.main) && look.inset.is_none()
    }

    fn sees(&mut self, main: Mark, inset: Option<Mark>, needs_a_box: bool) {
        self.pictures += 1;
        if self.wrong.is_some() {
            return;
        }
        let mut cameras = [None; 2];
        for (own, mark) in cameras.iter_mut().zip([Some(main), inset]) {
            match mark {
                Some(Mark::Camera(at, count)) => {
                    *own = Some(at);
                    if let Err(error) = self.counts(at, count) {
                        self.wrong = Some(error);
                        return;
                    }
                }
                Some(Mark::Unreadable | Mark::Plain | Mark::Background) => {
                    self.wrong = Some("viewers see a picture that no camera sent".into());
                    return;
                }
                Some(Mark::Black) | None => {}
            }
        }
        let [main, inset] = cameras;
        let look = Look { main, inset };
        if needs_a_box || !self.has_no_box_yet(look) {
            self.wrong = self.judge(look).err();
        }
    }
}

/// From now on, `now` is what viewers may see, each with how good it is.
pub(super) fn expect(now: Vec<(u8, Look)>) {
    let mut watch = WATCH.lock();
    watch.now = now;
    watch.reached = watch.rank(watch.shown);
    watch.before = watch.shown.filter(|_| watch.reached.is_none());
}

pub(super) fn forget() {
    let mut watch = WATCH.lock();
    *watch = Watch::new();
}

/// As [`expect`], without what viewers have seen before.
pub(super) fn expect_anew(now: Vec<(u8, Look)>) {
    *WATCH.lock() = Watch {
        now,
        ..Watch::new()
    };
}

/// Viewers may see that many black pictures from now on, besides what is expected. How many of those that
/// were allowed before did not come.
pub(super) fn allow_black(pictures: usize) -> usize {
    std::mem::replace(&mut WATCH.lock().black, pictures)
}

pub(super) fn none_was_wrong() -> Result<(), String> {
    WATCH.lock().wrong.clone().map_or(Ok(()), Err)
}

/// Viewers see `look`, in pictures that its cameras send from now on.
pub(super) async fn arrives(look: Look) -> Result<(), String> {
    let since = SENT.each_ref().map(|sent| sent.load(Ordering::SeqCst));
    let first = WATCH.lock().pictures;
    let there = || {
        let watch = WATCH.lock();
        if let Some(wrong) = &watch.wrong {
            return Some(Err(wrong.clone()));
        }
        let mut cameras = [look.main, look.inset].into_iter().flatten();
        let new = cameras.all(|at| watch.last[at].is_some_and(|last| last.number >= since[at]));
        (new && watch.pictures > first && watch.shown == Some(look)).then_some(Ok(()))
    };
    let arrival = async {
        loop {
            let news = NEWS.notified();
            tokio::pin!(news);
            // From here on none is missed.
            news.as_mut().enable();
            if let Some(result) = there() {
                return result;
            }
            news.await;
        }
    };
    let limit = Duration::from_secs(5);
    tokio::time::timeout(limit, arrival)
        .await
        .unwrap_or_else(|_| {
            let shown = WATCH.lock().shown.map(|own| own.to_string());
            let shown = shown.unwrap_or_else(|| "nothing".into());
            Err(format!("no new picture of {look} arrives, but {shown}"))
        })
}

/// What one camera, or none, left in a part of a picture.
enum Mark {
    Background,
    Black,
    /// The half of a picture without a number, as in the box of a layout that has no camera for it.
    Plain,
    Camera(usize, usize),
    Unreadable,
}

/// The number of a camera and the count of its picture, with four more bits that prove it.
const fn mark(at: usize, count: usize) -> usize {
    let own = (at + 1) | (count << 2);
    own | ((!(own ^ (own >> 4)) & 15) << 8)
}

fn drawn(info: &gst_video::VideoInfo, mark: usize) -> gst::Buffer {
    draw_pair(info, mark, None)
}

fn draw_pair(info: &gst_video::VideoInfo, mark: usize, high: Option<usize>) -> gst::Buffer {
    let mut buffer = gst::Buffer::with_size(info.size()).unwrap();
    let (width, height) = (info.width() as usize, info.height() as usize);
    let mut frame =
        gst_video::VideoFrameRef::from_buffer_ref_writable(buffer.get_mut().unwrap(), info)
            .unwrap();
    let stride = frame.plane_stride()[0] as usize;
    let lines = frame.plane_data_mut(0).unwrap().chunks_mut(stride);
    for (y, line) in lines.take(height).enumerate() {
        line.fill(DARK.midpoint(BRIGHT));
        let block = width / 2 / COLUMNS;
        for (column, dots) in line.chunks_mut(block).take(COLUMNS).enumerate() {
            let bit = mark >> (y * ROWS / height * COLUMNS + column) & 1;
            dots.fill(if bit == 1 { BRIGHT } else { DARK });
        }
        if let Some(high) = high {
            for (column, dots) in line[width / 2..width].chunks_mut(block).enumerate() {
                let bit = high >> (y * ROWS / height * COLUMNS + column) & 1;
                dots.fill(if bit == 1 { BRIGHT } else { DARK });
            }
            // The box of a layout covers this corner. Until it has a picture it must look empty.
            if y < 90 {
                line[width / 2..][..160].fill(DARK.midpoint(BRIGHT));
            }
        }
    }
    for plane in [1, 2] {
        frame.plane_data_mut(plane).unwrap().fill(128);
    }
    drop(frame);
    buffer
}

fn read(
    frame: &gst_video::VideoFrameRef<&gst::BufferRef>,
    [left, top, width, height]: [i32; 4],
) -> Mark {
    let stride = frame.plane_stride()[0] as usize;
    let Ok(dots) = frame.plane_data(0) else {
        return Mark::Unreadable;
    };
    let [left, top, width, height] = [left, top, width, height].map(|own| own as usize);
    let plain = DARK.midpoint(BRIGHT);
    let (mut own, mut black, mut unmarked, mut white) = (0, 0, 0, 0);
    for block in 0..ROWS * COLUMNS {
        let x = left + (2 * (block % COLUMNS) + 1) * width / (4 * COLUMNS);
        let y = top + (2 * (block / COLUMNS) + 1) * height / (2 * ROWS);
        let Some(dot) = dots.get(y * stride + x) else {
            return Mark::Unreadable;
        };
        white += usize::from(*dot > 220);
        black += usize::from(*dot < BLACK);
        unmarked += usize::from(dot.abs_diff(plain) < 20);
        own |= usize::from(*dot > plain) << block;
    }
    let (at, count) = (own & 3, (own >> 2) & 63);
    if white == ROWS * COLUMNS {
        return Mark::Background;
    }
    match (black, unmarked) {
        (0, 0) if at > 0 && own == mark(at - 1, count) => Mark::Camera(at - 1, count),
        (12, _) => Mark::Black,
        (_, 12) => Mark::Plain,
        _ => Mark::Unreadable,
    }
}

/// The board's compositor sends nothing while it has no picture of the main camera. GStreamer's own one would
/// draw the box on its background. Use white for that background so black video still reaches the check.
fn has_a_main_camera(pad: &gst::Pad, buffer: &gst::BufferRef) -> Option<bool> {
    let caps = pad.current_caps()?;
    let info = gst_video::VideoInfo::from_caps(&caps).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let whole = [0, 0, info.width() as i32, info.height() as i32];
    Some(!matches!(read(&frame, whole), Mark::Background))
}

/// What `inset-alone` of the board's compositor does, decided anew for each picture: without a main camera to
/// draw, the inset fills it. Not before the first picture of a main camera, and not once that one ends.
/// The answer is whether this one is such a picture.
fn draws_the_inset_alone(compositor: &gst::Element, had_a_main_camera: &AtomicBool) -> bool {
    let has_one = |pad: &gst::Pad| {
        let own = pad.downcast_ref::<gst_base::AggregatorPad>().unwrap();
        let from = compositor.downcast_ref::<gst_base::Aggregator>().unwrap();
        from.peek_next_sample(own).is_some() && own.property::<f64>("alpha") > 0.0
    };
    let [main, inset] = ["sink_0", "sink_1"].map(|name| compositor.static_pad(name));
    let draws_main = main.as_ref().is_some_and(has_one);
    let ends = main.is_some_and(|pad| pad.downcast::<gst_base::AggregatorPad>().unwrap().is_eos());
    let had_one = had_a_main_camera.fetch_or(draws_main, Ordering::SeqCst);
    let Some(inset) = inset else { return false };
    let alone = had_one && !draws_main && !ends && has_one(&inset);
    let caps = compositor
        .static_pad("src")
        .and_then(|pad| pad.current_caps());
    let whole = caps.and_then(|caps| gst_video::VideoInfo::from_caps(&caps).ok());
    let place = match whole.filter(|_| alone) {
        Some(whole) => [0, 0, whole.width() as i32, whole.height() as i32],
        None => inset_box().map(|(_, value)| value),
    };
    for ((name, _), value) in inset_box().into_iter().zip(place) {
        inset.set_property(name, value);
    }
    alone
}

/// A picture goes into an encoder. Those that only try out an encoder have no compositor and no switch.
/// `boxed` is whether this one has had a layout with its box.
fn goes_out(pad: &gst::Pad, buffer: &gst::BufferRef, boxed: &AtomicBool) -> Option<()> {
    let bin = pad
        .parent_element()?
        .parent()?
        .downcast::<gst::Bin>()
        .ok()?;
    let compositor = bin.by_name(VIDEO_COMPOSITOR_NAME);
    if compositor.is_none() && bin.by_name(VIDEO_SWITCH_NAME).is_none() {
        return None;
    }
    // One camera fills it, as without a layout.
    let compositor = compositor.filter(|_| !buffer.flags().contains(gst::BufferFlags::MARKER));
    let frame_info = || gst_video::VideoInfo::from_caps(pad.current_caps()?.as_ref()).ok();
    let info = frame_info();
    let frame = info
        .as_ref()
        .and_then(|info| gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, info).ok());
    let (Some(info), Some(frame)) = (info.as_ref(), frame) else {
        WATCH
            .lock()
            .wrong
            .get_or_insert_with(|| "cannot read the picture going into the encoder".into());
        NEWS.notify_waiters();
        return None;
    };
    let whole = [0, 0, info.width() as i32, info.height() as i32];
    let is_layout = compositor.is_some();
    let inset = compositor.and_then(|own| own.static_pad("sink_1"));
    let closes = inset
        .as_ref()
        .is_some_and(|pad| pad.pad_flags().contains(gst::PadFlags::EOS));
    // Sample the fixture's fixed box, not four live properties of a pad
    // that may still have the compositor's -1 size while it is attaching.
    let inset = inset.map(|_| read(&frame, inset_box().map(|(_, value)| value)));
    let inset = inset.filter(|own| !matches!(own, Mark::Plain));
    let is_drawn = inset.is_some() || !is_layout;
    let was_drawn = boxed.fetch_or(is_drawn, Ordering::SeqCst);
    let needs_a_box = is_drawn || was_drawn && !closes;
    WATCH.lock().sees(read(&frame, whole), inset, needs_a_box);
    NEWS.notify_waiters();
    Some(())
}

mod tracer {
    use super::*;

    #[derive(Default)]
    pub struct Watcher;

    #[glib::object_subclass]
    impl ObjectSubclass for Watcher {
        const NAME: &'static str = "CerastreamPictureWatcher";
        type Type = super::Watcher;
        type ParentType = gst::Tracer;
    }
    impl ObjectImpl for Watcher {
        fn constructed(&self) {
            self.parent_constructed();
            self.register_hook(TracerHook::ElementNew);
            self.register_hook(TracerHook::ElementAddPad);
        }
    }
    impl GstObjectImpl for Watcher {}
    impl TracerImpl for Watcher {
        fn element_new(&self, _: u64, element: &gst::Element) {
            match element.type_().name() {
                "GstCompositor" => {
                    element.set_property_from_str("background", "white");
                    let pad = element
                        .static_pad("src")
                        .expect("a compositor has a source");
                    let alone = std::sync::Arc::new(AtomicBool::new(false));
                    if DRAWS_ALONE.load(Ordering::SeqCst) {
                        let (alone, had_a_main_camera) = (alone.clone(), AtomicBool::new(false));
                        element.set_property("emit-signals", true);
                        element.connect("samples-selected", false, move |args| {
                            let own = args[0].get::<gst::Element>().unwrap();
                            let now = draws_the_inset_alone(&own, &had_a_main_camera);
                            alone.store(now, Ordering::SeqCst);
                            None
                        });
                    }
                    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                        let buffer = info.buffer_mut().unwrap();
                        if alone.load(Ordering::SeqCst) {
                            let buffer = buffer.make_mut();
                            buffer.set_flags(gst::BufferFlags::MARKER);
                        } else if has_a_main_camera(pad, buffer) == Some(false) {
                            return gst::PadProbeReturn::Drop;
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
                "GstX264Enc" => {
                    let pad = element.static_pad("sink").expect("an encoder has a sink");
                    let boxed = AtomicBool::new(false);
                    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                        if let Some(buffer) = info.buffer() {
                            goes_out(pad, buffer, &boxed);
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
                _ => {}
            }
        }

        fn element_add_pad(&self, _: u64, element: &gst::Element, pad: &gst::Pad) {
            if element.type_().name() != "GstCompositor"
                || pad.direction() != gst::PadDirection::Sink
            {
                return;
            }
            // GstVideoAggregator overwrites zorder after adding the pad.
            // Match rgacompositor's role order after the request finishes,
            // including when sink_0 returns while the old sink_1 still exists.
            pad.connect_linked(|pad, _| {
                let inset = pad.name() == "sink_1";
                pad.set_property("zorder", u32::from(inset));
                if inset {
                    for (name, value) in inset_box() {
                        pad.set_property(name, value);
                    }
                }
            });
        }
    }
}

glib::wrapper! {
    pub struct Watcher(ObjectSubclass<tracer::Watcher>) @extends gst::Tracer, gst::Object;
}

/// A dual-format camera keeps counting when a temporary graph takes H.264.
pub(super) fn mark_avc(encoder: &gst::Element) {
    encoder
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, |pad, probe| {
            let caps = pad.current_caps().unwrap();
            let info = gst_video::VideoInfo::from_caps(&caps).unwrap();
            let n = SENT[0].fetch_add(1, Ordering::SeqCst);
            let mut picture = draw_pair(&info, mark(0, n % COUNTS), Some(mark(0, n / COUNTS)));
            let old = probe.buffer().unwrap();
            let frame = picture.get_mut().unwrap();
            frame.set_pts(old.pts());
            frame.set_dts(old.dts());
            frame.set_duration(old.duration());
            *probe.buffer_mut().unwrap() = picture;
            gst::PadProbeReturn::Ok
        })
        .unwrap();
}

// Each camera has one sequence across all opens. Exhaustion invalidates the run.
pub(super) const LIMIT: usize = 768;
pub(super) static TAGS: OnceLock<()> = OnceLock::new();

pub(in crate::engine::tests) fn tagged() -> bool {
    TAGS.get().is_some()
}

pub(super) fn regions(caps: &gst::CapsRef, buffer: &gst::BufferRef) -> (Look, [Option<usize>; 2]) {
    let info = gst_video::VideoInfo::from_caps(caps).unwrap();
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).unwrap();
    assert_eq!((info.width(), info.height()), (1280, 720));
    let region = |rect, inset| match read(&frame, rect) {
        Mark::Camera(id, n) => (Some(id), Some(n)),
        Mark::Black => (None, None),
        Mark::Plain if inset => (None, None),
        _ => panic!("unreadable region {rect:?}"),
    };
    let (main, a) = region([0, 0, 1280, 720], false);
    let (inset, b) = region(inset_box().map(|(_, v)| v), true);
    (Look { main, inset }, [a, b])
}

pub(super) fn sent(at: usize) -> usize {
    SENT[at].load(Ordering::SeqCst)
}

// Check the actual compressed bytes on this open's source pad. A concurrent
// open advancing SENT can make this inconclusive, never substitute its tag.
pub(super) fn jpeg(at: usize, buffer: &gst::BufferRef) -> Option<usize> {
    let n = sent(at).checked_sub(1)?;
    let drawn = DRAWN.lock();
    let (_, _, pictures) = drawn.iter().find(|(camera, _, _)| *camera == at)?;
    let expected = pictures.get(n)?.map_readable().ok()?;
    let actual = buffer.map_readable().ok()?;
    (expected[..] == actual[..]).then_some(n)
}

pub(super) fn picture(caps: &gst::CapsRef, buffer: &gst::BufferRef) -> Option<(usize, usize)> {
    let info = gst_video::VideoInfo::from_caps(caps).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let (w, h) = (
        i32::try_from(info.width()).ok()?,
        i32::try_from(info.height()).ok()?,
    );
    let Mark::Camera(a, lo) = read(&frame, [0, 0, w, h]) else {
        return None;
    };
    let Mark::Camera(b, hi) = read(&frame, [w / 2, 0, w, h]) else {
        return None;
    };
    let n = hi * COUNTS + lo;
    (a == b && a < 2 && n < LIMIT).then_some((a, n))
}

/// The simulated `cameras` draw their number and their count from now on, each in the sizes it has.
pub(super) fn watch(cameras: &[(usize, (u32, u32))]) {
    WIDE.store(
        cameras.iter().any(|(_, (w, _))| *w == 1920),
        Ordering::SeqCst,
    );
    std::thread::scope(|scope| {
        for &(at, size) in cameras {
            scope.spawn(move || {
                let info =
                    gst_video::VideoInfo::builder(gst_video::VideoFormat::I420, size.0, size.1);
                let info = info.fps(gst::Fraction::new(30, 1)).build().unwrap();
                let mut encoder = gstreamer_check::Harness::new("jpegenc");
                encoder.set_src_caps(info.to_caps().unwrap());
                let encoded = |count| {
                    let frame = if tagged() {
                        draw_pair(
                            &info,
                            mark(at, count % COUNTS),
                            Some(mark(at, count / COUNTS)),
                        )
                    } else {
                        drawn(&info, mark(at, count))
                    };
                    encoder.push_and_pull(frame)
                };
                let end = if tagged() { LIMIT } else { COUNTS };
                let pictures = (0..end).map(encoded).collect::<Result<_, _>>();
                DRAWN.lock().push((at, size, pictures.unwrap()));
            });
        }
    });
    // A tracer has to outlive every pipeline.
    std::mem::forget(glib::Object::new::<Watcher>());
}

/// The same modes with the pictures of the camera `id`, if this process watches them.
pub(in crate::engine::tests) fn of(id: &str, recordings: &[Recording]) -> Option<Marks> {
    let drawn = DRAWN.lock();
    let at = if tagged() {
        NAMES.iter().position(|name| id == *name)?
    } else {
        NAMES.iter().position(|name| id.starts_with(name))?
    };
    let length = |caps: &gst::Caps, name| caps.structure(0)?.get::<i32>(name).ok();
    let own = |(caps, units): &Recording| {
        let mut drawn = drawn.iter();
        let same = drawn.find(|(own, (width, height), _)| {
            *own == at
                && length(caps, "width") == Some(*width as i32)
                && length(caps, "height") == Some(*height as i32)
        });
        let units = same.map_or(units, |(.., pictures)| pictures);
        (caps.clone(), units.clone())
    };
    (!drawn.is_empty()).then(|| (recordings.iter().map(own).collect(), &SENT[at]))
}
