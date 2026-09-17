use gstreamer as gst;
use gstreamer_video as video;
use video::prelude::*;

use super::contract::Contract;

pub(super) fn compatible_request(caps: &gst::CapsRef, contract: &Contract) -> bool {
    // Videorate forwards its input cadence; allocation still describes the same pixels.
    let mut layout_caps = contract.caps.clone();
    let Some(layout) = layout_caps.make_mut().structure_mut(0) else {
        return false;
    };
    layout.remove_field("framerate");
    caps.is_fixed()
        && caps.is_subset(&layout_caps)
        && caps.features(0).is_some_and(|features| {
            !features.is_any()
                && features.size() == 1
                && features.contains(gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY)
        })
        && video::VideoInfo::from_caps(caps).is_ok_and(|info| {
            info.format() == video::VideoFormat::Nv12
                && info.interlace_mode() == video::VideoInterlaceMode::Progressive
                && info.fps().numer() > 0
        })
}

pub(super) fn valid(query: &gst::query::Allocation, contract: &Contract) -> bool {
    let Some(caps) = query.caps() else {
        return false;
    };
    if !compatible_request(caps, contract) {
        return false;
    }
    let Ok(mut info) = video::VideoInfo::from_caps(caps) else {
        return false;
    };
    let pools: Vec<_> = query.allocation_pools().collect();
    let params: Vec<_> = query.allocation_params().collect();
    let ([(Some(pool), size, min, max)], [(Some(allocator), parameters)]) =
        (pools.as_slice(), params.as_slice())
    else {
        return false;
    };
    let Some(allocator_type) = contract
        .allocator_type
        .or_else(|| gst::glib::Type::from_name("GstDmaBufAllocator"))
    else {
        return false;
    };
    if !allocator.type_().is_a(allocator_type)
        || usize::try_from(*size).map_or(true, |size| size < info.size())
        || (*max != 0 && *max < *min)
    {
        return false;
    }
    let config = pool.config();
    let Some((Some(pool_caps), pool_size, _, _)) = config.params() else {
        return false;
    };
    let Some((Some(pool_allocator), pool_parameters)) = config.allocator() else {
        return false;
    };
    let Some(mut alignment) = config.video_alignment() else {
        return false;
    };
    let Some((_, Some(meta))) = query
        .allocation_metas()
        .find(|(api, _)| *api == <video::VideoMeta as gst::MetaAPI>::meta_api())
    else {
        return false;
    };
    let padding_matches = [
        ("padding-top", alignment.padding_top()),
        ("padding-bottom", alignment.padding_bottom()),
        ("padding-left", alignment.padding_left()),
        ("padding-right", alignment.padding_right()),
    ]
    .iter()
    .all(|(field, padding)| meta.get::<u32>(*field).ok() == Some(*padding));
    pool_caps.as_ref() == caps
        && pool_size == *size
        && pool_allocator == *allocator
        && pool_parameters == *parameters
        && parameters.prefix() == 0
        && padding_matches
        && info.align(&mut alignment).is_ok()
        && usize::try_from(pool_size).is_ok_and(|size| size >= info.size())
        && config.has_option("GstBufferPoolOptionVideoAlignment")
        && query.find_allocation_meta::<video::VideoMeta>().is_some()
}
