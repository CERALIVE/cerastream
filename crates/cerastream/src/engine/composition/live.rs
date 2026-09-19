use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};

use crate::engine::capture::CaptureLegTarget;
use crate::engine::Engine;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CompositionProperty {
    Layout(CompositionLayout),
    Alpha(f64),
}

pub(crate) fn apply_live_change_with(
    current: &CompositionConfig,
    next: &CompositionConfig,
    mut write_property: impl FnMut(CompositionProperty),
    rebind_secondary: impl FnOnce(&str, Option<f64>) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    if current.secondary_input_id != next.secondary_input_id {
        rebind_secondary(&next.secondary_input_id, next.alpha)?;
    }
    write_property(CompositionProperty::Layout(next.layout));
    write_property(CompositionProperty::Alpha(next.alpha.unwrap_or(1.0)));
    Ok(())
}

impl Engine {
    pub(in crate::engine) fn apply_live_composition(
        &self,
        next: CompositionConfig,
    ) -> Result<(), EngineError> {
        let current = self
            .inner
            .lock()
            .session
            .as_ref()
            .and_then(|session| session.composition.as_ref())
            .map(|composition| {
                composition.check_properties_writable()?;
                Ok(composition.config().clone())
            })
            .ok_or_else(|| EngineError::ParamsInvalid("composition is not active".to_string()))??;
        let mut properties = Vec::with_capacity(2);
        apply_live_change_with(
            &current,
            &next,
            |property| properties.push(property),
            |input_id, alpha| self.rebind_composition_secondary(input_id, alpha),
        )?;
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
        let alpha = next.alpha;
        let (secondary_input_id, target) = {
            let composition = session.composition.as_mut().ok_or_else(|| {
                EngineError::ParamsInvalid("composition is not active".to_string())
            })?;
            composition.check_properties_writable()?;
            for property in properties {
                composition.write_property(property)?;
            }
            composition.commit(next);
            (
                composition.secondary_input_id.clone(),
                CaptureLegTarget::Compositor {
                    element: composition.element.clone(),
                    pad_index: super::SECONDARY_PAD_INDEX,
                    alpha,
                },
            )
        };
        session.capture_targets.insert(secondary_input_id, target);
        Ok(())
    }
}
