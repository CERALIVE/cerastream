//! Concrete-mode recovery for capture devices whose v4l2 caps are RANGES.
//!
//! A fixed-mode camera (UVC) answers `VIDIOC_ENUM_FRAMESIZES` /
//! `VIDIOC_ENUM_FRAMEINTERVALS` with the discrete modes it can produce, and
//! GStreamer's v4l2 device provider turns those into ordinary fixed caps. An
//! HDMI *receiver* — the RK3588 SoC's `rk_hdmirx` block, and DV-timings capture
//! hardware generally — cannot: its mode is whatever the cable is carrying, so
//! both ioctls fail and the provider falls back to the driver's declared
//! `[min, max]` bounds. What reaches [`CapsEntry`] is then degenerate:
//!
//! ```text
//! video/x-raw  32768x32768  framerate 0/1
//! video/x-raw  32768x32768  framerate 2147483647/1
//! video/x-raw  1920x1080    framerate 0/1
//! video/x-raw  1920x1080    framerate 2147483647/1
//! ```
//!
//! Those bounds are not modes. Reported as-is they clamp to a nonsense "4K"
//! ceiling and leave the framerate half of the contract EMPTY, which is what an
//! operator saw as `Device max: 4K (3840×2160) · —` with an invalid FPS control.
//!
//! `VIDIOC_QUERY_DV_TIMINGS` is the ioctl that answers the question the ranges
//! cannot: what signal is on the wire RIGHT NOW. On the shipping board it
//! returns `1920x1080p` at `148352000 Hz / (2200 × 1125) = 59.94 fps` in well
//! under a millisecond, so it is cheap enough to run at capability-query time,
//! not just as a one-off diagnostic.
//!
//! The split here is deliberate: [`probe_dv_timings`] is the thin ioctl
//! (hardware, Linux only) and everything that DECIDES anything — [`any_degenerate`],
//! [`mode_from_bt`], [`refine_entries`] — is pure and unit-tested without a
//! capture device.
//!
//! Three outcomes, one rule each:
//!
//!   * [`DvProbe::Locked`] — replace the degenerate entries with the one real
//!     mode the device is carrying.
//!   * [`DvProbe::NoSignal`] — drop them. A receiver with nothing plugged in has
//!     no modes, and saying so is what feeds the signal-less/degraded path
//!     instead of a broken empty-framerate control.
//!   * [`DvProbe::Unsupported`] — change nothing. A UVC camera, a node that
//!     cannot be opened, or a non-Linux host keeps exactly the caps it had.

use super::device::CapsEntry;
use crate::graph::spec::Framerate;

/// Every [`Framerate`] preset with its exact fps value, for snapping a measured
/// signal onto the fraction the rest of the stack already speaks.
const CANONICAL_FRAMERATES: [(Framerate, f64); 6] = [
    (Framerate::F25, 25.0),
    (Framerate::F2997, 29.97),
    (Framerate::F30, 30.0),
    (Framerate::F50, 50.0),
    (Framerate::F5994, 59.94),
    (Framerate::F60, 60.0),
];

/// How far a measured signal may sit from a preset and still be called that
/// preset. Blanking-derived fps is exact rational arithmetic, not an estimate —
/// 1080p59.94 measures 59.9402 against the preset's 59.9401 — so this only has
/// to absorb small clock differences. Preset windows overlap at 29.97/30.
const FPS_SNAP_EPSILON: f64 = 0.05;

/// Above this, a width or height is a driver's declared ceiling rather than a
/// mode. 8K (7680) is the largest real capture width; `rk_hdmirx` declares
/// 32768.
const MAX_PLAUSIBLE_DIM: u32 = 8192;

/// Frame rates outside this band are range endpoints, not modes: `rk_hdmirx`
/// declares `0/1` and `2147483647/1`.
const MIN_PLAUSIBLE_FPS: f64 = 1.0;
const MAX_PLAUSIBLE_FPS: f64 = 1000.0;

/// The concrete signal a DV-timings device is carrying right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvMode {
    pub width: u32,
    pub height: u32,
    /// `framerate=N/D` fraction string, snapped to the canonical broadcast
    /// fraction when the measured rate is within [`FPS_SNAP_EPSILON`] of one.
    pub framerate: String,
}

/// What a device answered when asked for its current DV timings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DvProbe {
    /// A locked signal with a concrete mode.
    Locked(DvMode),
    /// The device speaks DV timings but has no stable signal right now
    /// (`ENOLINK` / `ENOLCK` / `ERANGE`).
    NoSignal,
    /// The device does not do DV timings (`ENODATA`/`ENOTTY` — a UVC camera), or
    /// the node could not be opened. Its advertised caps are the only truth
    /// available and are left alone.
    Unsupported,
}

/// Raw `struct v4l2_bt_timings` fields this module needs, decoupled from the
/// ioctl so the fps math is testable without a device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BtTimings {
    pub width: u32,
    pub height: u32,
    pub interlaced: bool,
    pub pixelclock: u64,
    pub hfrontporch: u32,
    pub hsync: u32,
    pub hbackporch: u32,
    pub vfrontporch: u32,
    pub vsync: u32,
    pub vbackporch: u32,
    pub il_vfrontporch: u32,
    pub il_vsync: u32,
    pub il_vbackporch: u32,
}

/// Does this entry carry a driver range bound rather than a real mode?
///
/// A dimension above [`MAX_PLAUSIBLE_DIM`], or a frame rate outside
/// [`MIN_PLAUSIBLE_FPS`]`..=`[`MAX_PLAUSIBLE_FPS`], can only have come from a
/// `GstIntRange`/`GstFractionRange` bound. An entry with NO frame rate at all is
/// not degenerate — plenty of legitimate caps omit it.
#[must_use]
pub fn is_degenerate(entry: &CapsEntry) -> bool {
    let dim_out_of_band = entry.width.is_some_and(|w| w > MAX_PLAUSIBLE_DIM || w == 0)
        || entry
            .height
            .is_some_and(|h| h > MAX_PLAUSIBLE_DIM || h == 0);
    let fps_out_of_band = entry.framerates.iter().any(|f| {
        fraction_fps(f).is_none_or(|fps| !(MIN_PLAUSIBLE_FPS..=MAX_PLAUSIBLE_FPS).contains(&fps))
    });
    dim_out_of_band || fps_out_of_band
}

/// Is any entry a range bound? The gate for probing at all — a device with
/// honest discrete caps is never opened.
#[must_use]
pub fn any_degenerate(entries: &[CapsEntry]) -> bool {
    entries.iter().any(is_degenerate)
}

/// Replace the range-bound entries with what the device is actually carrying.
///
/// Entries that are already real modes are preserved untouched and in order, so
/// a device that mixes discrete and range caps keeps everything it could
/// legitimately report. The degenerate ones collapse to ONE entry per distinct
/// media type — a receiver has exactly one current mode, whatever formats it can
/// deliver it in.
#[must_use]
pub fn refine_entries(entries: &[CapsEntry], probe: &DvProbe) -> Vec<CapsEntry> {
    if matches!(probe, DvProbe::Unsupported) || !any_degenerate(entries) {
        return entries.to_vec();
    }

    let mut out: Vec<CapsEntry> = Vec::new();
    let mut replaced: Vec<String> = Vec::new();
    for entry in entries {
        if !is_degenerate(entry) {
            out.push(entry.clone());
            continue;
        }
        let DvProbe::Locked(mode) = probe else {
            continue; // NoSignal: a receiver with no signal has no modes.
        };
        if replaced.contains(&entry.media_type) {
            continue;
        }
        replaced.push(entry.media_type.clone());
        out.push(
            CapsEntry::new(&entry.media_type)
                .dims(mode.width, mode.height)
                .framerate(&mode.framerate),
        );
    }
    out
}

/// Turn raw BT.656/1120 timings into a mode, or `None` if the blanking totals
/// cannot yield a frame rate (a zero pixel clock, or a device reporting a
/// degenerate total frame size).
///
/// `fps = pixelclock / (total_width × total_height)`, exactly as
/// `V4L2_DV_BT_FRAME_WIDTH`/`_HEIGHT` define them; an interlaced signal adds the
/// second field's blanking to the total height.
#[must_use]
pub fn mode_from_bt(bt: &BtTimings) -> Option<DvMode> {
    if bt.width == 0 || bt.height == 0 || bt.pixelclock == 0 {
        return None;
    }
    let total_w = u64::from(bt.width) + u64::from(bt.hfrontporch + bt.hsync + bt.hbackporch);
    let mut blanking_h = u64::from(bt.vfrontporch + bt.vsync + bt.vbackporch);
    if bt.interlaced {
        blanking_h += u64::from(bt.il_vfrontporch + bt.il_vsync + bt.il_vbackporch);
    }
    let total_h = u64::from(bt.height) + blanking_h;
    let total = total_w.checked_mul(total_h)?;
    if total == 0 {
        return None;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel clocks and blanking totals are far below f64's exact-integer range"
    )]
    let fps = bt.pixelclock as f64 / total as f64;
    if !(MIN_PLAUSIBLE_FPS..=MAX_PLAUSIBLE_FPS).contains(&fps) {
        return None;
    }

    Some(DvMode {
        width: bt.width,
        height: bt.height,
        framerate: snap_framerate(fps, bt.pixelclock, total),
    })
}

/// The canonical fraction for `fps` when it is within [`FPS_SNAP_EPSILON`] of a
/// preset, else the exact measured `pixelclock/total` reduced to lowest terms —
/// an unusual signal is reported honestly rather than rounded into a lie.
fn snap_framerate(fps: f64, pixelclock: u64, total: u64) -> String {
    if let Some((preset, _)) = CANONICAL_FRAMERATES
        .into_iter()
        .map(|(preset, value)| (preset, (fps - value).abs()))
        .filter(|(_, error)| *error < FPS_SNAP_EPSILON)
        .min_by(|a, b| a.1.total_cmp(&b.1))
    {
        return preset.fraction().to_string();
    }
    let g = gcd(pixelclock, total);
    format!("{}/{}", pixelclock / g, total / g)
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// Parse a `N/D` caps fraction into fps. `None` for an unparseable string or a
/// zero denominator.
fn fraction_fps(fraction: &str) -> Option<f64> {
    let (n, d) = fraction.split_once('/')?;
    let n: f64 = n.trim().parse().ok()?;
    let d: f64 = d.trim().parse().ok()?;
    if d == 0.0 {
        return None;
    }
    Some(n / d)
}

#[cfg(target_os = "linux")]
mod ioctl {
    //! `VIDIOC_QUERY_DV_TIMINGS` against a v4l2 node.
    //!
    //! `libc` only — the same discipline the binary crate's `statvfs` and the
    //! sd-notify path already follow, so this still cross-compiles to the
    //! aarch64 device image without pulling a v4l2 wrapper crate in.

    use std::fs::OpenOptions;
    use std::os::fd::AsFd;
    use std::os::unix::fs::OpenOptionsExt;

    use super::{BtTimings, DvMode, DvProbe};

    /// `_IOR('V', 99, struct v4l2_dv_timings)`.
    ///
    /// `struct v4l2_dv_timings` is `__attribute__((packed))`: a `__u32 type` plus
    /// a union whose largest arm is `__u32 reserved[32]`, so 4 + 128 = 132 bytes.
    /// The Linux `_IOC` encoding is `(dir << 30) | (size << 16) | (type << 8) |
    /// nr` with `dir = _IOC_READ = 2`.
    const VIDIOC_QUERY_DV_TIMINGS: libc::c_ulong = (2 << 30) | (132 << 16) | (0x56 << 8) | 99;

    /// `struct v4l2_dv_timings`, packed, with the union expressed as its largest
    /// arm so the size the kernel checks against `_IOC_SIZE` is exact.
    #[repr(C, packed)]
    struct V4l2DvTimings {
        kind: u32,
        bt: V4l2BtTimings,
        /// `reserved[32]` is 128 bytes; `bt` packs to 124, so 4 bytes remain.
        tail: [u8; 4],
    }

    /// `struct v4l2_bt_timings`, packed (124 bytes).
    #[repr(C, packed)]
    struct V4l2BtTimings {
        width: u32,
        height: u32,
        interlaced: u32,
        polarities: u32,
        pixelclock: u64,
        hfrontporch: u32,
        hsync: u32,
        hbackporch: u32,
        vfrontporch: u32,
        vsync: u32,
        vbackporch: u32,
        il_vfrontporch: u32,
        il_vsync: u32,
        il_vbackporch: u32,
        standards: u32,
        flags: u32,
        picture_aspect_numerator: u32,
        picture_aspect_denominator: u32,
        cea861_vic: u8,
        hdmi_vic: u8,
        reserved: [u8; 46],
    }

    const _: () = assert!(std::mem::size_of::<V4l2DvTimings>() == 132);

    pub(super) fn probe(device_path: &str) -> DvProbe {
        let Ok(node) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(device_path)
        else {
            return DvProbe::Unsupported;
        };
        super::probe_dv_timings_fd(node.as_fd())
    }

    pub(super) fn probe_fd(fd: std::os::fd::BorrowedFd<'_>) -> DvProbe {
        use std::os::fd::AsRawFd;
        // All-zero is the documented "ask the driver" input for this ioctl, and
        // the struct is plain POD with no niches.
        let mut timings: V4l2DvTimings = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                VIDIOC_QUERY_DV_TIMINGS,
                std::ptr::from_mut(&mut timings),
            )
        };
        let err = std::io::Error::last_os_error();

        if rc < 0 {
            return match err.raw_os_error() {
                // No signal, an unstable signal, or timings out of range — the
                // device DOES do DV timings, it just has nothing right now.
                Some(libc::ENOLINK | libc::ENOLCK | libc::ERANGE) => DvProbe::NoSignal,
                // ENODATA / ENOTTY / EINVAL: not a DV-timings device.
                _ => DvProbe::Unsupported,
            };
        }

        // Copy out of the packed struct before reading (no unaligned refs).
        let bt = BtTimings {
            width: timings.bt.width,
            height: timings.bt.height,
            interlaced: timings.bt.interlaced != 0,
            pixelclock: timings.bt.pixelclock,
            hfrontporch: timings.bt.hfrontporch,
            hsync: timings.bt.hsync,
            hbackporch: timings.bt.hbackporch,
            vfrontporch: timings.bt.vfrontporch,
            vsync: timings.bt.vsync,
            vbackporch: timings.bt.vbackporch,
            il_vfrontporch: timings.bt.il_vfrontporch,
            il_vsync: timings.bt.il_vsync,
            il_vbackporch: timings.bt.il_vbackporch,
        };
        super::mode_from_bt(&bt).map_or(DvProbe::NoSignal, |m: DvMode| DvProbe::Locked(m))
    }
}

/// Sample timings on an already-open source instead of opening the node again.
#[cfg(target_os = "linux")]
#[must_use]
pub fn probe_dv_timings_fd(fd: std::os::fd::BorrowedFd<'_>) -> DvProbe {
    ioctl::probe_fd(fd)
}

/// Ask `device_path` what signal it is carrying right now.
///
/// Never fails loudly: a node that cannot be opened, or a device that does not
/// implement the ioctl, is [`DvProbe::Unsupported`] and leaves its caps alone.
#[must_use]
pub fn probe_dv_timings(device_path: &str) -> DvProbe {
    #[cfg(target_os = "linux")]
    {
        ioctl::probe(device_path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device_path;
        DvProbe::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact `rk_hdmirx` caps the board reports, verbatim from
    /// `list-devices` on the shipping RK3588.
    fn soc_hdmirx_range_entries() -> Vec<CapsEntry> {
        vec![
            CapsEntry::new("video/x-raw")
                .dims(32768, 32768)
                .framerate("0/1")
                .framerate("2147483647/1"),
            CapsEntry::new("video/x-raw")
                .dims(1920, 1080)
                .framerate("0/1")
                .framerate("2147483647/1"),
        ]
    }

    /// `v4l2-ctl -d /dev/video0 --query-dv-timings` on the board, verbatim.
    fn board_1080p5994() -> BtTimings {
        BtTimings {
            width: 1920,
            height: 1080,
            interlaced: false,
            pixelclock: 148_352_000,
            hfrontporch: 88,
            hsync: 44,
            hbackporch: 148,
            vfrontporch: 4,
            vsync: 5,
            vbackporch: 36,
            ..BtTimings::default()
        }
    }

    #[test]
    fn nearest_rate_distinguishes_integer_and_fractional_hdmi_clocks() {
        for (pixelclock, expected) in [
            (74_250_000, "30/1"),
            (74_248_000, "30/1"),
            (74_176_000, "7013/234"),
            (148_352_000, "60000/1001"),
            (148_500_000, "60/1"),
        ] {
            let mut bt = board_1080p5994();
            bt.pixelclock = pixelclock;
            assert_eq!(mode_from_bt(&bt).unwrap().framerate, expected);
        }
    }

    #[test]
    fn range_bounds_are_degenerate_and_discrete_modes_are_not() {
        assert!(any_degenerate(&soc_hdmirx_range_entries()));

        let uvc = vec![
            CapsEntry::new("video/x-raw")
                .dims(1920, 1080)
                .framerate("60/1")
                .framerate("30/1"),
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
        ];
        assert!(!any_degenerate(&uvc));
    }

    #[test]
    fn a_missing_framerate_is_not_degenerate() {
        let audio_like = vec![CapsEntry::new("audio/x-raw")];
        assert!(!any_degenerate(&audio_like));
    }

    #[test]
    fn board_timings_yield_the_signal_the_cable_carries() {
        let mode = mode_from_bt(&board_1080p5994()).expect("board timings resolve");
        assert_eq!(mode.width, 1920);
        assert_eq!(mode.height, 1080);
        // 148352000 / (2200 * 1125) = 59.9402, snapped to the preset fraction.
        assert_eq!(mode.framerate, "60000/1001");
    }

    #[test]
    fn interlaced_timings_count_both_fields_of_blanking() {
        // 1080i50: 1920x540 fields, 74.25 MHz, 2640x1125 total frame.
        let bt = BtTimings {
            width: 1920,
            height: 1080,
            interlaced: true,
            pixelclock: 74_250_000,
            hfrontporch: 528,
            hsync: 44,
            hbackporch: 148,
            vfrontporch: 2,
            vsync: 5,
            vbackporch: 15,
            il_vfrontporch: 2,
            il_vsync: 5,
            il_vbackporch: 16,
        };
        let mode = mode_from_bt(&bt).expect("interlaced timings resolve");
        assert_eq!(mode.framerate, "25/1");
    }

    #[test]
    fn an_uncommon_signal_reports_its_exact_measured_fraction() {
        // 1920x1080 @ ~48 fps — no preset is within the snap epsilon.
        let bt = BtTimings {
            pixelclock: 118_800_000,
            ..board_1080p5994()
        };
        let mode = mode_from_bt(&bt).expect("uncommon timings resolve");
        // No preset is within the snap epsilon, so the measured 118800000/2475000
        // is reported as itself, reduced.
        assert_eq!(mode.framerate, "48/1");
    }

    #[test]
    fn a_dead_pixel_clock_is_not_a_mode() {
        assert_eq!(
            mode_from_bt(&BtTimings {
                pixelclock: 0,
                ..board_1080p5994()
            }),
            None
        );
    }

    #[test]
    fn a_locked_signal_replaces_the_range_bounds_with_the_real_mode() {
        let probe = DvProbe::Locked(mode_from_bt(&board_1080p5994()).unwrap());
        let refined = refine_entries(&soc_hdmirx_range_entries(), &probe);

        assert_eq!(
            refined,
            vec![CapsEntry::new("video/x-raw")
                .dims(1920, 1080)
                .framerate("60000/1001")]
        );
    }

    #[test]
    fn no_signal_leaves_a_receiver_with_no_modes_at_all() {
        // The signal-less shape the board reports: a plausible-looking size but
        // a `0/1` range framerate.
        let signal_less = vec![CapsEntry::new("video/x-raw")
            .dims(640, 480)
            .framerate("0/1")];
        assert!(refine_entries(&signal_less, &DvProbe::NoSignal).is_empty());
        assert!(refine_entries(&soc_hdmirx_range_entries(), &DvProbe::NoSignal).is_empty());
    }

    #[test]
    fn a_device_without_dv_timings_keeps_exactly_the_caps_it_had() {
        let entries = soc_hdmirx_range_entries();
        assert_eq!(refine_entries(&entries, &DvProbe::Unsupported), entries);
    }

    #[test]
    fn discrete_caps_are_never_rewritten_even_when_a_signal_is_locked() {
        let uvc = vec![CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("30/1")];
        let probe = DvProbe::Locked(mode_from_bt(&board_1080p5994()).unwrap());
        assert_eq!(refine_entries(&uvc, &probe), uvc);
    }

    #[test]
    fn a_mixed_device_keeps_its_real_modes_and_fixes_only_the_bounds() {
        let mixed = vec![
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
            CapsEntry::new("video/x-raw")
                .dims(32768, 32768)
                .framerate("0/1"),
        ];
        let probe = DvProbe::Locked(mode_from_bt(&board_1080p5994()).unwrap());
        assert_eq!(
            refine_entries(&mixed, &probe),
            vec![
                CapsEntry::new("image/jpeg")
                    .dims(1280, 720)
                    .framerate("30/1"),
                CapsEntry::new("video/x-raw")
                    .dims(1920, 1080)
                    .framerate("60000/1001"),
            ]
        );
    }

    #[test]
    fn probing_a_node_that_does_not_exist_is_unsupported_not_a_panic() {
        assert_eq!(
            probe_dv_timings("/dev/cerastream-nonexistent-capture"),
            DvProbe::Unsupported
        );
        assert_eq!(probe_dv_timings("/dev/null"), DvProbe::Unsupported);
    }
}
