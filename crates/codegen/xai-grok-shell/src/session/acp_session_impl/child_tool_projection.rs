use xai_grok_sampling_types::ToolSpec;
use xai_grok_tools::implementations::grok_build::V2_COLLABORATION_TOOL_NAMES;
use xai_grok_tools::types::tool::ToolKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildToolProjection {
    Rebuilt,
    VerbatimMirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildMessagingGrant {
    Granted,
    Ungranted,
}

pub(super) fn child_safe_tool_specs(
    specs: Vec<ToolSpec>,
    projection: ChildToolProjection,
    messaging_grant: ChildMessagingGrant,
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    // Unknown names are parent-only capabilities; granted messaging exempts only the active-message kind.
    // v2 collaboration tools share that kind and stay available to children.
    match projection {
        ChildToolProjection::Rebuilt | ChildToolProjection::VerbatimMirror => specs
            .into_iter()
            .filter(|spec| {
                if V2_COLLABORATION_TOOL_NAMES.contains(&spec.name.as_str()) {
                    return true;
                }
                match kind_for_name(&spec.name) {
                    Some(ToolKind::ActiveAgentMessage) => {
                        messaging_grant == ChildMessagingGrant::Granted
                    }
                    Some(_) => true,
                    None => false,
                }
            })
            .collect(),
    }
}

#[cfg(feature = "apex-deploy")]
pub(super) fn apex_fork_tool_snapshot(
    specs: Vec<ToolSpec>,
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    // Capture non-MCP parent schemas verbatim while the parent bridge still knows
    // gateway aliases. The child restores gateways from its own filtered bridge.
    specs
        .into_iter()
        .filter(|tool| {
            !matches!(
                kind_for_name(&tool.name),
                Some(ToolKind::SearchTool | ToolKind::UseTool)
            ) && !matches!(tool.name.as_str(), "search_tool" | "use_tool")
        })
        .collect()
}

#[cfg(feature = "apex-deploy")]
pub(super) fn restore_apex_mcp_gateway_specs(
    mut specs: Vec<ToolSpec>,
    available: &[ToolSpec],
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    let is_gateway = |name: &str| {
        matches!(
            kind_for_name(name),
            Some(ToolKind::SearchTool | ToolKind::UseTool)
        ) || matches!(name, "search_tool" | "use_tool")
    };
    // A copied parent schema must not bypass the child's explicit gateway filters.
    // Keep every other inherited spec unchanged for the verbatim fork contract.
    specs.retain(|spec| {
        !is_gateway(&spec.name) || available.iter().any(|tool| tool.name == spec.name)
    });
    for gateway in available.iter().filter(|tool| is_gateway(&tool.name)) {
        if !specs.iter().any(|tool| tool.name == gateway.name) {
            specs.push(gateway.clone());
        }
    }
    specs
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
}

fn same_spec(left: &ToolSpec, right: &ToolSpec) -> bool {
    left.name == right.name
        && left.description == right.description
        && left.parameters == right.parameters
        && left.exposure == right.exposure
}

impl ToolSpecBundle {
    #[cfg(feature = "apex-deploy")]
    pub(super) fn apex_fork_snapshot(self) -> Self {
        self.filter_apex_gateways(false)
    }

    #[cfg(feature = "apex-deploy")]
    fn filter_apex_gateways(self, keep: bool) -> Self {
        let gateways: Vec<_> = self
            .specs
            .iter()
            .enumerate()
            .map(|(position, spec)| {
                let kind = self
                    .companion
                    .as_ref()
                    .filter(|_| self.has_valid_identity())
                    .map(|companion| companion.inventory[companion.coordinates[position]].2);
                matches!(kind, Some(ToolKind::SearchTool | ToolKind::UseTool))
                    || matches!(spec.name.as_str(), "search_tool" | "use_tool")
            })
            .collect();
        let mut position = 0;
        self.filter_specs(|specs| {
            if gateways[position] != keep {
                specs.clear();
            }
            position += 1;
        })
    }

    #[cfg(feature = "apex-deploy")]
    pub(super) fn restore_apex_mcp_gateways(self, available: Self) -> Self {
        let mut parent = self.filter_apex_gateways(false);
        let mut gateways = available.filter_apex_gateways(true);
        let messages_variant = match (
            parent.messages_variant.take(),
            gateways.messages_variant.take(),
        ) {
            (Some(parent), Some(gateways)) => {
                Some(Box::new(parent.restore_apex_mcp_gateways(*gateways)))
            }
            (parent, _) => parent,
        };
        if gateways.specs.is_empty() {
            parent.messages_variant = messages_variant;
            return parent;
        }
        // Graft only the child's registered gateways. Parent schemas and coordinates
        // stay verbatim; rebuilding the companion binds each graft to its real inventory.
        let valid = parent.has_valid_identity() && gateways.has_valid_identity();
        let specs: Vec<_> = parent
            .specs
            .iter()
            .chain(&gateways.specs)
            .cloned()
            .collect();
        if !valid {
            return Self {
                specs,
                messages_variant,
                ..Self::default()
            };
        }
        let parent_companion = parent
            .companion
            .as_ref()
            .expect("validated parent identity");
        let gateway_companion = gateways
            .companion
            .as_ref()
            .expect("validated gateway identity");
        let offset = parent_companion.inventory.len();
        let inventory: Vec<_> = parent_companion
            .inventory
            .iter()
            .chain(gateway_companion.inventory.iter())
            .cloned()
            .collect();
        let selected = parent_companion
            .coordinates
            .iter()
            .copied()
            .zip(parent.specs.iter().cloned())
            .chain(
                gateway_companion
                    .coordinates
                    .iter()
                    .map(|coordinate| offset + coordinate)
                    .zip(gateways.specs.iter().cloned()),
            );
        let mut bundle = Self::from_selected(inventory.into(), selected);
        bundle.native_inputs = (|| {
            use xai_grok_sampling_types::conversation::native_search_history::{
                NativeEligibleEntry, NativeEligibleInputs,
            };
            let mut entries = Vec::new();
            for (source, offset) in [(&parent, 0), (&gateways, parent.specs.len())] {
                let inputs = match &source.native_inputs {
                    Some(inputs) if inputs.matches_specs(&source.specs) => inputs,
                    None if source.specs.is_empty() => continue,
                    _ => return None,
                };
                for entry in inputs.entries() {
                    entries.push(
                        NativeEligibleEntry::checked(
                            offset + entry.position(),
                            entry.namespace_kind(),
                            entry.qualified_namespace().to_owned(),
                            entry.child_name().to_owned(),
                            entry.declaration().clone(),
                            entry.schema_bytes().into(),
                            entry.schema_digest().to_owned(),
                        )
                        .ok()?,
                    );
                }
            }
            NativeEligibleInputs::checked(entries, bundle.specs.len())
                .ok()
                .map(std::sync::Arc::new)
        })();
        bundle.messages_variant = messages_variant;
        bundle
    }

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
        }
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
                valid &= survivor.len() == 1 && same_spec(&survivor[0], &spec);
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
                    .map(|position| companion.coordinates[*position])
                    .collect();
                let expected_specs = positions
                    .into_iter()
                    .map(|position| companion.expected_specs[position].clone())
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
                .map(|coordinate| Some(companion.inventory[*coordinate].2))
                .collect(),
            None => vec![None; self.specs.len()],
        };
        let mut position = 0;
        self.filter_specs(|specs| {
            let kind = kinds[position];
            position += 1;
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
