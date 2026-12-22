//! A manual pad switch does not rewrite Start. Read the camera before
//! retiring the graph so an output edit cannot turn it into a fresh pick.
use super::{
    owns, CameraPreference, CaptureDeviceKind, DiscoveredDevice, OrientationOwner, StartParams,
};
use crate::engine::Session;
use cerastream_core::graph::{config_mapping, Resolution};
use cerastream_ipc::messages::{ChangeConfigParams, RunningCamera};
use gstreamer::{self as gst, prelude::*};

fn observed(id: &str, key: &Option<String>, source: &gst::Element) -> Option<RunningCamera> {
    let caps = source.static_pad("src")?.current_caps()?;
    let row = caps.structure(0)?;
    let family = match row.name().as_str() {
        "image/jpeg" => CaptureDeviceKind::Mjpeg,
        "video/x-h264" => CaptureDeviceKind::UvcH264,
        "video/x-h265" => CaptureDeviceKind::UvcH265,
        _ => return None,
    };
    let fps = row.get::<gst::Fraction>("framerate").ok()?;
    let positive = |v: i32| u32::try_from(v).ok().filter(|n| *n > 0);
    Some(RunningCamera {
        id: id.to_owned(),
        identity: key.clone(),
        family,
        mode: (
            positive(row.get("width").ok()?)?,
            positive(row.get("height").ok()?)?,
            positive(fps.numer())?,
            positive(fps.denom())?,
        ),
    })
}

impl Session {
    pub(in crate::engine) fn remember_running_cameras(&self, params: &mut StartParams) {
        let Some(owner) = params.orientation_owner.as_mut() else {
            return;
        };
        let Some(ctx) = self.rebind.as_ref() else {
            return;
        };
        owner.running = self
            .legs
            .iter()
            .filter(|leg| leg.is_capture)
            .filter_map(|leg| {
                observed(
                    &leg.id,
                    ctx.capture_keys.get(&leg.id)?,
                    leg.elements.first()?,
                )
            })
            .collect();
        // This graph was built after the clear, so it shows the default the camera
        // took. Bind that one: a later change must not choose again.
        if owner.cleared {
            let ran = |c: &&RunningCamera| c.id == owner.id && c.identity == owner.identity;
            if let Some(family) = owner.running.iter().find(ran).map(|c| c.family) {
                (owner.family, owner.cleared) = (family, false);
            }
        }
    }
}

pub(super) fn apply_delta(
    owner: &mut OrientationOwner,
    delta: &ChangeConfigParams,
    device: &DiscoveredDevice,
) {
    owner.running.retain(|c| {
        if !owns(&c.id, &c.identity, device) {
            return true;
        }
        if delta
            .input_mode
            .is_some_and(|choice| choice != Some(c.family))
            || delta.pipeline.as_deref().is_some_and(|p| p != "auto")
        {
            return false;
        }
        let (w, h, n, d) = c.mode;
        let fits = delta
            .resolution
            .as_deref()
            .and_then(|v| config_mapping::resolution_from_wire(v).ok())
            .is_none_or(|tier| {
                let (x, y) = tier.dims();
                w.max(h) <= x && w.min(h) <= y
            });
        fits && delta
            .framerate
            .and_then(|rate| config_mapping::framerate_from_wire(rate).ok())
            .and_then(|rate| super::rate_value(rate.fraction()))
            .is_none_or(|rate| f64::from(n) / f64::from(d) <= rate)
    });
}

pub(super) fn bindings(owner: &OrientationOwner) -> Vec<CameraPreference> {
    owner
        .running
        .iter()
        .filter_map(|c| {
            let family = super::devices::family_from_wire_kind(c.family)?;
            Some(CameraPreference {
                id: c.id.clone(),
                identity: c.identity.clone(),
                media: Some(super::devices::family_media_type(family)),
                opened: Some(c.mode),
                portrait: c.mode.1 > c.mode.0,
                resolution: None,
                framerate: None,
                default_size: Resolution::P1080,
            })
        })
        .collect()
}
