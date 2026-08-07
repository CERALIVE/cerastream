//! The normalized, comparable identity of a graph — the equivalence relation the
//! 126-fixture corpus is checked against.
//!
//! A signature captures what makes two graphs the *same pipeline*: the element
//! factories, their semantic roles, the full normalized caps of every capsfilter
//! (media type, features, width, height, framerate, format, profile, channels,
//! rate), source-identifying properties (device, location, uri, index, …), the
//! audio encoder and its bitrate, and the complete link topology including
//! demux/decode branch pads and the mux fan-in.
//!
//! It deliberately abstracts two classes of property that do not change graph
//! identity or boot parity, so the builder is judged on structure rather than on
//! reproducing hand-tuned constants:
//!   * encoder rate-control tuning (`qp-range`, `gop`, `preset-level`,
//!     `control-rate`, `rc-mode`, `iframeinterval`, …), and
//!   * queue buffering constants and element-internal knobs (`max-size-*`,
//!     `interpolation-method`, `config-interval`, `signal-handoffs`, …).
//!
//! Resolution carried on an encoder (e.g. `mpph265enc width=… height=…`) is
//! **not** abstracted — it is part of the graph's identity.

use std::collections::BTreeMap;

use super::spec::{GraphSpec, Role};

/// Property keys excluded from the signature: encoder rate-control tuning, queue
/// buffering constants, and element-internal knobs. Matched case-insensitively.
const EXCLUDED_PROPS: &[&str] = &[
    "qp-range",
    "qp-max",
    "rc-mode",
    "preset-level",
    "control-rate",
    "maxperf-enable",
    "enabletwopasscbr",
    "insert-sps-pps",
    "iframeinterval",
    "gop",
    "gop-size",
    "rate-control",
    "target-usage",
    "low-latency",
    "zero-copy-pkt",
    "key-int-max",
    "speed-preset",
    "max-size-time",
    "max-size-buffers",
    "max-size-bytes",
    "buffer-size",
    "sinc-filter-mode",
    "quality",
    "signal-handoffs",
    "config-interval",
    "interpolation-method",
    "mjpeg",
    "enable-max-performance",
    "format",
    "left-to-right",
    "drop-buffer-flags",
];

fn is_excluded(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    EXCLUDED_PROPS.contains(&k.as_str())
}

/// Strip one matching pair of surrounding quotes, if present.
fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

/// Canonicalize a caps string: `mediatype(features)|sorted,fields`. Field order
/// and surrounding whitespace are normalized; `TRUE`/`FALSE` casing is folded.
fn normalize_caps(caps: &str) -> String {
    let caps = caps.trim();
    let (head, rest) = match caps.find(',') {
        Some(idx) => (&caps[..idx], Some(&caps[idx + 1..])),
        None => (caps, None),
    };
    let head = head.trim();
    let mut fields: Vec<String> = Vec::new();
    if let Some(rest) = rest {
        for field in rest.split(',') {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            if let Some((k, v)) = field.split_once('=') {
                fields.push(format!("{}={}", k.trim(), normalize_scalar(v.trim())));
            } else {
                fields.push(field.to_string());
            }
        }
    }
    fields.sort();
    if fields.is_empty() {
        head.to_string()
    } else {
        format!("{head}|{}", fields.join(","))
    }
}

/// Normalize a scalar property value: unquote and fold boolean casing.
fn normalize_scalar(value: &str) -> String {
    let v = unquote(value.trim());
    match v.to_ascii_lowercase().as_str() {
        "true" => "true".to_string(),
        "false" => "false".to_string(),
        _ => v.to_string(),
    }
}

/// A normalized node: a stable id, its factory, and its signature-relevant props.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SigNode {
    pub id: String,
    pub factory: String,
    pub props: BTreeMap<String, String>,
}

/// A normalized directed link between two nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SigEdge {
    pub from: String,
    pub from_pad: Option<String>,
    pub to: String,
    pub to_pad: Option<String>,
}

/// The normalized identity of a graph. Equality is the equivalence relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSignature {
    pub nodes: Vec<SigNode>,
    pub edges: Vec<SigEdge>,
}

impl GraphSpec {
    /// Derive the normalized [`GraphSignature`]. This is the single equivalence
    /// function applied to both the builder's output and the parsed fixture.
    #[must_use]
    pub fn signature(&self) -> GraphSignature {
        let ids = self.node_ids();

        let mut nodes: Vec<SigNode> = self
            .elements
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut props = BTreeMap::new();
                for (k, v) in &e.props {
                    if k == "name" || is_excluded(k) {
                        continue;
                    }
                    let value = if k == "caps" {
                        normalize_caps(v)
                    } else {
                        normalize_scalar(v)
                    };
                    props.insert(k.to_ascii_lowercase(), value);
                }
                SigNode {
                    id: ids[i].clone(),
                    factory: e.factory.clone(),
                    props,
                }
            })
            .collect();
        nodes.sort();

        let mut edges: Vec<SigEdge> = self
            .links
            .iter()
            .map(|l| SigEdge {
                from: ids[l.from].clone(),
                from_pad: l.from_pad.clone(),
                to: ids[l.to].clone(),
                to_pad: l.to_pad.clone(),
            })
            .collect();
        edges.sort();

        GraphSignature { nodes, edges }
    }

    /// Assign each element a stable id: its inferred role, else `factory#ordinal`
    /// (ordinal = position among same-factory elements, in declaration order).
    fn node_ids(&self) -> Vec<String> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        self.elements
            .iter()
            .map(|e| {
                let ordinal = counts.entry(e.factory.as_str()).or_insert(0);
                let this = *ordinal;
                *ordinal += 1;
                match infer_role(&e.factory, e.name.as_deref()) {
                    Some(role) => role.id().to_string(),
                    None => format!("{}#{this}", e.factory),
                }
            })
            .collect()
    }
}

/// Infer a node's semantic role from its factory and GStreamer name. Used for
/// signature ids so the builder and the fixture parser agree regardless of the
/// internal element names a fixture happens to use (e.g. `decode` vs `decoder`).
#[must_use]
pub fn infer_role(factory: &str, name: Option<&str>) -> Option<Role> {
    if let Some(name) = name {
        match name {
            "overlay" => return Some(Role::Overlay),
            "venc_bps" | "venc_kbps" => return Some(Role::Encoder),
            "mux" => return Some(Role::Mux),
            "appsink" => return Some(Role::ProgramSink),
            "v_delay" => return Some(Role::VideoDelay),
            "a_delay" => return Some(Role::AudioDelay),
            "ptsfixup" => return Some(Role::PtsFixup),
            _ => {}
        }
    }
    match factory {
        "flvdemux" | "tsdemux" => Some(Role::Demux),
        "decodebin" => Some(Role::Decode),
        "voaacenc" | "avenc_aac" | "opusenc" => Some(Role::AudioEncoder),
        "alsasrc" | "audiotestsrc" => Some(Role::AudioSource),
        "v4l2src" | "libuvch264src" | "videotestsrc" | "rtmpsrc" | "udpsrc" | "srtsrc"
        | "decklinkvideosrc" => Some(Role::VideoSource),
        _ => None,
    }
}

impl GraphSignature {
    /// A human-readable diff against `other` (the corpus oracle), or `None` when
    /// the two are equivalent. Used by the corpus test to report failures.
    #[must_use]
    pub fn diff(&self, other: &GraphSignature) -> Option<String> {
        if self == other {
            return None;
        }
        let mut out = String::new();
        let self_ids: BTreeMap<&str, &SigNode> =
            self.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let other_ids: BTreeMap<&str, &SigNode> =
            other.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        for (id, node) in &other_ids {
            match self_ids.get(id) {
                None => out.push_str(&format!("  - missing node: {id} ({})\n", node.factory)),
                Some(mine) if mine != node => {
                    out.push_str(&format!(
                        "  ~ node {id}: built {:?} vs fixture {:?}\n",
                        mine.props, node.props
                    ));
                }
                Some(_) => {}
            }
        }
        for (id, node) in &self_ids {
            if !other_ids.contains_key(id) {
                out.push_str(&format!("  + extra node: {id} ({})\n", node.factory));
            }
        }

        let self_edges: Vec<String> = self.edges.iter().map(edge_str).collect();
        let other_edges: Vec<String> = other.edges.iter().map(edge_str).collect();
        for e in &other_edges {
            if !self_edges.contains(e) {
                out.push_str(&format!("  - missing edge: {e}\n"));
            }
        }
        for e in &self_edges {
            if !other_edges.contains(e) {
                out.push_str(&format!("  + extra edge: {e}\n"));
            }
        }
        Some(out)
    }
}

fn edge_str(e: &SigEdge) -> String {
    let fp = e.from_pad.as_deref().unwrap_or("");
    let tp = e.to_pad.as_deref().unwrap_or("");
    format!("{}.{fp} -> {}.{tp}", e.from, e.to)
}
