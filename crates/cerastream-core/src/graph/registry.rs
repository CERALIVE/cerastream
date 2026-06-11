//! The named-role registry: the typed replacement for ceracoder's magic element
//! names (`venc_bps`, `overlay`, `appsink`, `a_delay`, …). A built/realized graph
//! exposes its load-bearing elements by [`Role`] rather than by string lookup.

use std::collections::BTreeMap;

use super::signature::infer_role;
use super::spec::{GraphSpec, Role};

/// Maps each present [`Role`] to the element index that carries it.
#[derive(Debug, Clone, Default)]
pub struct RoleRegistry {
    roles: BTreeMap<Role, usize>,
}

impl RoleRegistry {
    /// Build a registry from a spec, inferring roles from factory + name so the
    /// mapping is identical whether the spec came from the builder or a fixture.
    #[must_use]
    pub fn from_spec(spec: &GraphSpec) -> Self {
        let mut roles = BTreeMap::new();
        for (i, e) in spec.elements.iter().enumerate() {
            if let Some(role) = infer_role(&e.factory, e.name.as_deref()) {
                roles.entry(role).or_insert(i);
            }
        }
        Self { roles }
    }

    #[must_use]
    pub fn index(&self, role: Role) -> Option<usize> {
        self.roles.get(&role).copied()
    }

    #[must_use]
    pub fn has(&self, role: Role) -> bool {
        self.roles.contains_key(&role)
    }
}
