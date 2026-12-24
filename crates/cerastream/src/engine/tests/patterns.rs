use super::*;

#[path = "pattern_launch.rs"]
mod launch;

fn pad(engine: &Engine, id: &str) -> gst::Pad {
    let inner = engine.inner.lock();
    inner.session.as_ref().unwrap().leg_pad(id).unwrap().clone()
}

fn chain(engine: &Engine, id: &str) -> Vec<gst::Element> {
    let mut elements = Vec::new();
    let mut input = Some(pad(engine, id));
    while let Some(sink) = input {
        let element = sink.peer().unwrap().parent_element().unwrap();
        input = element.static_pad("sink");
        elements.push(element);
    }
    elements
}

async fn cold(engine: &Engine, id: &str) {
    let elements = chain(engine, id);
    tokio::time::timeout(Duration::from_secs(2), async {
        while elements
            .iter()
            .any(|e| e.current_state() != gst::State::Null)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("neither source nor converter should run");
}

fn pick(id: &str) -> SwitchInputParams {
    SwitchInputParams {
        input_id: id.into(),
        mode: InputMode::Manual,
    }
}

fn on_air(engine: &Engine, id: &str) {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert_eq!(session.active_encode().active_input.as_deref(), Some(id));
    assert_eq!(
        session.list_switch_targets().active_input.as_deref(),
        Some(id)
    );
    assert_eq!(
        session
            .switch
            .as_ref()
            .unwrap()
            .property::<gst::Pad>("active-pad"),
        *session.leg_pad(id).unwrap()
    );
}

/// Withholds frames, not events or state changes. The source can still shut down.
/// Answers when it stops one: a frame let through before that has left the switch.
fn withhold(pad: &gst::Pad) -> (gst::PadProbeId, tokio::sync::mpsc::Receiver<()>) {
    let (tx, stopped) = tokio::sync::mpsc::channel(1);
    let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let _ = tx.try_send(());
        gst::PadProbeReturn::Drop
    });
    (probe.unwrap(), stopped)
}

async fn pending(
    engine: &Arc<Engine>,
    id: &'static str,
) -> (
    gst::PadProbeId,
    tokio::task::JoinHandle<Result<cerastream_ipc::messages::SwitchInputResult, EngineError>>,
) {
    let (block, mut rx) = withhold(&pad(engine, id));
    let owner = engine.clone();
    let task = tokio::spawn(async move { owner.switch_input(pick(id)).await });
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    (block, task)
}

#[tokio::test]
async fn only_the_selected_pattern_runs_and_black_stays_hot() {
    let mut matrix = two_cameras("a-cam");
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    let engine = &matrix.engine;
    for id in ["a", "b"] {
        cold(engine, id).await;
    }
    let targets = engine.list_switch_targets().await.unwrap().switch_targets;
    assert_eq!(
        targets
            .iter()
            .map(|t| t.input_id.as_str())
            .collect::<Vec<_>>(),
        ["a-cam", "b-cam", "a", "b"]
    );
    for id in ["a", "b", "a", "b", "b-cam"] {
        engine.switch_input(pick(id)).await.unwrap();
        on_air(engine, id);
        assert!(chain(engine, STANDBY_LEG_ID)
            .iter()
            .all(|e| e.current_state() == gst::State::Playing));
    }
    cold(engine, "a").await;
    cold(engine, "b").await;
}

#[tokio::test]
async fn missing_first_frame_leaves_camera_live_and_allows_retry() {
    let mut matrix = two_cameras("a-cam");
    let (block, task) = pending(&matrix.engine, "a").await;
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    on_air(&matrix.engine, "a-cam");
    cold(&matrix.engine, "a").await;
    pad(&matrix.engine, "a").remove_probe(block);
    matrix.engine.switch_input(pick("a")).await.unwrap();
    on_air(&matrix.engine, "a");
}

#[tokio::test]
async fn newer_camera_or_pattern_supersedes_a_late_picture() {
    let matrix = two_cameras("a-cam");
    let engine = &matrix.engine;
    for id in ["b-cam", "b"] {
        let (block, task) = pending(engine, "a").await;
        engine.switch_input(pick(id)).await.unwrap();
        pad(engine, "a").remove_probe(block);
        assert!(task.await.unwrap().is_err());
        on_air(engine, id);
        cold(engine, "a").await;
    }
}

#[tokio::test]
async fn duplicate_pick_does_not_displace_camera_before_the_frame() {
    let matrix = two_cameras("a-cam");
    let engine = &matrix.engine;
    let (block, task) = pending(engine, "b").await;
    let second = engine.switch_input(pick("b"));
    tokio::pin!(second);
    tokio::select! {
        biased;
        result = &mut second => panic!("premature selection: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    on_air(engine, "a-cam");
    pad(engine, "b").remove_probe(block);
    second.await.unwrap();
    task.await.unwrap().unwrap();
    on_air(engine, "b");
}

#[tokio::test]
async fn loss_and_replug_keep_pending_choice() {
    let mut matrix = two_cameras("a-cam");
    let (block, task) = pending(&matrix.engine, "a").await;
    matrix.registry(vec![]);
    matrix.checkpoint(CaptureState::Standby, STANDBY_LEG_ID, &["a-cam", "b-cam"]);
    matrix.registry(vec![camera("a-cam", "image/jpeg")]);
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
    pad(&matrix.engine, "a").remove_probe(block);
    task.await.unwrap().unwrap();
    on_air(&matrix.engine, "a");
}

#[tokio::test]
async fn failed_pattern_on_black_reports_failure_without_ending_program() {
    let mut matrix = two_cameras("a-cam");
    let (_block, task) = pending(&matrix.engine, "b").await;
    matrix.registry(vec![]);
    on_air(&matrix.engine, STANDBY_LEG_ID);
    let source = chain(&matrix.engine, "b").pop().unwrap();
    source
        .post_message(
            gst::message::Error::builder(gst::ResourceError::Failed, "failed pattern")
                .src(&source)
                .build(),
        )
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(EngineError::Internal(_))));
    cold(&matrix.engine, "b").await;
    matrix.checkpoint(CaptureState::Standby, STANDBY_LEG_ID, &["a-cam", "b-cam"]);
    assert!(
        !matrix
            .engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .picture
            .graph
            .state
            .lock()
            .ended
    );
}

#[tokio::test]
async fn immediate_camera_and_hdmi_cuts_do_not_wait_for_pattern_or_new_frame() {
    let matrix = Matrix::streaming(
        vec![camera("usb", "image/jpeg"), camera("hdmi", "video/x-raw")],
        "usb",
    );
    let engine = &matrix.engine;
    for id in ["hdmi", "usb"] {
        let (block, warming) = pending(engine, "a").await;
        let input = pad(engine, id);
        let dropper = input
            .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
            .unwrap();
        let switch = engine.switch_input(pick(id));
        tokio::pin!(switch);
        // The existing reply can await gap measurement; the cut itself
        // must already be complete before the first suspension point.
        tokio::select! {
            biased;
            result = &mut switch => { result.unwrap(); },
            () = tokio::task::yield_now() => {
                on_air(engine, id);
                input.remove_probe(dropper);
                switch.await.unwrap();
            }
        }
        on_air(engine, id);
        assert!(warming.await.unwrap().is_err());
        pad(engine, "a").remove_probe(block);
    }
}

fn drop_frames(pad: &gst::Pad) -> gst::PadProbeId {
    pad.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
        .unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

fn shows(engine: &Engine, id: &str) -> bool {
    engine.inner.lock().session.as_ref().unwrap().active == id
}

fn announced(rx: &mut Rx) -> Vec<String> {
    let mut inputs = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::Switch { active_input, .. } = &event.params {
            inputs.push(active_input.clone());
        }
    }
    inputs
}

/// Black stands in for a camera that is still attached, so no rejoin brings it back.
#[tokio::test]
async fn a_camera_that_fell_silent_returns_after_the_picture_failed() {
    let mut matrix = two_cameras("a-cam");
    let engine = matrix.engine.clone();
    let silence = drop_frames(&pad(&engine, "a-cam"));
    let (_withheld, task) = pending(&engine, "a").await;
    until("black covers the silent camera", || {
        shows(&engine, STANDBY_LEG_ID)
    })
    .await;
    assert!(task.await.unwrap().is_err());
    on_air(&engine, STANDBY_LEG_ID);
    cold(&engine, "a").await;
    engine.capture_rebind_tick();
    on_air(&engine, STANDBY_LEG_ID);

    pad(&engine, "a-cam").remove_probe(silence);
    until("the camera is back", || {
        engine.capture_rebind_tick();
        shows(&engine, "a-cam")
    })
    .await;
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert_eq!(session.standby_since, None);
}

/// A pick that was replaced while its gap was measured must not have the last word.
#[tokio::test]
async fn only_the_choice_on_air_is_announced_and_not_before_its_first_picture() {
    let mut matrix = two_cameras("a-cam");
    let engine = matrix.engine.clone();
    announced(&mut matrix.rx);
    let (silence, mut silent) = withhold(&pad(&engine, "b-cam"));
    let silent = tokio::time::timeout(Duration::from_secs(2), silent.recv()).await;
    silent.expect("the camera plays").unwrap();
    let first = engine.switch_input(pick("b-cam"));
    tokio::pin!(first);
    tokio::select! {
        biased;
        result = &mut first => panic!("answered without a picture: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    on_air(&engine, "b-cam");
    assert_eq!(
        announced(&mut matrix.rx),
        [""; 0],
        "as before, not at the cut"
    );
    engine.switch_input(pick("a-cam")).await.unwrap();
    first.await.unwrap();
    assert_eq!(announced(&mut matrix.rx), ["a-cam"]);
    pad(&engine, "b-cam").remove_probe(silence);
    engine.switch_input(pick("a")).await.unwrap();
    assert_eq!(announced(&mut matrix.rx), ["a"]);
}

/// At the cut, a frame of the replaced camera can still be on its way out of the switch.
#[tokio::test]
async fn a_late_frame_of_the_replaced_camera_is_not_the_new_ones_first_picture() {
    let matrix = two_cameras("a-cam");
    let engine = matrix.engine.clone();
    let metrics = {
        let inner = engine.inner.lock();
        inner.session.as_ref().unwrap().metrics.clone()
    };
    let left = || metrics.lock().last_buffer;
    until("a-cam plays", || left().is_some()).await;
    // The switch waits for b-cam's picture while only a-cam's frames come out.
    let last = {
        let mut metrics = metrics.lock();
        let last = metrics.last_buffer;
        metrics.pending = Some((pad(&engine, "b-cam").name().into(), Instant::now()));
        last
    };
    until("another frame of a-cam leaves", || left() != last).await;
    assert!(metrics.lock().pending.is_some());
    engine.switch_input(pick("b-cam")).await.unwrap();
    assert!(metrics.lock().pending.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rapid_choices_end_on_the_last_one_with_the_program_running() {
    let mut matrix = two_cameras("a-cam");
    let engine = matrix.engine.clone();
    for last in ["a", "b", "a-cam", "b"] {
        let mut picks = tokio::task::JoinSet::new();
        for id in ["a", "b", "a", "a-cam", "a", "b", "b", "a", last] {
            let owner = engine.clone();
            // In order, and none waits for the one before it.
            let (begun, begins) = tokio::sync::oneshot::channel();
            picks.spawn(async move {
                let switch = owner.switch_input(pick(id));
                tokio::pin!(switch);
                tokio::select! {
                    biased;
                    result = &mut switch => result.map(drop),
                    () = async { let _ = begun.send(()); std::future::pending().await } => Ok(()),
                }
            });
            let _ = begins.await;
        }
        let results = picks.join_all().await;
        assert!(results.iter().any(Result::is_ok));
        on_air(&engine, last);
        for idle in ["a", "b"].into_iter().filter(|id| *id != last) {
            cold(&engine, idle).await;
        }
        matrix.checkpoint(CaptureState::Normal, last, &[]);
    }
}

/// One control connection carries the switch and what follows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_choice_gets_through_the_connection_of_a_waiting_one() {
    use cerastream_ipc::server::{bind_at, IpcServer};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let matrix = two_cameras("a-cam");
    let engine = &matrix.engine;
    let withheld = drop_frames(&pad(engine, "a"));
    let path = std::env::temp_dir().join(format!("cs-pat-{}.sock", std::process::id()));
    let server = IpcServer::with_default_handshake(engine.clone());
    let serving = tokio::spawn(server.serve(bind_at(&path).unwrap()));
    let (read, mut write) = tokio::net::UnixStream::connect(&path)
        .await
        .unwrap()
        .into_split();
    let calls = [
        (
            "hello",
            serde_json::json!({"protocol": "cerastream-ipc/1", "client": "test/1"}),
        ),
        ("switch-input", serde_json::json!({"input_id": "a"})),
        ("switch-input", serde_json::json!({"input_id": "b-cam"})),
    ];
    for (id, (method, params)) in calls.iter().enumerate() {
        let call =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
    }
    let mut lines = BufReader::new(read).lines();
    let mut replies = std::collections::BTreeMap::new();
    while replies.len() < calls.len() {
        let line = tokio::time::timeout(Duration::from_secs(4), lines.next_line()).await;
        let reply: serde_json::Value =
            serde_json::from_str(&line.unwrap().unwrap().unwrap()).unwrap();
        replies.insert(reply["id"].as_u64().unwrap(), reply);
    }
    // Refused as replaced, not after its own time limit.
    assert_eq!(replies[&1]["error"]["code"], -32008, "{}", replies[&1]);
    assert_eq!(
        replies[&2]["result"]["active_input"], "b-cam",
        "{}",
        replies[&2]
    );
    on_air(engine, "b-cam");
    pad(engine, "a").remove_probe(withheld);
    serving.abort();
    let _ = std::fs::remove_file(path);
}
