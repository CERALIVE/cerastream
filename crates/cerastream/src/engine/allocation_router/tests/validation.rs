use super::*;

#[test]
fn contradictory_video_meta_alignment_is_refused() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let mut query = h.allocation(&h.input);
    query.remove_nth_allocation_meta(0);
    let meta = gst::Structure::builder("video-meta")
        .field("padding-top", 0u32)
        .field("padding-bottom", 8u32)
        .field("padding-left", 0u32)
        .field("padding-right", 0u32)
        .build();
    query.add_allocation_meta::<video::VideoMeta>(Some(&meta));
    assert!(!proposal::valid(&query, &h.router.route.contract));
}

#[test]
fn consistent_nonzero_alignment_is_preserved() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let mut query = h.allocation(&h.input);
    let pool = query.allocation_pools().next().unwrap().0.unwrap();
    let mut config = pool.config();
    config.set_params(Some(&h.caps), 6912, 0, 0);
    config.add_option("GstBufferPoolOptionVideoMeta");
    config.set_video_alignment(&video::VideoAlignment::new(0, 8, 0, 0, &[0; 4]));
    pool.set_config(config).unwrap();
    query.set_nth_allocation_pool(0, Some(&pool), 6912, 2, 0);
    query.remove_nth_allocation_meta(0);
    let meta = gst::Structure::builder("video-meta")
        .field("padding-top", 0u32)
        .field("padding-bottom", 8u32)
        .field("padding-left", 0u32)
        .field("padding-right", 0u32)
        .build();
    query.add_allocation_meta::<video::VideoMeta>(Some(&meta));
    assert!(proposal::valid(&query, &h.router.route.contract));
    assert_eq!(pool.config().video_alignment().unwrap().padding_bottom(), 8);
}
