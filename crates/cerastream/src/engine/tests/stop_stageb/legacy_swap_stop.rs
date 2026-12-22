//! Drive each exit RPC (legacy `stop`, `cancel-start`, targeted `stop`) while
//! Apply is held at the layout/commit boundary.

use super::*;
use crate::engine::composition::{SWAP_WRITTEN_HELD, WRITE_PANIC};
use crate::engine::start_attempt::AttemptOwner;
use std::sync::atomic::Ordering;

enum Exit {
    Stop,
    CancelStart,
    TargetedStop,
}

#[derive(Clone, Copy)]
enum At {
    FirstWrite,
    PartialWrite,
    PanickingWrite,
    Written,
    Installed,
}

async fn start_swap_at(swap: &CameraSwap, apply: &mut Peer, at: At) -> mpsc::Sender<()> {
    let (at_barrier, resume_write) = match at {
        At::FirstWrite | At::PartialWrite | At::PanickingWrite => hold_next_write(&swap.sink),
        At::Written | At::Installed => {
            let (entered, reached) = oneshot::channel();
            let (resume, wait) = mpsc::channel();
            let barrier = match at {
                At::Written => &SWAP_WRITTEN_HELD,
                _ => &INSTALLED_HELD,
            };
            barrier.lock().push((swap.sink.clone(), (entered, wait)));
            (reached, resume)
        }
    };
    let partial =
        matches!(at, At::PartialWrite | At::PanickingWrite).then(|| hold_next_write(&swap.sink));
    if matches!(at, At::PanickingWrite) {
        WRITE_PANIC.lock().push((swap.sink.clone(), 1));
    }
    if matches!(at, At::PartialWrite) {
        WRITE_REFUSED
            .lock()
            .push((swap.sink.clone(), CompositionProperty::Alpha(0.5)));
    }
    let mut request = swap.change("swap");
    request["receipt"] = json!(true);
    apply.send("change-config", request).await;
    timeout(BOUND, at_barrier)
        .await
        .expect("swap reached its barrier")
        .unwrap();
    match partial {
        Some((reached, resume)) => {
            resume_write.send(()).unwrap();
            timeout(BOUND, reached)
                .await
                .expect("swap reached its second setter")
                .unwrap();
            resume
        }
        None => resume_write,
    }
}

async fn swap_interleaved_with_exit(exit: Exit, at: At) {
    let mut swap = CameraSwap::new(true);
    let mut stopper = Peer::connect(&swap.server).await;
    let (method, params, stop_result) = match exit {
        Exit::Stop => ("stop", Value::Null, json!({"state":"idle"})),
        Exit::CancelStart => {
            swap.stream = stopper.prepare().await;
            let id = serde_json::from_value(swap.stream.clone()).unwrap();
            let mut inner = swap.engine.inner.lock();
            let connection = inner.reservations.connection_for_test(&id);
            inner.reservations.consume(&id);
            inner.legacy_stream = None;
            let owner = AttemptOwner::new(id, connection);
            owner.committed.store(true, Ordering::Relaxed);
            owner.mark_committed();
            inner.attempt_owner = Some(owner);
            let params = json!({"attempt_id":swap.stream});
            ("cancel-start", params.clone(), params)
        }
        Exit::TargetedStop => (
            "stop",
            json!({"attempt_id":swap.stream,"cause":"operator"}),
            json!({"state":"idle","attempt_id":swap.stream,"outcome":"released"}),
        ),
    };
    let mut status = watch(&swap.server).await;
    let mut apply = Peer::connect(&swap.server).await;
    let key = receipt_key(&swap.stream, "swap");
    let resume = start_swap_at(&swap, &mut apply, at).await;

    stopper.send(method, params).await;
    // The authority frame alone can precede the legacy Stop's lifecycle lock.
    // Select the frame with the original graph already in retirement.
    let mut frames = frames_until(&swap.engine, &mut status, |frame| {
        let inner = swap.engine.inner.lock();
        frame["state"] == "stopping"
            && frame["stream_id"] == swap.stream
            && inner.session.is_none()
            && inner.retiring.is_some()
    })
    .await;
    let at_stop = afresh(&swap.server, "get-change-receipt", key.clone()).await;
    resume.send(()).unwrap();
    let reply = apply.next_with_timeout(BOUND).await;
    let ended = stopper.next_with_timeout(BOUND).await;
    frames.extend(frames_until(&swap.engine, &mut status, vacant).await);
    let retained = afresh(&swap.server, "get-change-receipt", key).await;

    let installed = matches!(at, At::Installed);
    let (phase, reason, receipt) = if installed {
        (
            "applied",
            None,
            json!({"status":"settled","phase":"applied"}),
        )
    } else {
        (
            "rollback_failed",
            Some("stopped"),
            json!({
                "status":"settled","phase":"rollback_failed","reason":"stopped"
            }),
        )
    };
    assert_terminal(&reply["result"], phase, reason);
    // The stream was retired before the reply, installed or not: the reply
    // reads the engine's state, never a stale `streaming`.
    assert!(
        matches!(reply["result"]["state"].as_str(), Some("stopping" | "idle")),
        "{reply}"
    );
    if !installed {
        assert!(!written(&swap.writes).0.contains(&swap.current.layout));
    }
    assert_eq!(ended["result"], stop_result, "{ended}");
    assert_eq!(at_stop["result"], receipt, "{at_stop}");
    assert_eq!(retained["result"], receipt, "{retained}");
    let published = terminals(&frames, "swap");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], phase, reason);
    if !installed {
        let stopping = frames
            .iter()
            .position(|f| f["state"] == "stopping")
            .unwrap();
        assert_eq!(terminals(&frames[..stopping], "swap"), published);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_before_first_layout_setter_settles_swap() {
    swap_interleaved_with_exit(Exit::Stop, At::FirstWrite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_start_during_a_partial_layout_settles_swap() {
    swap_interleaved_with_exit(Exit::CancelStart, At::PartialWrite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_wins_over_a_panicking_layout_setter() {
    swap_interleaved_with_exit(Exit::Stop, At::PanickingWrite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_after_layout_write_but_before_install_settles_swap() {
    swap_interleaved_with_exit(Exit::Stop, At::Written).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_start_after_layout_write_but_before_install_settles_swap() {
    swap_interleaved_with_exit(Exit::CancelStart, At::Written).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_after_install_preserves_the_swap_verdict() {
    swap_interleaved_with_exit(Exit::Stop, At::Installed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_start_after_install_preserves_the_swap_verdict() {
    swap_interleaved_with_exit(Exit::CancelStart, At::Installed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targeted_stop_after_install_preserves_the_swap_verdict() {
    swap_interleaved_with_exit(Exit::TargetedStop, At::Installed).await;
}

/// Control for the installed cases: the same held install with no exit still
/// replies `streaming`, the state the engine keeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swap_installed_without_an_exit_replies_streaming() {
    let swap = CameraSwap::new(true);
    let mut apply = Peer::connect(&swap.server).await;
    let resume = start_swap_at(&swap, &mut apply, At::Installed).await;
    resume.send(()).unwrap();
    let reply = apply.next_with_timeout(BOUND).await;
    let key = receipt_key(&swap.stream, "swap");
    let receipt = afresh(&swap.server, "get-change-receipt", key).await;

    assert_terminal(&reply["result"], "applied", None);
    assert_eq!(reply["result"]["state"], "streaming", "{reply}");
    assert_eq!(swap.engine.inner.lock().state, StreamState::Streaming);
    let settled = json!({"status":"settled","phase":"applied"});
    assert_eq!(receipt["result"], settled, "{receipt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_quarantine_settles_swap_even_without_lifecycle() {
    let swap = CameraSwap::new(true);
    *swap.engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    // The release that follows is held, so the reply's state never races it.
    let (entered, handing_back) = mpsc::channel();
    let (release, held) = mpsc::channel();
    *swap.engine.runner.seams.handback.lock() = Some((entered, held));
    let mut status = watch(&swap.server).await;
    let mut apply = Peer::connect(&swap.server).await;
    let mut stopper = Peer::connect(&swap.server).await;
    let (at_write, resume) = hold_next_write(&swap.sink);
    let key = receipt_key(&swap.stream, "swap");
    let mut request = swap.change("swap");
    request["receipt"] = json!(true);
    apply.send("change-config", request).await;
    timeout(BOUND, at_write).await.unwrap().unwrap();
    let lifecycle = swap.engine.lifecycle.lock().await;
    stopper.send("stop", Value::Null).await;
    let frames = frames_until(&swap.engine, &mut status, |frame| {
        frame["last_end"]["stream_id"] == swap.stream
    })
    .await;
    let at_stop = afresh(&swap.server, "get-change-receipt", key.clone()).await;
    let stop = stopper.next_with_timeout(BOUND).await;
    drop(lifecycle);
    resume.send(()).unwrap();
    let reply = apply.next_with_timeout(BOUND).await;
    let retained = afresh(&swap.server, "get-change-receipt", key).await;

    assert_end(
        frames.last().unwrap(),
        &swap.stream,
        "quarantined",
        "client",
    );
    assert!(stop.get("error").is_some(), "{stop}");
    assert_terminal(&reply["result"], "rollback_failed", Some("stopped"));
    assert_eq!(reply["result"]["state"], "stopping", "{reply}");
    let receipt = json!({"status":"settled","phase":"rollback_failed","reason":"stopped"});
    assert_eq!(at_stop["result"], receipt, "{at_stop}");
    assert_eq!(retained["result"], receipt, "{retained}");
    let published = terminals(&frames, "swap");
    assert_eq!(published.len(), 1, "{frames:?}");
    assert_terminal(published[0], "rollback_failed", Some("stopped"));
    tokio::task::block_in_place(|| handing_back.recv_timeout(BOUND)).expect("the swap was retired");
    release.send(()).unwrap();
}
