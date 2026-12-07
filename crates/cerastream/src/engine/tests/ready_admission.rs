use cerastream_core::graph::ElementSpec;
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;

use super::{available_admitted, available_admitted_with};
use crate::engine::platform_plan::PlatformPlan;

/// A refused admission is the caller's own error, never `composition-unsupported`;
/// a trial that cannot run means unavailable, and it never admits anything.
#[test]
fn a_refusal_is_not_an_unsupported_compositor() {
    let rk3588 = PlatformPlan::new(HardwareKind::Rk3588);
    let identity = ElementSpec::new("identity");

    let refused = available_admitted_with(rk3588, &identity, |_| {
        Err::<(), _>(EngineError::StartCancelled)
    });

    assert!(
        matches!(refused, Err(EngineError::StartCancelled)),
        "a refusal read as an unsupported compositor: {refused:?}"
    );
    let ready = available_admitted_with(rk3588, &identity, |_| Ok(()));
    assert!(matches!(ready, Ok(true)), "{ready:?}");
    let mut admitted = false;
    let missing = available_admitted_with(
        rk3588,
        &ElementSpec::new("cerastream-no-such-compositor"),
        |_| {
            admitted = true;
            Ok(())
        },
    );
    assert!(matches!(missing, Ok(false)), "{missing:?}");
    let generic = available_admitted(PlatformPlan::new(HardwareKind::Generic), |_| {
        admitted = true;
        Ok(())
    });
    assert!(matches!(generic, Ok(false)), "{generic:?}");
    assert!(!admitted, "a trial that could not run admitted its caller");
}
