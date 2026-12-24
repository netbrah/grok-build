use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::Wire;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileEditToolProfile {
    ApplyPatch,
    CreateEdit,
}

impl FileEditToolProfile {
    pub fn live_tools(self) -> &'static [&'static str] {
        match self {
            Self::ApplyPatch => &["apply_patch"],
            Self::CreateEdit => &["Create", "Edit"],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum PatchMode {
    #[default]
    Freeform,
    Json,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ToolCallKind {
    Function,
    Custom,
}

impl PatchMode {
    /// Carry the demotion forward for this session, including across switches.
    pub fn after_response(self, target: Wire, profile: FileEditToolProfile, status: u16) -> Self {
        match (target, profile, status) {
            (Wire::Responses, FileEditToolProfile::ApplyPatch, 422) => Self::Json,
            _ => self,
        }
    }

    pub fn kind(self, target: Wire, name: &str) -> ToolCallKind {
        match (self, target, name) {
            (Self::Freeform, Wire::Responses, "apply_patch") => ToolCallKind::Custom,
            _ => ToolCallKind::Function,
        }
    }
}

/// Journaled tool names in first-load order. No wire schemas are persisted.
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeferredToolsLoaded {
    pub names: Vec<String>,
}

impl DeferredToolsLoaded {
    pub fn fold(events: &[Self]) -> Self {
        let mut seen = BTreeSet::new();
        let names = events
            .iter()
            .flat_map(|event| &event.names)
            .filter(|name| seen.insert(*name))
            .cloned()
            .collect();
        Self { names }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DeferredContext {
    /// Loaded schemas at this point came from the host.
    FirstTurn,
    Continuing,
    Compacted,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum DeferredProjection {
    /// Responses declares client search and withholds deferred top-level schemas.
    ClientSearch { additional_tools: Vec<String> },
    /// Messages declares deferred schemas or one deferred placeholder.
    Messages {
        schemas: Vec<String>,
        placeholder: bool,
    },
    Eager {
        schemas: Vec<String>,
        tool_search: bool,
    },
}

/// Recompute from the folded loads on every attempt, including after a wire switch.
pub fn project_deferred(
    target: Wire,
    registry: &[String],
    loaded: &DeferredToolsLoaded,
    context: DeferredContext,
) -> DeferredProjection {
    match target {
        Wire::Responses => DeferredProjection::ClientSearch {
            additional_tools: match context {
                DeferredContext::FirstTurn | DeferredContext::Compacted => loaded.names.clone(),
                DeferredContext::Continuing => Vec::new(),
            },
        },
        Wire::Messages => {
            let names: BTreeSet<_> = loaded.names.iter().collect();
            DeferredProjection::Messages {
                schemas: registry
                    .iter()
                    .filter(|name| names.contains(*name))
                    .cloned()
                    .collect(),
                placeholder: context == DeferredContext::FirstTurn && names.is_empty(),
            }
        }
        Wire::Chat | Wire::GenerateContent | Wire::Interactions => DeferredProjection::Eager {
            schemas: loaded.names.clone(),
            tool_search: !registry.is_empty(),
        },
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletedPair {
    pub source: FileEditToolProfile,
    pub name: String,
    pub call_id: String,
    pub result_id: String,
    /// Raw V4A for apply_patch, JSON argument text for ordinary functions.
    pub arguments: String,
    pub result: String,
    pub tool_deps: Vec<String>,
    /// The accompanying ToolSearch result includes content beyond a pure load.
    pub mixed: bool,
    pub is_error: bool,
    pub images: Vec<String>,
}

impl CompletedPair {
    pub fn new(
        source: FileEditToolProfile,
        name: impl Into<String>,
        call_id: impl Into<String>,
        result_id: impl Into<String>,
    ) -> Self {
        Self {
            source,
            name: name.into(),
            call_id: call_id.into(),
            result_id: result_id.into(),
            arguments: String::new(),
            result: String::new(),
            tool_deps: Vec::new(),
            mixed: false,
            is_error: false,
            images: Vec::new(),
        }
    }

    fn discovery(&self, target: Wire, loaded: &BTreeSet<&String>) -> Discovery {
        if (self.tool_deps.is_empty() && self.name != "ToolSearch")
            || !self.tool_deps.iter().all(|dep| loaded.contains(dep))
        {
            return Discovery::Text;
        }
        match target {
            Wire::Responses => Discovery::ToolSearchOutput(self.tool_deps.clone()),
            Wire::Messages if !self.mixed => Discovery::ToolReference(self.tool_deps.clone()),
            _ => Discovery::Text,
        }
    }

    fn encode_arguments(&self, target: Wire, kind: ToolCallKind) -> String {
        match kind {
            ToolCallKind::Custom => self.arguments.clone(),
            ToolCallKind::Function => match self.name.as_str() {
                "apply_patch" => serde_json::json!({ "patch": self.arguments }).to_string(),
                "ToolSearch" if target == Wire::Responses => {
                    match serde_json::from_str::<serde_json::Value>(&self.arguments) {
                        Ok(args) if args["query"].is_string() => self.arguments.clone(),
                        _ => r#"{"query":""}"#.into(),
                    }
                }
                _ if serde_json::from_str::<serde::de::IgnoredAny>(&self.arguments).is_err() => {
                    "{}".into()
                }
                _ => self.arguments.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Discovery {
    ToolSearchOutput(Vec<String>),
    ToolReference(Vec<String>),
    Text,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ProjectedPair {
    pub name: String,
    pub call_id: String,
    pub result_id: String,
    pub kind: ToolCallKind,
    pub arguments: String,
    pub result: String,
    pub is_error: bool,
    pub result_images: Vec<String>,
    /// Emit these in a user block immediately following the result.
    pub user_images: Vec<String>,
    pub discovery: Discovery,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Error)]
pub enum PairingError {
    #[error("empty or mismatched tool call and result IDs")]
    InvalidPair,
    #[error("duplicate canonical tool call ID")]
    DuplicateCall,
    #[error("invalid tool name for the source profile")]
    InvalidTool,
}

fn stem(id: &str) -> &str {
    id.split_once('|').map_or(id, |(call, _)| call)
}

/// A bounded wire ID is reversible within this projection. Both halves of
/// the original composite IDs remain available to the caller.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ToolProjection<'a> {
    pub pairs: Vec<ProjectedPair>,
    originals: BTreeMap<String, &'a CompletedPair>,
}

impl<'a> ToolProjection<'a> {
    pub fn original(&self, wire_id: &str) -> Option<&'a CompletedPair> {
        self.originals.get(wire_id).copied()
    }
}

fn allocate_tool_call_id(
    target: Wire,
    stem: &str,
    used: &BTreeMap<String, &CompletedPair>,
) -> String {
    let limit = match target {
        Wire::Responses => return stem.to_owned(),
        Wire::Chat => 40,
        Wire::Messages | Wire::GenerateContent | Wire::Interactions => 64,
    };
    if stem.len() <= limit
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !used.contains_key(stem)
    {
        return stem.to_owned();
    }
    // A legal stem may spell an alias. Resolve in encounter order so an
    // appended call never renames an earlier one. Even a u64 suffix fits Chat.
    let hash = blake3::hash(stem.as_bytes()).to_hex();
    let mut id = format!("c-{:.32}", hash.as_str());
    let mut suffix = 0u64;
    while used.contains_key(&id) {
        suffix += 1;
        id = format!("c-{:.20}-{suffix:x}", hash.as_str());
    }
    id
}

/// Match composite IDs by call stem before assigning a wire ID to the pair.
pub fn project_pairs<'a>(
    history: &'a [CompletedPair],
    target: Wire,
    loaded: &DeferredToolsLoaded,
    patch: PatchMode,
) -> Result<ToolProjection<'a>, PairingError> {
    let mut stems = BTreeSet::new();
    let mut originals = BTreeMap::new();
    let loaded = loaded.names.iter().collect();
    let mut pairs = Vec::with_capacity(history.len());
    for item in history {
        let call = stem(&item.call_id);
        if call.is_empty() || call != stem(&item.result_id) {
            return Err(PairingError::InvalidPair);
        }
        if !stems.insert(call) {
            return Err(PairingError::DuplicateCall);
        }
        let name = item.name.as_str();
        if name.is_empty()
            || (matches!(name, "Create" | "Edit" | "apply_patch")
                && !item.source.live_tools().contains(&name))
        {
            return Err(PairingError::InvalidTool);
        }
        let id = allocate_tool_call_id(target, call, &originals);
        originals.insert(id.clone(), item);
        let kind = patch.kind(target, name);
        let mut result = item.result.clone();
        let (result_images, user_images) = match target {
            Wire::Messages if item.is_error => (Vec::new(), item.images.clone()),
            Wire::Chat => {
                for _ in &item.images {
                    if !result.is_empty() {
                        result.push('\n');
                    }
                    result.push_str("[image omitted]");
                }
                (Vec::new(), Vec::new())
            }
            _ => (item.images.clone(), Vec::new()),
        };
        pairs.push(ProjectedPair {
            name: item.name.clone(),
            call_id: id.clone(),
            result_id: id,
            kind,
            arguments: item.encode_arguments(target, kind),
            result,
            is_error: item.is_error,
            result_images,
            user_images,
            discovery: item.discovery(target, &loaded),
        });
    }
    Ok(ToolProjection { pairs, originals })
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AsyncTool {
    Exec,
    Notify,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AsyncItem<'a> {
    Call {
        tool: AsyncTool,
        id: &'a str,
    },
    Result {
        id: &'a str,
        output: &'a str,
    },
    User(&'a str),
    Observation {
        tool: AsyncTool,
        id: &'a str,
        output: &'a str,
    },
}

/// Use the projected call ID for both the adjacent close and any late output.
pub fn lower_async<'a>(
    target: Wire,
    tool: AsyncTool,
    id: &'a str,
    output: &'a str,
    interjection: Option<&'a str>,
) -> Vec<AsyncItem<'a>> {
    use AsyncItem::{Call, Observation, Result, User};
    let call = Call { tool, id };
    let result = Result { id, output };
    let Some(user) = interjection else {
        return vec![call, result];
    };
    match target {
        Wire::Messages | Wire::GenerateContent | Wire::Interactions => vec![
            call,
            Result {
                id,
                output: "pending",
            },
            User(user),
            Observation { tool, id, output },
        ],
        Wire::Responses | Wire::Chat => vec![call, User(user), result],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeferredContext::{Compacted, Continuing, FirstTurn};
    use DeferredProjection::{ClientSearch, Eager, Messages};
    use FileEditToolProfile::{ApplyPatch, CreateEdit};

    fn edit(id: &str) -> CompletedPair {
        CompletedPair::new(
            CreateEdit,
            "Edit",
            format!("{id}|call"),
            format!("{id}|result"),
        )
    }

    fn project(history: &[CompletedPair], target: Wire) -> Vec<ProjectedPair> {
        project_pairs(
            history,
            target,
            &DeferredToolsLoaded::default(),
            PatchMode::default(),
        )
        .unwrap()
        .pairs
    }

    #[test]
    fn matches_stems_before_normalizing_and_never_reassigns_an_earlier_id() {
        let boundary = "a_7-".repeat(16);
        assert_eq!(
            project(&[edit(&boundary)], Wire::Messages)[0].call_id,
            boundary
        );
        for bad in [edit("a.b"), edit(&"x".repeat(450))] {
            let first = project(std::slice::from_ref(&bad), Wire::Messages);
            assert!((1..=64).contains(&first[0].call_id.len()));
            let legal = edit(&first[0].call_id);
            for history in [[bad.clone(), legal.clone()], [legal, bad]] {
                let short = project(&history[..1], Wire::Messages);
                let full = project(&history, Wire::Messages);
                assert_eq!(full[..1], short);
                assert_ne!(full[0].call_id, full[1].call_id);
                assert!(full.iter().all(|pair| pair.call_id == pair.result_id));
            }
        }

        let invalid = |pairs: &[CompletedPair]| {
            project_pairs(
                pairs,
                Wire::Messages,
                &DeferredToolsLoaded::default(),
                PatchMode::Freeform,
            )
            .map(|projection| projection.pairs)
        };
        let mismatched = CompletedPair::new(CreateEdit, "Edit", "a.b|same", "a-b|same");
        assert_eq!(invalid(&[mismatched]), Err(PairingError::InvalidPair));
        assert_eq!(invalid(&[edit("")]), Err(PairingError::InvalidPair));
        assert_eq!(
            invalid(&[edit("a.b"), edit("a.b")]),
            Err(PairingError::DuplicateCall)
        );
    }

    #[test]
    fn foreign_history_keeps_patch_payload_across_switch_and_sticky_422() {
        let mut patch = CompletedPair::new(ApplyPatch, "apply_patch", "a.b|i", "a.b|j");
        patch.arguments = "*** Begin Patch\n*** Delete File: old\n*** End Patch".into();
        let history = [patch, edit("call2")];
        let original = history.clone();
        assert_eq!(CreateEdit.live_tools(), ["Create", "Edit"]);
        assert_eq!(ApplyPatch.live_tools(), ["apply_patch"]);
        let free = project(&history, Wire::Responses);
        assert_eq!(free[0].call_id, "a.b");
        assert_eq!(free[0].kind, ToolCallKind::Custom);
        assert_eq!(free[0].arguments, history[0].arguments);
        assert_eq!(free[1].kind, ToolCallKind::Function);
        assert_eq!(free[1].arguments, "{}");
        let mode = PatchMode::Freeform;
        assert_eq!(mode.after_response(Wire::Responses, CreateEdit, 422), mode);
        assert_eq!(mode.after_response(Wire::Messages, ApplyPatch, 422), mode);
        let demoted = mode.after_response(Wire::Responses, ApplyPatch, 422);
        assert_eq!(
            demoted.after_response(Wire::Responses, ApplyPatch, 200),
            PatchMode::Json
        );
        for (wire, mode) in [
            (Wire::Responses, demoted),
            (Wire::Messages, mode),
            (Wire::Chat, mode),
            (Wire::GenerateContent, mode),
            (Wire::Interactions, mode),
        ] {
            let projected = project_pairs(&history, wire, &DeferredToolsLoaded::default(), mode)
                .unwrap()
                .pairs;
            assert_eq!(projected[0].name, "apply_patch");
            assert_eq!(projected[1].name, "Edit");
            assert_eq!(projected[0].kind, ToolCallKind::Function);
            let args: serde_json::Value = serde_json::from_str(&projected[0].arguments).unwrap();
            assert_eq!(args["patch"], history[0].arguments);
        }
        assert_eq!(history, original);
    }

    #[test]
    fn deferred_projection_distinguishes_turn_registry_and_load_order() {
        let registry = ["A".into(), "B".into(), "C".into()];
        let empty = DeferredToolsLoaded::default();
        let loaded = DeferredToolsLoaded::fold(&[
            DeferredToolsLoaded {
                names: vec!["B".into()],
            },
            DeferredToolsLoaded {
                names: vec!["A".into(), "B".into()],
            },
        ]);
        assert_eq!(loaded.names, ["B", "A"]);
        for turn in [FirstTurn, Continuing, Compacted] {
            assert_eq!(
                project_deferred(Wire::Messages, &registry, &empty, turn),
                Messages {
                    schemas: vec![],
                    placeholder: turn == FirstTurn
                }
            );
            assert_eq!(
                project_deferred(Wire::Responses, &registry, &loaded, turn),
                ClientSearch {
                    additional_tools: if turn == Continuing {
                        vec![]
                    } else {
                        loaded.names.clone()
                    }
                }
            );
        }
        assert_eq!(
            project_deferred(Wire::Messages, &registry, &loaded, Continuing),
            Messages {
                schemas: vec!["A".into(), "B".into()],
                placeholder: false
            }
        );
        assert_eq!(
            project_deferred(Wire::Chat, &registry, &loaded, Continuing),
            Eager {
                schemas: loaded.names.clone(),
                tool_search: true
            }
        );
        assert_eq!(
            project_deferred(Wire::Interactions, &[], &empty, FirstTurn),
            Eager {
                schemas: vec![],
                tool_search: false
            }
        );
    }

    #[test]
    fn discovery_uses_only_the_current_items_dependencies() {
        let loaded = DeferredToolsLoaded {
            names: vec!["A".into()],
        };
        let mut history = [
            CompletedPair::new(CreateEdit, "ToolSearch", "1", "1"),
            edit("2"),
            edit("3"),
        ];
        history[0].arguments = r#"{"query":42}"#.into();
        history[0].tool_deps = loaded.names.clone();
        history[1].tool_deps = vec!["A".into(), "B".into()];
        history[2].tool_deps = loaded.names.clone();
        history[2].mixed = true;
        let on = |wire| {
            project_pairs(&history, wire, &loaded, PatchMode::default())
                .unwrap()
                .pairs
        };
        let messages = on(Wire::Messages);
        assert_eq!(
            messages[0].discovery,
            Discovery::ToolReference(loaded.names.clone())
        );
        assert_eq!(messages[1].discovery, Discovery::Text);
        assert_eq!(messages[2].discovery, Discovery::Text);
        let responses = on(Wire::Responses);
        assert_eq!(responses[0].arguments, r#"{"query":""}"#);
        assert_eq!(responses[1].discovery, Discovery::Text);
        assert_eq!(
            responses[2].discovery,
            Discovery::ToolSearchOutput(loaded.names.clone())
        );
        assert!(
            on(Wire::GenerateContent)
                .iter()
                .all(|p| p.discovery == Discovery::Text)
        );
    }

    #[test]
    fn error_images_move_to_a_following_user_block_or_become_text() {
        let mut history = [edit("1"), edit("2")];
        for item in &mut history {
            item.images = vec!["one".into(), "two".into()];
            item.result = "details".into();
        }
        history[0].is_error = true;
        let messages = project(&history, Wire::Messages);
        assert!(messages[0].result_images.is_empty());
        assert_eq!(messages[0].user_images, history[0].images);
        assert_eq!(messages[1].result_images, history[1].images);
        assert!(messages[1].user_images.is_empty());
        for pair in project(&history, Wire::Chat) {
            assert!(pair.result_images.is_empty() && pair.user_images.is_empty());
            assert_eq!(pair.result, "details\n[image omitted]\n[image omitted]");
        }
    }

    #[test]
    fn strict_wires_close_once_then_attribute_late_outputs() {
        use AsyncItem::{Call, Observation, Result, User};
        let id = "call";
        let output = "done";
        for tool in [AsyncTool::Exec, AsyncTool::Notify] {
            let call = Call { tool, id };
            let result = Result { id, output };
            let user = User("wait");
            let pending = Result {
                id,
                output: "pending",
            };
            let observation = Observation { tool, id, output };
            for wire in [Wire::Messages, Wire::GenerateContent, Wire::Interactions] {
                assert_eq!(lower_async(wire, tool, id, output, None), [call, result]);
                assert_eq!(
                    lower_async(wire, tool, id, output, Some("wait")),
                    [call, pending, user, observation]
                );
            }
            for wire in [Wire::Responses, Wire::Chat] {
                assert_eq!(
                    lower_async(wire, tool, id, output, Some("wait")),
                    [call, user, result]
                );
            }
        }
    }
}
