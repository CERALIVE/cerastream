//! Human-readable rendering of a resolved [`GraphSpec`] into its SELECTED launch
//! string.
//!
//! [`render_launch_string`] is the single source of truth for the byte-stable
//! textual dump the `pipeline_matrix` characterization diffs AND the board
//! byte-comparison echoes (`docs/adding-a-platform.md`) — proving the selection
//! mechanism produces identical device strings before/after a change. It
//! preserves every element (index, factory, name, role, ordered props) and every
//! link (with pads); `gst-launch` flat text cannot express demux/decode branching
//! without ambiguity, this can. Any format change here breaks that diff by design.

use std::fmt::Write as _;

use super::spec::{GraphSpec, Link};

#[must_use]
pub fn render_launch_string(g: &GraphSpec) -> String {
    let mut out = String::new();
    out.push_str("# elements (index: factory [name=…] [role=…] props…)\n");
    for (i, e) in g.elements.iter().enumerate() {
        let _ = write!(out, "#{i} {}", e.factory);
        if let Some(name) = &e.name {
            let _ = write!(out, " name={name}");
        }
        if let Some(role) = e.role {
            let _ = write!(out, " role={}", role.id());
        }
        for (k, v) in &e.props {
            let _ = write!(out, " {k}={v}");
        }
        out.push('\n');
    }
    out.push_str("# links (from[:pad] -> to[:pad])\n");
    for Link {
        from,
        from_pad,
        to,
        to_pad,
    } in &g.links
    {
        let fp = from_pad
            .as_deref()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let tp = to_pad
            .as_deref()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let _ = writeln!(out, "{from}{fp} -> {to}{tp}");
    }
    out
}
