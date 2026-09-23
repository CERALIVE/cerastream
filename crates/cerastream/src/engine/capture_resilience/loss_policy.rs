#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LossTrigger {
    BusError,
    Vanished,
    SourceChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionShape {
    Switching,
    Composition {
        primary: String,
        secondary: Option<String>,
        down: bool,
    },
    Passthrough,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LossDisposition {
    AlreadyDegraded,
    Degrade,
    EnterStandby,
    CompositionPrimaryLost,
    CompositionSecondaryLost,
    PassthroughSourceLost,
    Surface,
}

pub(crate) fn plan_capture_loss(
    trigger: LossTrigger,
    leg: Option<&str>,
    shape: &SessionShape,
    live_capture_ids: &[String],
    degraded_ids: &[String],
) -> LossDisposition {
    let _ = trigger;
    let Some(id) = leg else {
        return LossDisposition::Surface;
    };
    if degraded_ids.iter().any(|degraded| degraded == id) {
        return LossDisposition::AlreadyDegraded;
    }
    if matches!(shape, SessionShape::Composition { down: true, .. }) {
        return LossDisposition::AlreadyDegraded;
    }
    if !live_capture_ids.iter().any(|live| live == id) {
        return LossDisposition::Surface;
    }
    match shape {
        SessionShape::Switching => {
            if live_capture_ids.iter().any(|live| live != id) {
                LossDisposition::Degrade
            } else {
                LossDisposition::EnterStandby
            }
        }
        SessionShape::Composition {
            primary,
            secondary,
            down,
        } => {
            if *down {
                LossDisposition::AlreadyDegraded
            } else if id == primary {
                LossDisposition::CompositionPrimaryLost
            } else if secondary.as_deref() == Some(id) {
                LossDisposition::CompositionSecondaryLost
            } else {
                LossDisposition::Surface
            }
        }
        SessionShape::Passthrough => LossDisposition::PassthroughSourceLost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn loss_policy_trigger_shape_peer_count_and_degraded_table() {
        let shapes = [
            (
                SessionShape::Switching,
                "camera",
                [
                    LossDisposition::EnterStandby,
                    LossDisposition::Degrade,
                    LossDisposition::Degrade,
                ],
            ),
            (
                SessionShape::Composition {
                    primary: "camera".into(),
                    secondary: Some("secondary".into()),
                    down: false,
                },
                "camera",
                [LossDisposition::CompositionPrimaryLost; 3],
            ),
            (
                SessionShape::Composition {
                    primary: "primary".into(),
                    secondary: Some("camera".into()),
                    down: false,
                },
                "camera",
                [LossDisposition::CompositionSecondaryLost; 3],
            ),
            (
                SessionShape::Composition {
                    primary: "camera".into(),
                    secondary: Some("secondary".into()),
                    down: true,
                },
                "camera",
                [LossDisposition::AlreadyDegraded; 3],
            ),
            (
                SessionShape::Passthrough,
                "camera",
                [LossDisposition::PassthroughSourceLost; 3],
            ),
        ];
        for trigger in [
            LossTrigger::BusError,
            LossTrigger::Vanished,
            LossTrigger::SourceChanged,
        ] {
            for (shape, leg, expected) in &shapes {
                for (peers, outcome) in expected.iter().enumerate() {
                    let mut live = ids(&[leg]);
                    live.extend(ids(&["peer1", "peer2"])[..peers].iter().cloned());
                    for degraded in [false, true] {
                        let prior = if degraded { ids(&[leg]) } else { vec![] };
                        assert_eq!(
                            plan_capture_loss(trigger, Some(leg), shape, &live, &prior),
                            if degraded {
                                LossDisposition::AlreadyDegraded
                            } else {
                                *outcome
                            },
                            "{trigger:?} {shape:?} peers={peers} degraded={degraded}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn loss_policy_unattributed_and_unknown_errors_surface() {
        let shapes = [
            SessionShape::Switching,
            SessionShape::Composition {
                primary: "primary".into(),
                secondary: Some("secondary".into()),
                down: false,
            },
            SessionShape::Passthrough,
        ];
        for trigger in [
            LossTrigger::BusError,
            LossTrigger::Vanished,
            LossTrigger::SourceChanged,
        ] {
            for shape in &shapes {
                assert_eq!(
                    plan_capture_loss(trigger, None, shape, &ids(&["primary"]), &[]),
                    LossDisposition::Surface
                );
                assert_eq!(
                    plan_capture_loss(trigger, Some("stranger"), shape, &ids(&["primary"]), &[]),
                    LossDisposition::Surface
                );
            }
        }
    }

    #[test]
    fn loss_policy_composition_without_secondary_does_not_claim_an_unknown_fault() {
        let shape = SessionShape::Composition {
            primary: "primary".into(),
            secondary: None,
            down: false,
        };
        assert_eq!(
            plan_capture_loss(
                LossTrigger::BusError,
                Some("primary"),
                &shape,
                &ids(&["primary"]),
                &[]
            ),
            LossDisposition::CompositionPrimaryLost
        );
        assert_eq!(
            plan_capture_loss(
                LossTrigger::BusError,
                Some("other"),
                &shape,
                &ids(&["primary", "other"]),
                &[]
            ),
            LossDisposition::Surface
        );
    }

    #[test]
    fn loss_policy_composition_down_suppresses_a_later_untracked_leg_error() {
        let shape = SessionShape::Composition {
            primary: "primary".into(),
            secondary: Some("secondary".into()),
            down: true,
        };
        assert_eq!(
            plan_capture_loss(
                LossTrigger::BusError,
                Some("secondary"),
                &shape,
                &ids(&["primary"]),
                &[]
            ),
            LossDisposition::AlreadyDegraded
        );
    }
}
