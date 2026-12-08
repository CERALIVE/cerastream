//! Progress a blocking connect reports to whoever waits on it: one step once
//! the name resolves, and one for each address that fails to dial.

use std::cell::RefCell;

thread_local! {
    static STEP: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Run `connect` on this thread with `step` called at each completed step.
pub fn reporting<R>(step: impl Fn() + 'static, connect: impl FnOnce() -> R) -> R {
    struct Restore(Option<Box<dyn Fn()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STEP.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(STEP.with(|slot| slot.replace(Some(Box::new(step)))));
    connect()
}

/// Called by a transport's blocking connect after each completed step.
pub fn step() {
    STEP.with(|slot| {
        if let Some(step) = slot.borrow().as_ref() {
            step();
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use crate::transport::ReconnectCancel;
    use crate::TransportConfig;

    /// Both SRT connect paths report the resolved name and each address that
    /// fails to dial, so a holder waiting on a multi-address connect sees it
    /// progress.
    #[test]
    fn an_srt_connect_reports_its_resolve_and_each_failed_dial() {
        let non_srt = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve a local UDP port");
        let port = non_srt.local_addr().expect("bound UDP address").port();
        let cfg = TransportConfig::new("127.0.0.1", port);
        let counted = |connect: &dyn Fn() -> bool| {
            let steps = Rc::new(Cell::new(0));
            let seen = Rc::clone(&steps);
            let failed = super::reporting(move || seen.set(seen.get() + 1), connect);
            (failed, steps.get())
        };
        let fresh = counted(&|| crate::srt::connect(&cfg, 200).is_err());
        let rebuild = counted(&|| {
            crate::srt::connect_replacement(&cfg, 200, &ReconnectCancel::default()).is_err()
        });
        assert_eq!(
            (fresh, rebuild),
            ((true, 2), (true, 2)),
            "(fresh, rebuild) as (failed, steps): one resolve and one failed dial each"
        );
    }
}
