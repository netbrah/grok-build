use std::collections::BTreeSet;

use xai_grok_sampling_types::ToolSpec;
use xai_grok_tools::types::tool::ToolKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildToolProjection {
    Rebuilt,
    VerbatimMirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildMessagingGrant {
    Ungranted,
    Granted,
    TeamCoordination,
    Both,
}

impl ChildMessagingGrant {
    pub(super) fn from_flags(active_agent_message: bool, team_coordination: bool) -> Self {
        match (active_agent_message, team_coordination) {
            (false, false) => Self::Ungranted,
            (true, false) => Self::Granted,
            (false, true) => Self::TeamCoordination,
            (true, true) => Self::Both,
        }
    }

    pub(super) fn allows_active_agent_message(self) -> bool {
        matches!(self, Self::Granted | Self::Both)
    }

    pub(super) fn allows_team_coordination(self) -> bool {
        matches!(self, Self::TeamCoordination | Self::Both)
    }
}

pub(super) fn child_safe_tool_specs(
    specs: Vec<ToolSpec>,
    projection: ChildToolProjection,
    messaging_grant: ChildMessagingGrant,
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    // Unknown names are parent-only capabilities. Both `ActiveAgentMessage` and
    // `TeamCoordination` require explicit per-capability grants; no tool name is
    // unconditionally whitelisted across the child boundary.
    match projection {
        ChildToolProjection::Rebuilt | ChildToolProjection::VerbatimMirror => specs
            .into_iter()
            .filter(|spec| match kind_for_name(&spec.name) {
                Some(ToolKind::ActiveAgentMessage) => messaging_grant.allows_active_agent_message(),
                Some(ToolKind::TeamCoordination) => messaging_grant.allows_team_coordination(),
                // Subagents never expose interactive ask-user tools on their wire.
                Some(ToolKind::AskUser) => false,
                Some(_) => true,
                None => false,
            })
            .collect(),
    }
}

pub(crate) type ToolIdentityInventory = std::sync::Arc<
    [(
        xai_grok_tools::types::definition::ToolDefinition,
        xai_grok_tools::types::tool::ToolNamespace,
        ToolKind,
    )],
>;

#[derive(Clone, Debug)]
pub(crate) struct ToolIdentityCompanion {
    pub(crate) inventory: ToolIdentityInventory,
    pub(crate) coordinates: Vec<usize>,
    expected_specs: Vec<ToolSpec>,
}

/// Request-local specs carried by the public snapshot command; identities stay shell-owned.
#[derive(Clone, Debug, Default)]
pub struct ToolSpecBundle {
    pub(crate) specs: Vec<ToolSpec>,
    inventory: Option<ToolIdentityInventory>,
    pub(crate) companion: Option<ToolIdentityCompanion>,
    pub(crate) native_inputs: Option<
        std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
        >,
    >,
    pub(crate) messages_variant: Option<Box<Self>>,
    /// Catalog keys that selection treats as MCP members. Empty means every
    /// spec is a non-MCP tool, so an eligible row will not stamp namespaces.
    pub(crate) mcp_membership: BTreeSet<String>,
}

fn same_spec(left: &ToolSpec, right: &ToolSpec) -> bool {
    left.name == right.name
        && left.description == right.description
        && left.parameters == right.parameters
        && left.exposure == right.exposure
}

impl ToolSpecBundle {
    pub(super) fn from_selected(
        inventory: ToolIdentityInventory,
        selected: impl IntoIterator<Item = (usize, ToolSpec)>,
    ) -> Self {
        let (coordinates, specs): (Vec<_>, Vec<_>) = selected.into_iter().unzip();
        let companion = ToolIdentityCompanion {
            inventory: inventory.clone(),
            coordinates,
            expected_specs: specs.clone(),
        };
        Self {
            specs,
            inventory: Some(inventory),
            companion: Some(companion),
            native_inputs: None,
            messages_variant: None,
            mcp_membership: BTreeSet::new(),
        }
    }

    pub(crate) fn with_mcp_membership(mut self, membership: BTreeSet<String>) -> Self {
        if let Some(variant) = self.messages_variant.as_mut() {
            variant.mcp_membership.clone_from(&membership);
        }
        self.mcp_membership = membership;
        self
    }

    pub(crate) fn with_messages_variant(mut self, variant: Self) -> Self {
        self.messages_variant = Some(Box::new(variant));
        self
    }

    pub(crate) fn for_backend(&self, backend: &xai_grok_sampling_types::ApiBackend) -> &Self {
        if *backend == xai_grok_sampling_types::ApiBackend::Messages {
            self.messages_variant.as_deref().unwrap_or(self)
        } else {
            self
        }
    }

    pub(crate) fn into_for_backend(
        mut self,
        backend: &xai_grok_sampling_types::ApiBackend,
    ) -> Self {
        if *backend == xai_grok_sampling_types::ApiBackend::Messages
            && let Some(variant) = self.messages_variant.take()
        {
            *variant
        } else {
            self
        }
    }

    #[cfg(test)]
    pub(crate) fn without_identity(specs: Vec<ToolSpec>) -> Self {
        Self {
            specs,
            ..Self::default()
        }
    }

    pub(crate) fn has_valid_identity(&self) -> bool {
        let (Some(inventory), Some(companion)) = (&self.inventory, &self.companion) else {
            return false;
        };
        std::sync::Arc::ptr_eq(inventory, &companion.inventory)
            && companion.coordinates.len() == self.specs.len()
            && companion.expected_specs.len() == self.specs.len()
            && self
                .specs
                .iter()
                .zip(&companion.expected_specs)
                .all(|(actual, expected)| same_spec(actual, expected))
            && companion
                .coordinates
                .iter()
                .zip(&self.specs)
                .all(|(coordinate, spec)| {
                    inventory
                        .get(*coordinate)
                        .is_some_and(|(definition, _, _)| {
                            definition.function.name == spec.name
                                && definition.function.description == spec.description
                                && definition.function.parameters == spec.parameters
                        })
                })
    }

    pub(crate) fn filter_specs(self, mut filter: impl FnMut(&mut Vec<ToolSpec>)) -> Self {
        self.filter_specs_inner(&mut filter)
    }

    fn filter_specs_inner(mut self, filter: &mut dyn FnMut(&mut Vec<ToolSpec>)) -> Self {
        let messages_variant = self.messages_variant.take();
        let mut valid = self.has_valid_identity();
        let mut positions = Vec::new();
        // Apply retention to each original coordinate, never rediscover identity by name.
        for (position, spec) in std::mem::take(&mut self.specs).into_iter().enumerate() {
            let mut survivor = vec![spec.clone()];
            filter(&mut survivor);
            if !survivor.is_empty() {
                valid &= matches!(survivor.as_slice(), [only] if same_spec(only, &spec));
                positions.push(position);
                self.specs.extend(survivor);
            }
        }
        self.native_inputs = if valid {
            self.native_inputs
                .and_then(|inputs| inputs.select(&positions, &self.specs).ok())
                .map(std::sync::Arc::new)
        } else {
            None
        };
        if valid {
            if let Some(variant) = messages_variant {
                let mut retained = positions.iter().copied().peekable();
                let mut position = 0;
                self.messages_variant = Some(Box::new(variant.filter_specs_inner(&mut |specs| {
                    if retained.peek() == Some(&position) {
                        retained.next();
                    } else {
                        specs.clear();
                    }
                    position += 1;
                })));
            }
            if let Some(companion) = &mut self.companion {
                let coordinates = positions
                    .iter()
                    .map(|position| *companion.coordinates.get(*position).expect("validated coordinate"))
                    .collect();
                let expected_specs = positions
                    .into_iter()
                    .map(|position| companion.expected_specs.get(position).expect("validated spec").clone())
                    .collect();
                companion.coordinates = coordinates;
                companion.expected_specs = expected_specs;
            }
        } else {
            self.companion = None;
        }
        self
    }

    pub(crate) fn filter_for_subagent(self) -> Self {
        self.filter_specs(|specs| {
            crate::agent::subagent::strip_ask_user_question_tool(specs);
            crate::agent::subagent::strip_workflow_tool(specs);
        })
    }

    pub(super) fn child_safe(self, projection: ChildToolProjection) -> Self {
        self.child_safe_with_grant(projection, ChildMessagingGrant::Ungranted)
    }

    pub(super) fn child_safe_with_grant(
        self,
        projection: ChildToolProjection,
        messaging_grant: ChildMessagingGrant,
    ) -> Self {
        let kinds: Vec<_> = match self
            .companion
            .as_ref()
            .filter(|_| self.has_valid_identity())
        {
            Some(companion) => companion
                .coordinates
                .iter()
                .map(|coordinate| companion.inventory.get(*coordinate).map(|entry| entry.2))
                .collect(),
            None => vec![None; self.specs.len()],
        };
        let mut kinds = kinds.into_iter();
        self.filter_specs(|specs| {
            let kind = kinds.next().flatten();
            *specs =
                child_safe_tool_specs(std::mem::take(specs), projection, messaging_grant, |_| kind);
        })
    }
    pub(super) fn with_native_inputs(
        mut self,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
    ) -> Self {
        self.native_inputs = inputs.filter(|inputs| inputs.matches_specs(&self.specs));
        self
    }
}

#[cfg(test)]
#[path = "child_tool_projection_tests.rs"]
mod tests;
