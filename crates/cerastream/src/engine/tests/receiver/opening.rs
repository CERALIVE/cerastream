use super::*;
use crate::engine::config_change_tests::kept_link::delivery::opening;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_aac_arrives_after_the_video_clock_before_the_first_picture() {
    run_order(66).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_first_keeps_the_clock_when_aac_joins() {
    run_order(65).await;
}

async fn run_order(first: u16) {
    if !isolated() {
        return;
    }
    let f = Fixture::new();
    OWN.set(&[HD]).unwrap();
    record_sizes(&[HD]);
    camera_pictures::TAGS.set(()).unwrap();
    camera_pictures::watch(&[(0, HD)]);
    camera_pictures::expect(vec![(1, Look::one(0))]);
    let engine = Arc::new(f.routed_engine(AudioBackend::Alsa));
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", &[HD]));
    opening::lead(first);
    let epoch = Instant::now();
    let receiver = Receiver::measured();
    launch_as(&engine,json!({"pipeline":"v4l_mjpeg","picture_shape":null,"resolution":"1280x720",
       "audio":{"mode":"default","codec":"aac"},"srt":{"host":"127.0.0.1","port":receiver.port,"latency_ms":200}})).await;
    let phase = receiver.phase(&engine, 36);
    let bytes = receiver.stop_and_finish(&engine, epoch).await;
    opening::ordered(&bytes, first);
    verify(
        &bytes,
        camera_pictures::picture,
        &[(phase, 0, "1280x720", 30, 30)],
    );
}
