use std::cell::RefCell;
use std::fmt::Debug;
use std::sync::Once;

use tokio::sync::oneshot;
use tracing::field::Field;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

pub(super) struct Receipt {
    target: &'static str,
    message: &'static str,
    observed: oneshot::Sender<()>,
}

thread_local! {
    static RECEIPT: RefCell<Option<Receipt>> = const { RefCell::new(None) };
}

struct Receipts;

impl<S: Subscriber> Layer<S> for Receipts {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        RECEIPT.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(receipt) = slot.as_ref() else {
                return;
            };
            if event.metadata().target() != receipt.target {
                return;
            }
            let mut matched = false;
            event.record(&mut |field: &Field, value: &dyn Debug| {
                matched |= field.name() == "message" && format!("{value:?}") == receipt.message;
            });
            if matched {
                let receipt = slot.take().expect("the server thread has an armed receipt");
                let _ = receipt.observed.send(());
            }
        });
    }
}

/// Install before any fixture server can register a shared callsite without a subscriber.
pub(super) fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(Registry::default().with(Receipts))
            .expect("the stop-delivery test binary owns its tracing subscriber");
    });
}

pub(super) fn arm(receipt: Option<Receipt>) {
    RECEIPT.set(receipt);
}

/// Observe a decision on the private server thread, even while its wire is blocked.
pub(super) fn observe(
    target: &'static str,
    message: &'static str,
) -> (Receipt, oneshot::Receiver<()>) {
    let (observed, receipt) = oneshot::channel();
    (
        Receipt {
            target,
            message,
            observed,
        },
        receipt,
    )
}
