use cerastream_core::graph::Resolution;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout, StartParams};

use crate::engine::capture::CaptureLegTarget;
use crate::engine::Engine;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CompositionProperty {
    Layout(CompositionLayout),
    Alpha(f64),
    Rect {
        pad: u32,
        xpos: Option<i32>,
        ypos: Option<i32>,
        width: Option<i32>,
        height: Option<i32>,
    },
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
    if current.alpha != next.alpha
        || (current.layout != CompositionLayout::Custom && next.layout != CompositionLayout::Custom)
    {
        write_property(CompositionProperty::Alpha(next.alpha.unwrap_or(1.0)));
    }
    Ok(())
}

impl Engine {
    pub(in crate::engine) fn apply_live_composition(
        &self,
        next: CompositionConfig,
        params: StartParams,
        intended: StartParams,
    ) -> Result<(), EngineError> {
        super::validate_geometry_support(&next)?;
        let overrides = crate::engine::session::resolve_overrides(&params)?;
        let frame = overrides.resolution.map_or((640, 480), Resolution::dims);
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
        let mut properties = Vec::with_capacity(8);
        let mut secondary = None;
        apply_live_change_with(
            &current,
            &next,
            |property| {
                if matches!(property, CompositionProperty::Layout(_)) {
                    super::geometry::write_live_rectangles((&current, &next), frame, |rectangle| {
                        properties.push(rectangle)
                    });
                }
                properties.push(property);
            },
            |input_id, alpha| {
                secondary = self.prepare_composition_secondary(input_id, alpha)?;
                Ok(())
            },
        )?;
        let mut inner = self.inner.lock();
        if inner.stop_cuts_in(crate::engine::authority::CutIn::Layout) {
            return Err(EngineError::StartCancelled);
        }
        let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
        let write_layout = |session: &mut crate::engine::Session| {
            let composition = session
                .composition
                .as_mut()
                .ok_or(EngineError::NotStreaming)?;
            composition.check_properties_writable()?;
            for property in properties {
                composition.write_property(property)?;
            }
            Ok(())
        };
        let notices = if let Some(secondary) = secondary {
            secondary.commit(session, &self.kept_capture, write_layout)?
        } else {
            write_layout(session)?;
            Vec::new()
        };
        let alpha = next.alpha;
        let (secondary_input_id, target) = {
            let composition = session.composition.as_mut().ok_or_else(|| {
                EngineError::ParamsInvalid("composition is not active".to_string())
            })?;
            composition.commit(next);
            (
                composition.secondary_input_id.clone(),
                CaptureLegTarget::Compositor {
                    element: composition.element.clone(),
                    pad_index: super::SECONDARY_PAD_INDEX,
                    alpha,
                    rectangle: super::geometry::pad_rectangle(composition.config(), 1, frame),
                },
            )
        };
        session.capture_targets.insert(secondary_input_id, target);
        if let Some(composition) = &session.composition {
            session.capture_targets.insert(
                composition.primary_input_id.clone(),
                CaptureLegTarget::Compositor {
                    element: composition.element.clone(),
                    pad_index: super::PRIMARY_PAD_INDEX,
                    alpha: None,
                    rectangle: super::geometry::pad_rectangle(composition.config(), 0, frame),
                },
            );
        }
        inner.current_params = Some(params.clone());
        inner.failover_rate_policy = intended.failover_rate_policy.unwrap_or_default();
        inner.intent.set_intended(intended, &params);
        drop(inner);
        for notice in notices {
            self.publish(notice);
        }
        Ok(())
    }
}
