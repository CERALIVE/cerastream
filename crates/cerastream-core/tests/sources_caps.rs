//! Caps probing (the `gst` feature): a fixture device caps with known
//! resolutions and frame rates summarizes into a list-devices entry that carries
//! those resolutions and frame rates. Exercises the real `GstCaps` flattening
//! (`summarize_caps`) — single fractions, fraction *lists*, and multiple media
//! structures — the device monitor runs on every discovered device.

#![cfg(feature = "gst")]

use std::str::FromStr;

use cerastream_core::sources::summarize_caps;
use gstreamer as gst;

#[test]
fn known_device_caps_summarize_to_resolutions_and_framerates() {
    gst::init().expect("gst init");

    // A UVC capture device's caps shape (RØDE HDMI-to-USB): raw + MJPEG, several
    // discrete resolutions, and a framerate *list* on the top mode.
    let caps = gst::Caps::from_str(
        "video/x-raw, format=YUY2, width=1920, height=1080, framerate={ 60/1, 30/1 }; \
         video/x-raw, format=YUY2, width=1280, height=720, framerate=60/1; \
         image/jpeg, width=1280, height=720, framerate=30/1",
    )
    .expect("parse fixture caps");

    let summary = summarize_caps(&caps);

    assert!(summary.media_types.contains(&"video/x-raw".to_string()));
    assert!(summary.media_types.contains(&"image/jpeg".to_string()));

    assert!(summary.resolutions.contains(&(1920, 1080)));
    assert!(summary.resolutions.contains(&(1280, 720)));
    assert_eq!(
        summary.resolutions.first(),
        Some(&(1920, 1080)),
        "largest resolution lists first"
    );

    assert!(summary.framerates.contains(&"60/1".to_string()));
    assert!(summary.framerates.contains(&"30/1".to_string()));
    assert_eq!(
        summary.framerates.first(),
        Some(&"60/1".to_string()),
        "highest framerate lists first"
    );

    assert!(!summary.is_empty());
}

#[test]
fn integer_range_dimensions_take_the_maximum() {
    gst::init().expect("gst init");

    // v4l2loopback-style caps expose width/height as ranges, not fixed ints.
    let caps =
        gst::Caps::from_str("video/x-raw, width=[ 1, 1920 ], height=[ 1, 1080 ], framerate=30/1")
            .expect("parse range caps");

    let summary = summarize_caps(&caps);
    assert_eq!(summary.resolutions, vec![(1920, 1080)]);
    assert_eq!(summary.framerates, vec!["30/1".to_string()]);
}
