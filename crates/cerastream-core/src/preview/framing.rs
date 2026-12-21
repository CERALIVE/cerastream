//! Wire framing for the preview WebSocket: H.264 access-unit binary frames and
//! the JSON codec-config / metadata messages a WebCodecs `VideoDecoder` (or an
//! MSE `SourceBuffer`) needs to decode them.
//!
//! Pure logic — no GStreamer, no async — so the framing/codec contract is unit
//! tested directly. The gst preview leg ([`super::leg`]) produces [`AccessUnit`]s
//! and the server ([`super::server`]) frames them with the helpers here.

use base64::Engine as _;

pub(super) mod timeline;

/// One encoded H.264 access unit destined for a preview consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    /// True when this AU is independently decodable (carries an IDR, and — with
    /// `h264parse config-interval=-1` — its SPS/PPS).
    pub keyframe: bool,
    /// Monotonic presentation timestamp in microseconds.
    pub pts_us: i64,
    /// The codec payload. Annex-B for the WebCodecs tier, an fMP4 media segment
    /// for the MSE tier.
    pub data: Vec<u8>,
}

impl AccessUnit {
    #[must_use]
    pub fn new(keyframe: bool, pts_us: i64, data: Vec<u8>) -> Self {
        Self {
            keyframe,
            pts_us,
            data,
        }
    }
}

/// Bytes prepended to every binary AU frame: `[flags:u8][pts_us:i64 BE]`.
pub const AU_HEADER_LEN: usize = 9;
/// `flags` bit 0 — set when the AU is a keyframe.
pub const FLAG_KEYFRAME: u8 = 0x01;

/// Frame an access unit for the WebSocket: a 9-byte header (key/delta flag +
/// big-endian µs timestamp) followed by the codec payload. The browser reads the
/// header to drive `EncodedVideoChunk` `{ type, timestamp }` without a second
/// JSON message per frame.
#[must_use]
pub fn encode_au_frame(au: &AccessUnit) -> Vec<u8> {
    let mut out = Vec::with_capacity(AU_HEADER_LEN + au.data.len());
    out.push(if au.keyframe { FLAG_KEYFRAME } else { 0 });
    out.extend_from_slice(&au.pts_us.to_be_bytes());
    out.extend_from_slice(&au.data);
    out
}

/// Inverse of [`encode_au_frame`]: `(keyframe, pts_us, payload)`.
#[must_use]
pub fn decode_au_frame(bytes: &[u8]) -> Option<(bool, i64, &[u8])> {
    if bytes.len() < AU_HEADER_LEN {
        return None;
    }
    let keyframe = bytes[0] & FLAG_KEYFRAME != 0;
    let pts_us = i64::from_be_bytes(bytes[1..9].try_into().ok()?);
    Some((keyframe, pts_us, &bytes[AU_HEADER_LEN..]))
}

// --- Annex-B NAL inspection ------------------------------------------------

/// Split an Annex-B buffer into NAL units (start codes removed, trailing zero
/// padding trimmed). Handles both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`)
/// start codes; the leading zero of a 4-byte code is trimmed as the previous
/// NAL's padding.
#[must_use]
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &start) in starts.iter().enumerate() {
        let raw_end = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
        let mut end = raw_end;
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            out.push(&data[start..end]);
        }
    }
    out
}

/// H.264 NAL unit type — the low 5 bits of the first NAL byte.
#[must_use]
fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// True when the access unit carries an IDR slice (independently decodable).
#[must_use]
pub fn is_keyframe(au: &[u8]) -> bool {
    nal_units(au).iter().any(|n| nal_type(n) == NAL_IDR)
}

/// Extract the first SPS and PPS NAL units (with their NAL header bytes), if both
/// are present — the parameter sets `h264parse config-interval=-1` repeats on
/// every keyframe.
#[must_use]
pub fn extract_param_sets(au: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let nals = nal_units(au);
    let sps = nals.iter().find(|n| nal_type(n) == NAL_SPS)?;
    let pps = nals.iter().find(|n| nal_type(n) == NAL_PPS)?;
    Some(((*sps).to_vec(), (*pps).to_vec()))
}

// --- codec config (WebCodecs `description` / MSE init segment) --------------

/// The decoder-init message sent once at the head of every session, before any
/// access unit. Carries everything `VideoDecoder.configure` (WebCodecs) or the
/// MSE `SourceBuffer` mime needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecConfig {
    /// WebCodecs tier: an `avcC` `description` plus the coded dimensions.
    WebCodecs {
        codec: String,
        description: Vec<u8>,
        coded_width: u32,
        coded_height: u32,
    },
    /// MSE fallback tier: the fragmented-MP4 mime and the `ftyp`+`moov` init
    /// segment that opens the `SourceBuffer`.
    Mse { mime: String, init_segment: Vec<u8> },
}

impl CodecConfig {
    pub(super) fn same_decoder(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        match (self, other) {
            (
                Self::Mse { mime, init_segment },
                Self::Mse {
                    mime: next,
                    init_segment: bytes,
                },
            ) => {
                mime == next
                    && sample_description(init_segment)
                        .zip(sample_description(bytes))
                        .is_some_and(|(a, b)| a == b)
            }
            _ => false,
        }
    }

    /// Build the WebCodecs config from a keyframe access unit (Annex-B) and the
    /// known coded dimensions. Returns `None` if SPS/PPS are absent.
    #[must_use]
    pub fn webcodecs_from_keyframe(au: &[u8], coded_width: u32, coded_height: u32) -> Option<Self> {
        let (sps, pps) = extract_param_sets(au)?;
        let codec = avc_codec_string(&sps)?;
        let description = avcc_record(&sps, &pps)?;
        Some(Self::WebCodecs {
            codec,
            description,
            coded_width,
            coded_height,
        })
    }

    /// The `type:"codec-config"` JSON message for the control channel. Binary
    /// blobs (`description` / `init_segment`) are base64-encoded.
    #[must_use]
    pub fn to_json(&self) -> String {
        self.decoder_json(false)
    }

    pub(super) fn decoder_json(&self, annex_b: bool) -> String {
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let value = match self {
            CodecConfig::WebCodecs {
                codec,
                description,
                coded_width,
                coded_height,
            } => {
                let mut config = serde_json::json!({
                    "type": "codec-config",
                    "tier": "webcodecs",
                    "codec": codec,
                    "coded_width": coded_width,
                    "coded_height": coded_height,
                });
                // WebCodecs interprets a description as length-prefixed AVC.
                // Annex-B carries SPS/PPS in-band; retain them for change detection.
                if !annex_b {
                    config["description"] = b64(description).into();
                }
                config
            }
            CodecConfig::Mse { mime, init_segment } => serde_json::json!({
                "type": "codec-config",
                "tier": "mse",
                "mime": mime,
                "init_segment": b64(init_segment),
            }),
        };
        value.to_string()
    }
}

/// The `avc1.PPCCLL` codec string from an SPS NAL: profile / constraint-set /
/// level, each one byte, hex-encoded (e.g. `avc1.640028`).
#[must_use]
pub fn avc_codec_string(sps: &[u8]) -> Option<String> {
    if sps.len() < 4 {
        return None;
    }
    Some(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
}

/// Build an `AVCDecoderConfigurationRecord` (the `avcC` box payload) — the byte
/// blob WebCodecs expects as `VideoDecoder.configure({ description })` for
/// length-prefixed AVC. NAL length size is 4 (`lengthSizeMinusOne = 3`).
#[must_use]
pub fn avcc_record(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() {
        return None;
    }
    let sps_len = u16::try_from(sps.len()).ok()?;
    let pps_len = u16::try_from(pps.len()).ok()?;
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(sps[1]); // AVCProfileIndication
    out.push(sps[2]); // profile_compatibility
    out.push(sps[3]); // AVCLevelIndication
    out.push(0xff); // 6 reserved bits + lengthSizeMinusOne = 3
    out.push(0xe1); // 3 reserved bits + numOfSequenceParameterSets = 1
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    Some(out)
}

// --- fragmented-MP4 (MSE tier) ---------------------------------------------
//
// The MSE fallback tier needs a byte stream the browser can hand to a
// `MediaSource`: one **init segment** (`ftyp`+`moov`) appended once to open the
// `SourceBuffer`, then a run of **media segments** (`moof`+`mdat`) appended in
// order. `mp4mux fragment-duration=…` produces exactly that shape; this splitter
// turns its appsink output into those units, and [`mse_mime_from_init`] reads the
// exact `avc1.PPCCLL` codec string out of the init segment so
// `addSourceBuffer(mime)` matches the stream.

/// One MSE-ready piece produced by [`Fmp4Segmenter::push`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fmp4Unit {
    /// The `ftyp`+`moov` init segment — appended once to open the `SourceBuffer`.
    Init(Vec<u8>),
    /// A `moof`+`mdat` media segment — appended in order after the init.
    Segment(Vec<u8>),
}

/// Splits a fragmented-MP4 byte stream (as emitted by `mp4mux fragment-duration`)
/// into the init segment and the media segments a browser `SourceBuffer` needs.
/// It buffers partial input across [`push`](Self::push) calls (the appsink hands
/// out arbitrarily-chunked buffers) and only emits complete, top-level-box-aligned
/// units, in order.
#[derive(Debug, Default)]
pub struct Fmp4Segmenter {
    buf: Vec<u8>,
    init_done: bool,
}

impl Fmp4Segmenter {
    /// Append `bytes` to the internal buffer and return every complete unit now
    /// available (zero or more), in stream order.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Fmp4Unit> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(unit) = self.take_unit() {
            out.push(unit);
        }
        out
    }

    /// Pop one complete unit off the front of the buffer, or `None` when more
    /// bytes are needed.
    fn take_unit(&mut self) -> Option<Fmp4Unit> {
        if !self.init_done {
            // Let the browser open its SourceBuffer while mp4mux collects
            // the first fragment, rather than waiting for that fragment.
            let end = payload(&self.buf, b"moov")?.end;
            self.init_done = true;
            return Some(Fmp4Unit::Init(self.buf.drain(..end).collect()));
        }
        // A media segment is a `moof` immediately followed by its `mdat`.
        let (_moof_ty, moof_size) = read_box(&self.buf, 0)?;
        let after_moof = moof_size;
        let (_mdat_ty, mdat_size) = read_box(&self.buf, after_moof)?;
        let seg_end = after_moof.checked_add(mdat_size)?;
        if self.buf.len() < seg_end {
            return None;
        }
        let seg: Vec<u8> = self.buf.drain(0..seg_end).collect();
        Some(Fmp4Unit::Segment(seg))
    }
}

// Our video-only mp4mux uses four-byte AVC lengths. Inspect the first
// slice, not just any IDR later in the same fragment.
pub(super) fn starts_with_idr(fragment: &[u8]) -> bool {
    let Some((_, off)) = read_box(fragment, 0) else {
        return false;
    };
    let Some((ty, size)) = read_box(fragment, off) else {
        return false;
    };
    let Some(mut data) = fragment.get(off + 8..off + size) else {
        return false;
    };
    if &ty != b"mdat" {
        return false;
    }
    while let [a, b, c, d, rest @ ..] = data {
        let n = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        let Some((nal, tail)) = rest.split_at_checked(n) else {
            return false;
        };
        match nal_type(nal) {
            NAL_IDR => return true,
            1..=4 => return false,
            _ => data = tail,
        }
    }
    false
}

/// Read the top-level box at `off`: `(4-byte type, total size including the
/// 8-byte header)`. `None` when fewer than the declared bytes are buffered, or
/// on a `size < 8` / 64-bit-largesize (`size == 1`) box `mp4mux` fragments never
/// emit — treated as "wait for more" so the caller never spins or slices OOB.
fn read_box(buf: &[u8], off: usize) -> Option<([u8; 4], usize)> {
    let header_end = off.checked_add(8)?;
    if header_end > buf.len() {
        return None;
    }
    let size = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
    if size < 8 {
        return None;
    }
    let mut ty = [0u8; 4];
    ty.copy_from_slice(&buf[off + 4..off + 8]);
    Some((ty, size))
}

fn payload(boxes: &[u8], wanted: &[u8; 4]) -> Option<std::ops::Range<usize>> {
    let mut offset = 0;
    loop {
        let (kind, size) = read_box(boxes, offset)?;
        let end = offset.checked_add(size)?;
        if end > boxes.len() {
            return None;
        }
        if &kind == wanted {
            return Some(offset + 8..end);
        }
        offset = end;
    }
}

// Our single video track's stsd contains the codec, dimensions and avcC,
// without the muxer's creation and modification times in mvhd/tkhd/mdhd.
// Unknown layouts fail closed: a different init must then be forwarded.
fn sample_description(mut boxes: &[u8]) -> Option<&[u8]> {
    for wanted in [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"] {
        boxes = &boxes[payload(boxes, wanted)?];
    }
    let (kind, size) = read_box(boxes, 8)?;
    (&kind == b"avc1" && size == boxes.len() - 8).then_some(boxes)
}

/// The MSE MIME type (`video/mp4; codecs="avc1.PPCCLL"`) for an H.264 fragmented
/// stream, with the codec string read from the init segment's `avcC` box so the
/// browser's `addSourceBuffer(mime)` matches the actual stream. `None` when the
/// init segment carries no `avcC` (not an H.264 fMP4).
#[must_use]
pub fn mse_mime_from_init(init: &[u8]) -> Option<String> {
    // `avcC` box content: [configurationVersion:1][AVCProfileIndication:1]
    // [profile_compatibility:1][AVCLevelIndication:1]…. The tag only appears in
    // the `moov` of an init segment (no `mdat`), so a raw tag search is safe here.
    let tag = init.windows(4).position(|w| w == b"avcC")?;
    let content = tag + 4;
    let profile = *init.get(content + 1)?;
    let compat = *init.get(content + 2)?;
    let level = *init.get(content + 3)?;
    Some(format!(
        "video/mp4; codecs=\"avc1.{profile:02x}{compat:02x}{level:02x}\""
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a top-level MP4 box `[size:u32 BE][type][payload]`.
    fn mp4_box(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut b = Vec::with_capacity(8 + payload.len());
        b.extend_from_slice(&size.to_be_bytes());
        b.extend_from_slice(ty);
        b.extend_from_slice(payload);
        b
    }

    /// A minimal init segment carrying an `avcC` with profile/compat/level so
    /// [`mse_mime_from_init`] has something to parse.
    fn synthetic_init() -> Vec<u8> {
        let avcc = mp4_box(b"avcC", &[0x01, 0x64, 0x00, 0x28, 0xff, 0xe1]);
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&avcc);
        let ftyp = mp4_box(b"ftyp", b"isom");
        let moov = mp4_box(b"moov", &moov_payload);
        let mut init = ftyp;
        init.extend_from_slice(&moov);
        init
    }

    fn synthetic_fragment(marker: u8) -> Vec<u8> {
        let moof = mp4_box(b"moof", &[marker; 4]);
        let mdat = mp4_box(b"mdat", &[marker; 16]);
        let mut seg = moof;
        seg.extend_from_slice(&mdat);
        seg
    }

    #[test]
    fn segmenter_releases_decoder_init_before_the_first_fragment() {
        let init = synthetic_init();
        let mut seg = Fmp4Segmenter::default();
        let last = init.len() - 1;
        assert!(seg.push(&init[..last]).is_empty());
        let ready = seg.push(&init[last..]);
        assert_eq!(ready, [Fmp4Unit::Init(init)]);
        let fragment = synthetic_fragment(0xa1);
        assert_eq!(seg.push(&fragment), [Fmp4Unit::Segment(fragment)]);
    }

    #[test]
    fn segmenter_splits_init_then_media_segments() {
        let init = synthetic_init();
        let f1 = synthetic_fragment(0xa1);
        let f2 = synthetic_fragment(0xb2);
        let init_len = init.len();
        let mut stream = init;
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&f2);

        let mut seg = Fmp4Segmenter::default();
        let units = seg.push(&stream);
        assert_eq!(units.len(), 3, "one init + two media segments");
        match &units[0] {
            Fmp4Unit::Init(bytes) => assert_eq!(bytes.len(), init_len),
            other => panic!("first unit must be the init segment, got {other:?}"),
        }
        assert_eq!(units[1], Fmp4Unit::Segment(f1));
        assert_eq!(units[2], Fmp4Unit::Segment(f2));
    }

    #[test]
    fn segmenter_reassembles_across_partial_pushes() {
        let mut stream = synthetic_init();
        stream.extend_from_slice(&synthetic_fragment(0xc3));
        let mut seg = Fmp4Segmenter::default();
        // Feed one byte at a time — a unit surfaces only once fully buffered.
        let mut units = Vec::new();
        for b in &stream {
            units.extend(seg.push(std::slice::from_ref(b)));
        }
        assert_eq!(
            units.len(),
            2,
            "init + one segment reassembled byte-by-byte"
        );
        assert!(matches!(units[0], Fmp4Unit::Init(_)));
        assert!(matches!(units[1], Fmp4Unit::Segment(_)));
    }

    #[test]
    fn mse_mime_reads_codec_from_avcc() {
        let mime = mse_mime_from_init(&synthetic_init()).expect("mime");
        assert_eq!(mime, "video/mp4; codecs=\"avc1.640028\"");
    }

    #[test]
    fn mse_mime_absent_avcc_is_none() {
        let ftyp = mp4_box(b"ftyp", b"isom");
        assert!(mse_mime_from_init(&ftyp).is_none());
    }

    /// `00 00 00 01 <sps> 00 00 00 01 <pps> 00 00 00 01 <idr>` — the shape an
    /// x264 keyframe with `config-interval=-1` emits.
    fn synthetic_keyframe() -> Vec<u8> {
        let sps = [0x67u8, 0x64, 0x00, 0x28, 0xac, 0xd9];
        let pps = [0x68u8, 0xee, 0x3c, 0x80];
        let idr = [0x65u8, 0x88, 0x84, 0x00, 0x10];
        let mut au = Vec::new();
        for nal in [&sps[..], &pps[..], &idr[..]] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(nal);
        }
        au
    }

    fn synthetic_delta() -> Vec<u8> {
        let slice = [0x41u8, 0x9a, 0x00, 0x20];
        let mut au = vec![0, 0, 1];
        au.extend_from_slice(&slice);
        au
    }

    #[test]
    fn nal_split_handles_3_and_4_byte_start_codes() {
        let au = synthetic_keyframe();
        let nals = nal_units(&au);
        assert_eq!(nals.len(), 3);
        assert_eq!(nal_type(nals[0]), NAL_SPS);
        assert_eq!(nal_type(nals[1]), NAL_PPS);
        assert_eq!(nal_type(nals[2]), NAL_IDR);
    }

    #[test]
    fn keyframe_detection_distinguishes_idr_from_delta() {
        assert!(is_keyframe(&synthetic_keyframe()));
        assert!(!is_keyframe(&synthetic_delta()));
    }

    #[test]
    fn param_sets_extracted_with_nal_headers() {
        let (sps, pps) = extract_param_sets(&synthetic_keyframe()).expect("sps+pps");
        assert_eq!(sps[0] & 0x1f, NAL_SPS);
        assert_eq!(pps[0] & 0x1f, NAL_PPS);
        assert_eq!(sps[1], 0x64); // high profile
    }

    #[test]
    fn codec_string_is_avc1_profile_constraint_level() {
        let (sps, _) = extract_param_sets(&synthetic_keyframe()).unwrap();
        assert_eq!(avc_codec_string(&sps).as_deref(), Some("avc1.640028"));
    }

    #[test]
    fn avcc_record_has_well_formed_header() {
        let (sps, pps) = extract_param_sets(&synthetic_keyframe()).unwrap();
        let rec = avcc_record(&sps, &pps).expect("record");
        assert_eq!(rec[0], 1, "configurationVersion");
        assert_eq!(&rec[1..4], &sps[1..4], "profile/compat/level mirror SPS");
        assert_eq!(rec[4], 0xff, "lengthSizeMinusOne = 3");
        assert_eq!(rec[5], 0xe1, "exactly one SPS");
        let sps_len = u16::from_be_bytes([rec[6], rec[7]]) as usize;
        assert_eq!(sps_len, sps.len());
    }

    #[test]
    fn webcodecs_config_round_trips_through_json() {
        let cfg = CodecConfig::webcodecs_from_keyframe(&synthetic_keyframe(), 640, 360)
            .expect("config from keyframe");
        let json: serde_json::Value = serde_json::from_str(&cfg.to_json()).unwrap();
        assert_eq!(json["type"], "codec-config");
        assert_eq!(json["tier"], "webcodecs");
        assert_eq!(json["codec"], "avc1.640028");
        assert_eq!(json["coded_width"], 640);
        assert_eq!(json["coded_height"], 360);
        let desc = base64::engine::general_purpose::STANDARD
            .decode(json["description"].as_str().unwrap())
            .unwrap();
        assert_eq!(desc[0], 1, "decoded description is an avcC record");
    }

    #[test]
    fn mse_config_carries_mime_and_init_segment() {
        let cfg = CodecConfig::Mse {
            mime: "video/mp4; codecs=\"avc1.640028\"".to_string(),
            init_segment: vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p'],
        };
        let json: serde_json::Value = serde_json::from_str(&cfg.to_json()).unwrap();
        assert_eq!(json["tier"], "mse");
        assert!(json["mime"].as_str().unwrap().contains("avc1"));
        assert!(json["init_segment"].is_string());
    }

    #[test]
    fn au_frame_round_trips_header_and_payload() {
        let au = AccessUnit::new(true, 1_234_567, synthetic_keyframe());
        let framed = encode_au_frame(&au);
        let (keyframe, pts, payload) = decode_au_frame(&framed).expect("decode");
        assert!(keyframe);
        assert_eq!(pts, 1_234_567);
        assert_eq!(payload, au.data.as_slice());
    }

    #[test]
    fn short_buffer_is_not_a_valid_frame() {
        assert!(decode_au_frame(&[0, 0, 0]).is_none());
    }
}
