//! What a change knows of the stream it replaces.

use super::*;

impl Rebuild {
    pub(in crate::engine) fn limit(&self, due: Instant) -> Instant {
        self.rollback_until.map_or(due, |end| end.min(due))
    }

    /// The cameras that the change names, unless it is being undone.
    pub(in crate::engine) fn named(&self) -> &[String] {
        if self.restoring {
            return &[];
        }
        &self.picked
    }

    /// For the stream that takes the place of the one `inner` has.
    pub(in crate::engine) fn replacing(inner: &Inner) -> Self {
        let Some(session) = &inner.session else {
            return Self::default();
        };
        let mut cameras = session.cameras.clone();
        cameras.restore_picked_name();
        let mut held = session.held_devices();
        held.extend(session.reopening_devices());
        Self {
            cameras,
            prior_passthrough: session.is_passthrough(),
            prior_size: (!inner.intent.unconfirmed).then(|| session.encode_resolution.clone()),
            on_air: Some(session.active.clone()),
            previous_cover_format: inner.covering_format(),
            passthrough_return: inner.passthrough_return(),
            ran_with: inner.running_geometry(session),
            held,
            adapted: inner.adapted_backup().is_some(),
            picked: inner.rebuild.picked.clone(),
            ..Self::default()
        }
    }
}
