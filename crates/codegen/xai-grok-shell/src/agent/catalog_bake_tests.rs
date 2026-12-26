//! CATALOG-BAKE-1 (apex-071): baked catalog (generated + curated overlay)
//! parse + Layer-1 seam tests.
//!
//! v2 (operator-adjudicated 3-delta, 2026-09-19):
//! - D1: the merged catalog bakes IN PLACE into `default_models.json`
//!   (upstream shape: role pins + models array). There is no separate
//!   baked layer anymore — the bundled seed IS the catalog.
//! - D2: the seed path consumes the enriched `xai-grok-models` rows
//!   (rich O/H fields + the generated cap aliases), so the offline
//!   fallback carries the whole curated catalog.
//! - D3: the gate is fail-closed on overlay completeness (python side);
//!   the overlay is the single curated place for wire semantics.
//!
//! What these tests pin:
//! - overlay (O/H) values ride the bundled rows (overlay wins over
//!   generated; the pre-bake seed rows migrate byte-for-value into the
//!   overlay, so the merged pre-bake rows differ from the old seed ONLY
//!   where the operator curation says so);
//! - generated (C) caps survive the merge (generated wins over defaults,
//!   curated overlay beats generated on collision);
//! - donor contract: the PRE_BAKE_SEED_KEYS rows are the ONLY donors for
//!   prefetched (live) rows — the generated additions ride the fallback
//!   but never donate (live fetch still wins when present);
//! - the row-aware seams run at resolution on ALL bundled rows
//!   (ZC-PREBAKE-SEAM-1 / apex-b0f: the pre-bake seam exemption is
//!   retired — the mechanism is taken wholesale upon the feature gate;
//!   the PRE_BAKE_SEED_KEYS DONOR contract stays pre-bake-only);
//! - role pins ride the baked file (crate accessors read them);
//! - the 11-row apex-93d frontier fixture (generated naming:
//!   `max_input_tokens`/`max_output_tokens`) parses through the same
//!   enriched crate struct with the ceiling values surviving the fold.

use std::num::NonZeroU64;

use indexmap::IndexMap;

use crate::agent::config::{
    default_model_entries, entry_config_from_default_row, resolve_model_list, Config, EnvKeys,
    EndpointsConfig, ModelEntry, ModelInfo, PRE_BAKE_SEED_KEYS,
};
use crate::models::DefaultModelEntry;
use crate::sampling::ApiBackend;

/// Two Claude, five Gemini, three OpenAI and one Grok row.
const BUNDLED_ROW_COUNT: usize = 11;

/// A synthetic prefetched (live) row: the proxy omitted `context_window`
/// (the fetch hydration placeholder — seam-eligible for donor inheritance)
/// and no `api_backend` (built-in default — seam-eligible for fills).
fn live_row(model_id: &str) -> ModelEntry {
    let mut entry = ModelEntry {
        info: ModelInfo::fallback(model_id),
        mtls_cert_dir: None,
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
    };
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    entry
}

#[test]
fn baked_context_windows_and_native_transport_survive_the_seed_mapping() {
    let row: DefaultModelEntry = serde_json::from_value(serde_json::json!({
        "model":"gemini-4-argon",
        "api_backend":"generate_content",
        "auth_scheme":"x_goog_api_key",
        "base_url":"https://proxy.example.invalid/v1beta",
        "server_tools":"code_execution",
        "context_window":1048576,
        "context_windows":[262144,500000,1048576]
    }))
    .unwrap();
    let entry = entry_config_from_default_row(&row, &EndpointsConfig::default());
    assert_eq!(
        (
            entry.context_window.get(),
            entry
                .context_windows
                .iter()
                .map(|window| window.get())
                .collect::<Vec<_>>(),
            entry.api_backend,
            entry.auth_scheme,
            entry.base_url,
            entry.api_base_url,
            entry.server_tools
        ),
        (
            1048576,
            vec![262144, 500000, 1048576],
            ApiBackend::GenerateContent,
            Some(xai_grok_sampling_types::AuthScheme::XGoogApiKey),
            "https://proxy.example.invalid/v1beta".to_owned(),
            None,
            Some("code_execution".to_owned())
        )
    );
}

#[test]
fn baked_context_windows_and_native_transport_match_toml_rows() {
    let raw = r#"[model.gemini-4-argon]
api_backend = "interactions"
auth_scheme = "x_goog_api_key"
base_url = "https://generativelanguage.googleapis.com/v1beta"
server_tools = "code_execution"
context_window = 1048576
context_windows = [262144, 500000, 1048576]
"#;
    let cfg = Config::new_from_toml_cfg(&toml::from_str(raw).unwrap()).unwrap();
    let resolved = resolve_model_list(&cfg, None);
    let baked = default_model_entries(&EndpointsConfig::default());
    let read = |info: &ModelInfo| {
        (
            info.context_window,
            info.context_windows.clone(),
            info.api_backend.clone(),
            info.auth_scheme,
            info.base_url.clone(),
            info.server_tools.clone(),
        )
    };
    assert_eq!(
        read(&baked["gemini-4-argon"].info),
        read(&resolved["gemini-4-argon"].info)
    );
    // Explicit generate_content TOML override remains intact for alternate overlays / Vertex AI.
    let gc_raw = r#"[model.gemini-4-argon]
api_backend = "generate_content"
"#;
    let gc_cfg = Config::new_from_toml_cfg(&toml::from_str(gc_raw).unwrap()).unwrap();
    let gc_resolved = resolve_model_list(&gc_cfg, None);
    assert_eq!(
        gc_resolved["gemini-4-argon"].info.api_backend,
        ApiBackend::GenerateContent
    );
}

#[test]
fn bundled_catalog_parses_rich_rows() {
    let entries = default_model_entries(&EndpointsConfig::default());
    assert_eq!(
        entries.len(),
        BUNDLED_ROW_COUNT,
        "one bundled row per generated model + the bake-listed seed row"
    );

    // Overlay (O/H) values ride the rows — overlay wins over generated.
    let sol = &entries["gpt-6.1-sol"].info;
    assert_eq!(sol.api_backend, ApiBackend::Responses);
    assert!(sol.strict_responses_input, "sol: strict responses pin from the overlay");
    assert_eq!(sol.multi_agent_v2, Some(true), "sol: v2 multi-agent gate");
    assert_eq!(sol.model_family.as_deref(), Some("codex"));
    assert_eq!(
        sol.extra_headers.get("x-litellm-tags"),
        None,
        "sol: untagged (ZC-EAST2-UNPIN-1 / apex-ayl.126.6 — the East US 2 pin was removed)"
    );
    assert!(!sol.supports_backend_search, "sol: overlay pins backend search off");
    assert_eq!(
        sol.reasoning_efforts.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
        ["low", "medium", "high", "max", "ultra"],
        "sol: curated menu wins over the old seed's xhigh-including menu"
    );

    assert_eq!(sol.context_window, NonZeroU64::new(922_000).unwrap());
    assert_eq!(
        sol.context_windows
            .iter()
            .map(|window| window.get())
            .collect::<Vec<_>>(),
        vec![262144, 500000, 922000]
    );
    // ... while the generated output cap survives (the overlay is
    // C-class-free by design).
    assert_eq!(sol.max_completion_tokens, Some(128_000));
    assert_eq!(
        sol.name.as_deref(),
        Some("GPT-6.1 Sol"),
        "sol: seed name migrated"
    );
    assert_eq!(
        sol.auto_compact_threshold_percent,
        Some(80),
        "sol: seed compaction curation"
    );

    // grok-4.7: the overlay cures what the old seed did not own —
    // supports_backend_search flips true -> false (config.toml rule).
    let grok = &entries["grok-4.7"].info;
    assert!(
        !grok.supports_backend_search,
        "grok-4.7: overlay backend_search=false"
    );
    assert_eq!(
        grok.context_window,
        NonZeroU64::new(524_288).unwrap(),
        "grok-4.7: qualified U0 Grok 4.7 input cap"
    );
    assert_eq!(
        grok.max_completion_tokens,
        Some(524_288),
        "grok-4.7: qualified U0 Grok 4.7 output cap"
    );
    assert_eq!(
        grok.reasoning_efforts.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
        ["xhigh", "ultra", "high", "medium", "low"],
        "grok-4.7: seed menu survives + kb6 ultra after the top tier (xhigh)"
    );

    // Anthropic pinned to messages + 1h cache + family — never left to
    // inference.
    let sonnet5 = &entries["claude-sonnet-5.5"].info;
    assert_eq!(sonnet5.api_backend, ApiBackend::Messages);
    assert_eq!(sonnet5.cache_ttl.as_deref(), Some("1h"));
    assert_eq!(sonnet5.multi_agent_v2, Some(false), "Sonnet 5.5 stays quarantined");
    for (key, entry) in &entries {
        if key.as_str().starts_with("claude-") {
            assert_eq!(
                entry.info.api_backend,
                ApiBackend::Messages,
                "{key}: every claude row in the catalog is messages-pinned"
            );
            assert_eq!(
                entry.info.model_family.as_deref(),
                Some("anthropic"),
                "{key}: claude rows carry the anthropic family (D3 required field)"
            );
        }
    }

    // Curated menu row: the explicit pin rides the row (the row-aware
    // seams run at resolution, not parse time — see the fallback test).
    // The legacy gpt-4 row and the embedding rows left the menu at the
    // apex-ayl.129 cut; gemini-3.8-flash is their stand-in for the
    // "explicit pin + generated caps" shape.
    let gem = &entries["gemini-3.8-flash"].info;
    assert_eq!(gem.api_backend, ApiBackend::Interactions);
    assert_eq!(
        gem.tool_search,
        xai_grok_sampling_types::ToolSearchMode::Client
    );
    assert_eq!(
        gem.auth_scheme,
        xai_grok_sampling_types::AuthScheme::XGoogApiKey
    );
    assert_eq!(
        gem.base_url,
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(gem.server_tools.as_deref(), Some("code_execution"));
    assert_eq!(gem.model_family.as_deref(), Some("google"));
    assert_eq!(gem.context_window, NonZeroU64::new(1_048_576).unwrap());
    assert_eq!(gem.max_completion_tokens, Some(65_536));

    let helium = &entries["gemini-helium"].info;
    assert_eq!(helium.api_backend, ApiBackend::Interactions);
    assert_eq!(
        helium.tool_search,
        xai_grok_sampling_types::ToolSearchMode::Client
    );
    assert_eq!(
        helium.auth_scheme,
        xai_grok_sampling_types::AuthScheme::XGoogApiKey
    );
    let helium_efforts: Vec<xai_grok_sampling_types::ReasoningEffort> = helium
        .reasoning_efforts
        .iter()
        .map(|o| o.value)
        .collect();
    assert_eq!(
        helium_efforts,
        vec![
            xai_grok_sampling_types::ReasoningEffort::Minimal,
            xai_grok_sampling_types::ReasoningEffort::Low,
            xai_grok_sampling_types::ReasoningEffort::Medium,
            xai_grok_sampling_types::ReasoningEffort::High,
            xai_grok_sampling_types::ReasoningEffort::Xhigh,
        ]
    );
}

#[test]
fn pre_bake_seed_rows_keep_the_head_donor_contract() {
    let historical = grok_bake_is_historical();
    let entries = default_model_entries(&EndpointsConfig::default());
    for key in PRE_BAKE_SEED_KEYS {
        assert_eq!(
            entries.contains_key(key),
            historical && key == "grok-4.6",
            "{key}: only the guarded historical bake retains a donor"
        );
    }
    let donor_fields = |key: &str| {
        let info = &entries[key].info;
        (info.api_backend.clone(), info.context_window.get())
    };
    if historical {
        assert_eq!(donor_fields("grok-4.6"), (ApiBackend::Responses, 524_288));
    } else {
        assert!(!PRE_BAKE_SEED_KEYS.contains(&"grok-4.7"));
        assert_eq!(donor_fields("grok-4.7"), (ApiBackend::Responses, 524_288));
    }
}

/// Donation contract since 69112184 (matching upstream 2bdd1d6a config.rs:2843-2858,
/// 2863-2864): every same-key bundled row donates its window and backend to a
/// prefetched placeholder. `PRE_BAKE_SEED_KEYS` no longer gates donation.
/// (The test id is kept so earlier gate logs stay comparable.)
#[test]
fn donor_map_is_pre_bake_seed_keys_only() {
    let bundled = default_model_entries(&EndpointsConfig::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("grok-4.6".to_string(), live_row("grok-4.6"));
    prefetched.insert("grok-4.7".to_string(), live_row("grok-4.7"));
    prefetched.insert(
        "claude-sonnet-5.5".to_string(),
        live_row("claude-sonnet-5.5"),
    );
    let resolved = resolve_model_list(&Config::default(), Some(prefetched));
    // A key with a bundled row inherits that row's window; a key without one
    // keeps the raw 256k hydration placeholder.
    for key in ["grok-4.6", "grok-4.7", "claude-sonnet-5.5"] {
        let expected = bundled
            .get(key)
            .map_or(256_000, |row| row.info.context_window.get());
        assert_eq!(
            resolved[key].info.context_window,
            NonZeroU64::new(expected).unwrap(),
            "{key}: the same-key bundled row donates its window; no bundled row keeps the placeholder"
        );
    }
    assert_eq!(
        resolved["grok-4.7"].info.context_window,
        bundled["grok-4.7"].info.context_window,
        "Grok 4.7 donates now that every same-key bundled row can"
    );
    for key in ["grok-4.6", "grok-4.7"] {
        assert_eq!(resolved[key].info.api_backend, ApiBackend::Responses);
        assert_eq!(resolved[key].info.model_family.as_deref(), Some("xai"));
    }
    let claude = &resolved["claude-sonnet-5.5"];
    assert_eq!(
        claude.info.api_backend,
        ApiBackend::Messages,
        "the bundled Claude row donates its Messages backend"
    );
    assert_eq!(claude.info.feed_api_backend, None);
}

/// An explicit `xai` family on a Claude key does not stop the same-key bundled
/// row donating (69112184, upstream 2bdd1d6a config.rs:2843-2858): the window
/// and the Messages backend both come from the bundled row; the family stays
/// the operator's. (The test id is kept so earlier gate logs stay comparable.)
#[test]
fn non_seed_claude_with_xai_family_does_not_inherit_bundled_messages() {
    let bundled = default_model_entries(&EndpointsConfig::default());
    let mut row = live_row("claude-sonnet-5.5");
    row.info.model_family = Some("xai".to_string());
    let prefetched = IndexMap::from([("claude-sonnet-5.5".to_string(), row)]);
    let resolved = resolve_model_list(&Config::default(), Some(prefetched));
    let claude = &resolved["claude-sonnet-5.5"];
    assert_eq!(
        claude.info.context_window,
        bundled["claude-sonnet-5.5"].info.context_window,
        "the same-key bundled row donates the window"
    );
    assert_eq!(claude.info.model_family.as_deref(), Some("xai"));
    assert_eq!(claude.info.feed_api_backend, None);
    assert_eq!(
        claude.info.api_backend,
        ApiBackend::Messages,
        "the same-key bundled row donates its Messages backend"
    );
}

#[test]
fn fallback_path_seams_run_on_all_bundled_rows() {
    let resolved = resolve_model_list(&Config::default(), None); // fetch dead
    assert_eq!(resolved.len(), BUNDLED_ROW_COUNT);

    // Curated pins survive the row-aware seams (explicit non-default
    // values are seam-invisible).
    // Curated menu rows: the explicit pins survive the row-aware seams
    // (the seams run on every bundled row at resolution, apex-b0f).
    let g5c = resolved
        .get("gpt-6.1-terra")
        .expect("gpt-6.1-terra rides the fallback");
    assert_eq!(
        g5c.info.api_backend,
        ApiBackend::Responses,
        "curated responses pin survives the seams"
    );
    assert_eq!(g5c.info.model_family.as_deref(), Some("codex"));
    let gpt4 = resolved
        .get("claude-sonnet-5.5")
        .expect("claude-sonnet-5.5 rides the fallback");
    assert_eq!(
        gpt4.info.api_backend,
        ApiBackend::Messages,
        "curated legacy pin: the slug inference is a no-op on it"
    );

    // The curated 5-item menu (low..ultra) is baked — an explicit menu
    // beats the slug seam at resolution (the seam no longer infers for
    // this row).
    let g51 = resolved
        .get("gpt-6.1-terra")
        .expect("gpt-6.1-terra rides the fallback");
    assert_eq!(
        g51.info.reasoning_efforts.len(),
        5,
        "curated 5-item menu rides the fallback row"
    );

    // Pre-bake rows keep their curated menus (explicit values are
    // seam-invisible — the seams run on them too, apex-b0f);
    // kb6 inserts ultra after the top tier in each. grok-4.5 left the
    // menu at the apex-ayl.129 cut.
    let grok47 = resolved
        .get("grok-4.7")
        .expect("grok-4.7 rides the fallback");
    assert_eq!(grok47.info.reasoning_efforts.len(), 5);
    assert!(
        !grok47.info.supports_backend_search,
        "overlay curation rides the fallback row"
    );
}

/// ZC-PREBAKE-SEAM-1 (apex-b0f): the row-aware seams run on ALL bundled
/// rows — the `PRE_BAKE_SEED_KEYS` seam exemption is retired (operator
/// ruling 2026-09-24: the mechanism is taken wholesale upon the feature
/// gate). Under the retired exemption a no-endpoint env's
/// `endpoints.default_env_key` (apex-deploy: the built-in CODEX -> APEX
/// pair) silently skipped the pre-bake seed rows, so `gpt-5.6-sol`
/// failed closed on model switch in the no-endpoint baked-catalog
/// situation while `gpt-5.6-sol-1m` (non-pre-bake, fill-receiving)
/// worked. The donor contract stays pre-bake-only (separate pin).
#[test]
fn fallback_path_seams_run_on_pre_bake_rows_too() {
    let historical = grok_bake_is_historical();
    let mut cfg = Config::default();
    cfg.endpoints.default_env_key = Some(EnvKeys::single("PROXY_TEST_KEY"));
    let resolved = resolve_model_list(&cfg, None);
    assert!(!resolved.contains_key("gpt-5.6-sol"));
    assert!(!resolved.contains_key("grok-4.5"));
    let keys = if historical {
        vec!["grok-4.6"]
    } else {
        assert!(!resolved.contains_key("grok-4.6"));
        assert!(
            PRE_BAKE_SEED_KEYS
                .into_iter()
                .all(|key| !resolved.contains_key(key))
        );
        vec!["gpt-6.1-sol", "grok-4.7"]
    };
    for key in keys {
        let entry = resolved
            .get(key)
            .unwrap_or_else(|| panic!("{key} must ride the bundled fallback"));
        assert_eq!(
            entry.env_key.as_ref().map(|k| k.names()),
            Some(vec!["PROXY_TEST_KEY"]),
            "{key}: bundled rows must receive the endpoint default_env_key fill"
        );
    }
}

#[test]
fn apex_93d_fixture_rows_parse_through_the_enriched_crate_entry() {
    // The 11-row frontier fixture (generated naming: max_input_tokens /
    // max_output_tokens) parses through the SAME enriched crate struct
    // the bundled file uses; the ceiling values survive the alias fold.
    const FIXTURE: &str =
        include_str!("../../tests/fixtures/catalog-frontier-11-20260918.json");
    let doc: serde_json::Value = serde_json::from_str(FIXTURE).expect("frontier fixture is valid JSON");
    let rows = doc["models"]
        .as_array()
        .cloned()
        .expect("fixture carries a 'models' array");
    assert_eq!(rows.len(), 11);
    let endpoints = EndpointsConfig::default();
    for row in &rows {
        let id = row["id"].as_str().unwrap();
        let parsed: DefaultModelEntry =
            serde_json::from_value(row.clone()).unwrap_or_else(|e| panic!("{id}: {e}"));
        let cfg = entry_config_from_default_row(&parsed, &endpoints);
        let want_cw = row["max_input_tokens"].as_u64().expect("frontier row carries max_input");
        assert_eq!(cfg.context_window.get(), want_cw, "{id}: input ceiling survives the alias fold");
        let want_out = row["max_output_tokens"].as_u64().expect("frontier row carries max_output");
        assert_eq!(
            cfg.max_completion_tokens,
            Some(u32::try_from(want_out).unwrap()),
            "{id}: output ceiling survives the alias fold"
        );
    }
    // Spot-check the comb section 4 matrix headline value.
    let sol: DefaultModelEntry =
        serde_json::from_value(rows[0].clone()).expect("first fixture row is gpt-5.6-sol");
    let cfg = entry_config_from_default_row(&sol, &endpoints);
    assert_eq!(cfg.context_window, NonZeroU64::new(922_000).unwrap());
    assert_eq!(cfg.max_completion_tokens, Some(128_000));
}

#[test]
fn role_pins_come_from_the_baked_file() {
    // D1: the merged file keeps the upstream role pins (curated in the
    // overlay, written by the gate); the crate accessors read them.
    assert_eq!(crate::models::default_model(), "gpt-6.1-terra");
    assert_eq!(
        crate::models::default_web_search_model(),
        "gemini-3.8-flash"
    );
    assert_eq!(
        crate::models::default_image_description_model(),
        "gpt-6.1-terra"
    );
    assert_eq!(
        crate::models::default_session_summary_model(),
        "gpt-6.1-terra"
    );
    assert_eq!(
        crate::models::default_web_fetch_model(),
        Some("gemini-3.8-flash")
    );
    let root: serde_json::Value =
        serde_json::from_str(crate::models::DEFAULT_MODELS_JSON).expect("baked catalog JSON");
    for (pin, model) in [
        ("default", "gpt-6.1-terra"),
        ("web_search", "gemini-3.8-flash"),
        ("web_fetch", "gemini-3.8-flash"),
        ("image_description", "gpt-6.1-terra"),
        ("session_summary", "gpt-6.1-terra"),
    ] {
        assert_eq!(
            root[pin].as_str(),
            Some(model),
            "role pin {pin} rides the baked file"
        );
    }
    let entries = default_model_entries(&EndpointsConfig::default());
    let web = &entries[crate::models::default_web_search_model()].info;
    assert_eq!(
        (
            &web.api_backend,
            web.auth_scheme,
            web.base_url.as_str(),
            web.server_tools.as_deref()
        ),
        (
            &ApiBackend::Interactions,
            xai_grok_sampling_types::AuthScheme::XGoogApiKey,
            "https://generativelanguage.googleapis.com/v1beta",
            Some("code_execution")
        )
    );
    assert_eq!(
        root["models"].as_array().map(|a| a.len()),
        Some(BUNDLED_ROW_COUNT),
        "the models array is the merged catalog"
    );
}

fn grok_bake_is_historical() -> bool {
    let entries = default_model_entries(&EndpointsConfig::default());
    let active: Vec<_> = PRE_BAKE_SEED_KEYS
        .into_iter()
        .filter(|key| entries.contains_key(*key))
        .collect();
    let historical = match active.as_slice() {
        ["grok-4.6"] => true,
        [] => false,
        _ => panic!("unexpected embedded donor intersection: {active:?}"),
    };
    let mut expected = vec![
        "claude-opus-5.5",
        "claude-sonnet-5.5",
        "gemini-3.1-pro-preview",
        "gemini-3.8-flash",
        "gemini-4-argon",
        "gemini-4-carbon",
        "gemini-helium",
        "gpt-6-luna",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        if historical { "grok-4.6" } else { "grok-4.7" },
    ];
    expected.sort_unstable();
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        expected,
        "the folded ten-row catalogue retains the Grok donor contract"
    );
    historical
}
