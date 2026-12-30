use super::*;
use crate::engine::config_change_tests::kept_link::delivery::{decode, verify};
use crate::engine::config_change_tests::kept_link::Receiver;
use camera_pictures::Look;
use parking_lot::Mutex;

#[path = "boundary.rs"]
mod boundary;
#[path = "window.rs"]
mod evidence;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapted_rear_retimes_without_cut() {
    run(true, 1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_rear_retimes_without_cut() {
    run(false, 1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switched_front_resizes_without_cut() {
    run(false, 0, false).await;
}

#[path = "opening.rs"]
mod first_map;
#[path = "restart.rs"]
mod restart;
const IDS: [&str; 2] = ["front", "rear"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neither_offers_25() {
    run(true, 1, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returned_dual() {
    run(true, 0, false).await;
}

fn cameras(odd: bool, dual: bool) -> (DiscoveredDevice, DiscoveredDevice) {
    OWN.set(&[FULL]).unwrap();
    REAR.set(HD).unwrap();
    if odd {
        ODD.set((1920, 1080, 25)).unwrap();
    }
    if dual {
        drop(rig(&Fixture::new(), BOTH));
    } else {
        record_sizes(&[FULL, HD]);
    }
    camera_pictures::TAGS.set(()).unwrap();
    camera_pictures::watch(&[(0, FULL), (1, HD)]);
    let mut front = if dual {
        dual_format(BOTH)
    } else {
        device("front", "serial-A", &[FULL])
    };
    if dual {
        front.platform_hints = Default::default();
    }
    let rear = device("rear", "serial-B", &[HD]);
    (front, rear)
}

fn check_history(
    old: &evidence::Window,
    new: &evidence::Window,
    graphs: usize,
    dual: bool,
    adapted: bool,
) {
    assert!(old.range.end <= new.range.start);
    // This fixture uses x264, not a hardware encoder with mutable dimensions.
    assert!(old.generation < new.generation);
    assert_eq!(
        graphs,
        if dual {
            4
        } else if adapted {
            3
        } else {
            2
        }
    );
    assert!(old.rows.last().unwrap().0 < new.rows[0].0);
    camera_pictures::none_was_wrong().unwrap();
    for i in 0..2 {
        let sent = camera_pictures::sent(i);
        eprintln!("total {i} {sent}");
        assert!(
            sent <= camera_pictures::LIMIT,
            "INCONCLUSIVE exhausted unique pictures"
        );
    }
}

fn request(at: usize, adapted: bool, dual: bool, port: u16) -> serde_json::Value {
    let mut choice = json!({
        "pipeline": if at == 1 { "usb_mjpeg" } else { "v4l_mjpeg" },
        "failover_rate_policy": if adapted || at == 1 { "adapt" } else { "retime" },
        "picture_shape": null,"audio":{"mode":"default","codec":"aac"},
        "srt": {"host":"127.0.0.1","port":port,"latency_ms":200}
    });
    if dual {
        choice["pipeline"] = json!("usb_mjpeg");
        choice["input_mode"] = json!("mjpeg");
    }
    choice
}

async fn run(adapted: bool, at: usize, odd: bool) {
    if !isolated() {
        return;
    }

    let fixture = Fixture::new();
    let dual = adapted && at == 0;
    let (front, rear) = cameras(odd, dual);
    let epoch = Instant::now();
    let receiver = Receiver::measured();
    let engine = Arc::new(fixture.routed_engine(AudioBackend::Alsa));
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
    let choice = request(at, adapted, dual, receiver.port);
    camera_pictures::expect(vec![(1, Look::one(0))]);
    launch_as(&engine, choice).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    assert!(stream.1.is_none());
    let same_stream = || assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    check_output(&engine, "front", FULL, "1920x1080").await;
    eprintln!("start {} {stream:?}", epoch.elapsed().as_nanos());
    let mut phases = vec![(receiver.phase(&engine, 36), 0, "1920x1080", 30, 30)];
    camera_pictures::expect(vec![(1, Look::one(1))]);
    if adapted {
        lose_front(&engine, rear.clone()).await;
        // Rebind has selected rear, but the queued Adapt has not run yet.
        phases.push((receiver.phase(&engine, 36), 1, "1920x1080", 30, 30));
        run_pending(&engine).await;
        same_stream();
        check_output(&engine, "rear", HD, "1280x720").await;
        rejoin(&engine, front, rear).await;
    }
    same_stream();
    let before = if adapted { "1280x720" } else { "1920x1080" };
    if !dual {
        switch(&engine, "rear").await;
    }
    check_jpeg(&engine, "rear", HD, before, 30).await;
    phases.push((receiver.phase(&engine, 36), 1, before, 30, 30));
    if at == 0 {
        camera_pictures::expect(vec![(1, Look::one(0))]);
        switch(&engine, "front").await;
        if dual {
            applied(&engine, json!({"framerate":30})).await;
            still_chosen(&engine, "front", before, 30).await;
        }
        check_jpeg(&engine, "front", FULL, before, 30).await;
    }
    same_stream();

    let rig = evidence::Rig {
        engine: &engine,
        receiver: &receiver,
        epoch,
        at,
    };
    let old = rig.window("before", 30, before).await;
    same_stream();
    let (delta, after, rate) = if at == 1 {
        (json!({"framerate":25}), before, 25)
    } else {
        (json!({"resolution":"1280x720"}), "1280x720", 30)
    };
    eprintln!("apply {} {stream:?} {delta}", epoch.elapsed().as_nanos());
    let reply = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    eprintln!("reply {} {reply:?}", epoch.elapsed().as_nanos());
    assert_eq!(reply.phase, ConfigChangePhase::Applied);
    assert_eq!(reply.state, StreamState::Streaming);
    same_stream();
    still_chosen(&engine, IDS[at], after, rate).await;
    let new = rig.window("after", rate, after).await;
    same_stream();
    let bytes = receiver.stop_and_finish(&engine, epoch).await;

    check_history(&old, &new, bytes.graphs(), dual, adapted);
    for (window, size, fps) in [(&old, before, 30), (&new, after, rate)] {
        let selected = &bytes[window.range.clone()][window.cut.bytes.clone()];
        inspect(selected, window, (at, size, fps));
        phases.push((window.range.clone(), at, size, fps, 30));
    }
    verify(&bytes, camera_pictures::picture, &phases);
}

fn inspect(bytes: &[u8], window: &evidence::Window, (at, size, fps): (usize, &str, i32)) {
    let mut frames = Vec::new();
    decode(bytes, |caps, buffer| {
        let row = caps.structure(0).unwrap();
        let w = row.get::<i32>("width").unwrap();
        let h = row.get::<i32>("height").unwrap();

        let pts = buffer.pts().unwrap().nseconds();
        let (camera, n) = camera_pictures::picture(caps, buffer).unwrap_or_else(|| {
            panic!(
                "bad received tag  ordinal={} pts={pts} size={w}x{h}",
                frames.len()
            )
        });

        assert_eq!((camera, format!("{w}x{h}")), (at, size.to_owned()));
        assert_eq!(
            window.cut.pts.get(frames.len()),
            Some(&pts),
            "wrong PES clock"
        );
        frames.push((n, pts));
    });
    let hz = usize::try_from(fps).unwrap();
    assert!(
        frames.len() > hz,
        "incomplete decoder output: {}",
        frames.len()
    );
    assert_eq!(
        frames.len(),
        window.cut.pts.len(),
        "missing complete picture"
    );
    for pair in frames.windows(2) {
        let step = pair[1].0.checked_sub(pair[0].0).unwrap();
        assert!(step == 1 || (hz == 25 && step == 2), "mark step {step}");
        let dt = pair[1].1.checked_sub(pair[0].1).unwrap();
        assert!(
            dt.abs_diff(1_000_000_000 / u64::try_from(fps).unwrap()) <= 12_000,
            "{dt}"
        );
    }
    for second in frames.windows(hz + 1) {
        assert_eq!(second[hz].0 - second[0].0, 30);
    }
    let mut matches = window
        .rows
        .windows(frames.len())
        .enumerate()
        .filter(|(_, run)| {
            run.iter().zip(&frames).all(|(&(n, t, _), &(m, u))| {
                n == m
                    && t.checked_sub(run[0].1)
                        .is_some_and(|d| d.abs_diff(u - frames[0].1) <= 12_000)
            })
        });
    let (index, run) = matches
        .next()
        .expect("no matching graph-local encoder sequence");
    assert!(matches.next().is_none(), "ambiguous sequence");
    let newest = run.last().unwrap();
    let lag = window.arrived.checked_duration_since(newest.2).unwrap();
    eprintln!("tail  {} {}", newest.0, lag.as_nanos());
    assert!(
        lag < Duration::from_millis(1500),
        "INCONCLUSIVE old receiver tail"
    );
    eprintln!("linked  {index} {} {} {}", run.len(), run[0].1, frames[0].1);
}
