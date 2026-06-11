//! Wire framing for the preview WebSocket: H.264 access-unit binary frames and
//! the JSON codec-config / metadata messages a WebCodecs `VideoDecoder` (or an
//! MSE `SourceBuffer`) needs to decode them.
//!
//! Pure logic — no GStreamer, no async — so the framing/codec contract is unit
//! tested directly. The gst preview leg ([`super::leg`]) produces [`AccessUnit`]s
//! and the server ([`super::server`]) frames them with the helpers here.

use base64::Engine as _;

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
    Mse {
        mime: String,
        init_segment: Vec<u8>,
    },
}

impl CodecConfig {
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
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let value = match self {
            CodecConfig::WebCodecs {
                codec,
                description,
                coded_width,
                coded_height,
            } => serde_json::json!({
                "type": "codec-config",
                "tier": "webcodecs",
                "codec": codec,
                "description": b64(description),
                "coded_width": coded_width,
                "coded_height": coded_height,
            }),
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

#[cfg(test)]
mod tests {
    use super::*;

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
