use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    ChangeConfigResult, CompositionConfig, CompositionLayout, StartParams,
};

use super::compensation::ChangeFailure;
use super::Cover;
#[cfg(test)]
use crate::engine::authority::CutIn;
use crate::engine::capture::CaptureLegTarget;
use crate::engine::config_change::ChangeClaim;
use crate::engine::held_devices::Opener;
use crate::engine::runner::LifecycleGuard;
use crate::engine::stop_ledger::verdict::Terminal;
use crate::engine::{Engine, Inner};

/// The secondary camera swap, with native custody during the splice.
mod camera_swap;
/// The layout-only change, its setters outside `inner` (r18 B4.2).
mod layout_only;
#[cfg(test)]
pub(in crate::engine) use layout_only::{INSTALLED_HELD, SWAP_WRITTEN_HELD};

type LiveOwner<'a, 'engine> = (
    &'a Arc<ChangeClaim>,
    &'a mut Option<LifecycleGuard<'engine>>,
);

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
    /// Test entry: a live composition change driven without `change-config`'s
    /// claim holds its own verdict for the run.
    #[cfg(test)]
    pub(crate) fn run_live_composition_change(
        &self,
        attempt_id: &str,
        merged: StartParams,
        intended: StartParams,
        composition: CompositionConfig,
    ) -> ChangeConfigResult {
        self.admit_unclaimed(attempt_id, CutIn::Layout);
        let result = self
            .live_change(attempt_id, merged, intended, composition, None)
            .unwrap_or_else(|reason| {
                let terminal = self.end_unrestored(attempt_id, &reason);
                self.finish_change(&mut self.inner.lock(), attempt_id, terminal)
            });
        self.inner.lock().stop_ledger.change.release(attempt_id);
        result
    }

    /// The live composition change of an admitted `change-config`; `claim`
    /// stays alive with the native job that writes its layout.
    pub(in crate::engine) fn live_change(
        &self,
        attempt_id: &str,
        merged: StartParams,
        intended: StartParams,
        composition: CompositionConfig,
        owner: Option<LiveOwner<'_, '_>>,
    ) -> Result<ChangeConfigResult, String> {
        let secondary = composition.secondary_input_id.clone();
        let terminal =
            match self.apply_live_composition(attempt_id, composition, merged, intended, owner) {
                Ok(terminal) => Ok(terminal),
                Err(failure) => self.settle_failure(attempt_id, failure),
            };
        let mut inner = self.inner.lock();
        if let Some(session) = inner.session.as_mut() {
            session.opening_over(&secondary, Opener::Swap);
        }
        terminal.map(|terminal| self.finish_change(&mut inner, attempt_id, terminal))
    }

    /// The final verdict of a live change, or the failure and what it left on
    /// the graph, for [`Engine::settle_failure`].
    fn apply_live_composition(
        &self,
        attempt: &str,
        next: CompositionConfig,
        params: StartParams,
        intended: StartParams,
        owner: Option<LiveOwner<'_, '_>>,
    ) -> Result<Terminal, ChangeFailure> {
        super::validate_geometry_support(&next)?;
        let (current, frame) = self
            .inner
            .lock()
            .session
            .as_ref()
            .and_then(|session| Some((session.composition.as_ref()?, session)))
            .map(|(composition, session)| {
                composition.check_properties_writable()?;
                Ok::<_, EngineError>((
                    composition.config().clone(),
                    encoded_frame(&session.encode_resolution)?,
                ))
            })
            .ok_or_else(|| EngineError::ParamsInvalid("composition is not active".to_string()))??;
        let mut secondary = None;
        let forward = layout_writes(&current, &next, frame, |input_id, alpha| {
            let claim = owner.as_ref().map(|(claim, _)| Arc::clone(claim));
            secondary = self.prepare_composition_secondary(input_id, alpha, claim)?;
            Ok(())
        })?;
        let undo = layout_writes(&next, &current, frame, |_, _| Ok(()))?;
        let install = Install {
            next,
            params,
            intended,
            frame,
        };
        match secondary {
            Some(secondary) => {
                self.swap_secondary(attempt, &forward, &undo, install, (secondary, owner))
            }
            None => self.write_layout(
                attempt,
                &forward,
                &undo,
                install,
                owner.as_ref().map(|(claim, _)| *claim),
            ),
        }
    }
}

/// The frame the session encodes, from its `"WxH"` report: a Start without a
/// resolution encodes its source's default, which the request does not carry.
fn encoded_frame(resolution: &str) -> Result<(u32, u32), EngineError> {
    resolution
        .split_once('x')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
        .ok_or_else(|| {
            EngineError::Internal(format!(
                "session reports an unparseable encode resolution '{resolution}'"
            ))
        })
}

/// The compositor properties that move `current` to `next`, in write order.
fn layout_writes(
    current: &CompositionConfig,
    next: &CompositionConfig,
    frame: (u32, u32),
    rebind_secondary: impl FnOnce(&str, Option<f64>) -> Result<(), EngineError>,
) -> Result<Vec<CompositionProperty>, EngineError> {
    let mut properties = Vec::with_capacity(8);
    apply_live_change_with(
        current,
        next,
        |property| {
            if matches!(property, CompositionProperty::Layout(_)) {
                super::geometry::write_live_rectangles((current, next), frame, |rectangle| {
                    properties.push(rectangle);
                });
            }
            properties.push(property);
        },
        rebind_secondary,
    )?;
    Ok(properties)
}

/// A live change's in-memory commit, staged before its irrevocable point.
struct Install {
    next: CompositionConfig,
    params: StartParams,
    intended: StartParams,
    frame: (u32, u32),
}

impl Install {
    /// Plain assignments after `reserve_install`: the caller proved, in this
    /// hold, that the live composition is there.
    fn apply(self, engine: &Engine, inner: &mut Inner) {
        let Self {
            next,
            mut params,
            mut intended,
            frame,
        } = self;
        let alpha = next.alpha;
        if let Some(session) = inner.session.as_mut() {
            let covering = session.covering();
            if let Some(composition) = session.composition.as_mut() {
                composition.commit(next);
                let element = composition.element.clone();
                let config = composition.config();
                // Start may still be awaiting proof. Update the layout in place
                // without promoting the candidate or replacing other settings.
                engine.known_good.lock().update_camera_bindings(|saved| {
                    if let Some(layout) = &mut saved.composition {
                        layout.clone_from(config);
                    }
                });
                let targets = [
                    (
                        composition.secondary_input_id.clone(),
                        super::SECONDARY_PAD_INDEX,
                        alpha,
                        super::geometry::pad_rectangle(config, 1, frame),
                    ),
                    (
                        composition.primary_input_id.clone(),
                        super::PRIMARY_PAD_INDEX,
                        None,
                        super::geometry::pad_rectangle(config, 0, frame),
                    ),
                ];
                for (input, pad_index, alpha, rectangle) in targets {
                    session.capture_targets.insert(
                        input,
                        CaptureLegTarget::Compositor {
                            element: element.clone(),
                            pad_index,
                            alpha,
                            rectangle,
                        },
                    );
                }
            }
            if covering {
                // The main camera was lost meanwhile. The new inset fills the picture for it.
                session.set_cover(Cover::On);
            }
        }
        // A layout-only delta cannot supersede controls written since its snapshot.
        if inner.intent.unconfirmed {
            if let Some(current) = inner.current_params.as_mut() {
                current.composition = params.composition;
            }
            if let Some(accepted) = inner.intent.intended.as_mut() {
                accepted.composition = intended.composition;
            }
            return;
        }
        for (live, next) in [
            (inner.current_params.as_ref(), &mut params),
            (inner.intent.intended.as_ref(), &mut intended),
        ] {
            if let Some(live) = live {
                next.bitrate.clone_from(&live.bitrate);
                next.audio.clone_from(&live.audio);
                next.failover_rate_policy = live.failover_rate_policy;
            }
        }
        inner.current_params = Some(params.clone());
        inner.failover_rate_policy = intended.failover_rate_policy.unwrap_or_default();
        inner.intent.set_intended(intended, &params);
        inner.settle_cover();
    }
}
