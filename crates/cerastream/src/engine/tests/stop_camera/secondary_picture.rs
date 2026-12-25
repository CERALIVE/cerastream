use super::*;

async fn switch(cameras: &Cameras, spec: GraphSpec) -> (Peer, DiscoveredDevice) {
    let replacement = DiscoveredDevice::video("replacement", "/dev/video2");
    discover(
        &cameras.engine,
        &[&cameras.primary, &cameras.secondary, &replacement],
    );
    *cameras.engine.layout_test_spec.lock() = Some(named(&replacement.id, spec));
    let mut apply = Peer::connect(&cameras.server).await;
    apply
        .send(
            "change-config",
            json!({"stream_id":cameras.stream,"attempt_id":"swap",
                "composition":{"secondary_input_id":replacement.id,"layout":"pip-top-right"}}),
        )
        .await;
    (apply, replacement)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_accepts_a_first_picture_after_the_rejoin_window() {
    delayed_picture("650000").await;
    delayed_picture("1100000").await;
}

async fn delayed_picture(microseconds: &str) {
    let cameras = Cameras::new(true, source());
    let mut spec = GraphSpec::new();
    let video = spec.push(ElementSpec::new("videotestsrc").prop("num-buffers", "1"));
    let delay = spec.push(ElementSpec::new("identity").prop("sleep-time", microseconds));
    spec.link(video, delay);
    let (mut apply, replacement) = switch(&cameras, spec).await;
    let reply = apply.next_with_timeout(BOUND).await;
    assert_eq!(reply["result"]["phase"], "applied", "{reply}");
    assert!(cameras.has_leg(&replacement.id));
}

pub(super) fn silent(frames: &Frames) -> GraphSpec {
    let mut spec = frames.spec();
    let valve = spec.push(ElementSpec::new("valve").prop("drop", "true"));
    spec.link(valve - 1, valve);
    spec
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_secondary_exhausts_one_picture_budget_and_keeps_the_old_camera() {
    let cameras = Cameras::new(true, source());
    let frames = Frames::new("silent-deadline");
    let start = std::time::Instant::now();
    let (mut apply, replacement) = switch(&cameras, silent(&frames)).await;
    let reply = apply.next_with_timeout(Duration::from_secs(3)).await;
    assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(cameras.has_leg(&cameras.secondary.id));
    assert!(!cameras.has_leg(&replacement.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_and_operator_stop_do_not_wait_for_a_silent_secondary() {
    let cameras = Cameras::new(true, source());
    let frames = Frames::new("silent-swap");
    let (mut observer, _) = observe(&cameras.server).await;
    let mut control = Peer::connect(&cameras.server).await;
    let (mut apply, _) = switch(&cameras, silent(&frames)).await;
    timeout(BOUND, async {
        while frames.opens() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the probe never opened the replacement");
    timeout(Duration::from_secs(1), async {
        let listed = control.call("list-devices", Value::Null).await;
        assert!(listed.get("result").is_some(), "{listed}");
        assert!(cameras.has_leg(&cameras.secondary.id));
        let mut stop = cameras.matched_stop(&mut observer).await;
        assert_eq!(apply.next().await["result"]["reason"], "stopped");
        assert_eq!(stop.next().await["result"]["outcome"], "released");
    })
    .await
    .expect("control or Stop waited for the two-second picture deadline");
}
