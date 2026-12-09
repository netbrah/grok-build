//! AUTHORITY-47B-1 (apex-72c): the 47b per-field authority replay must
//! attribute values that come from a BUNDLED (baked) row to
//! `FieldSource::BundledRow` for keys WITHOUT a prefetched (live) row.
//!
//! Since CATALOG-BAKE-1, bundled rows routinely carry EXPLICIT fields
//! (api_backend, model_family, menus) that the effective resolver uses
//! for offline bindings. The replay sourced such keys from the built-in
//! default (the built-in tier owned non-prefetched entries and no seam
//! ever ran on them), so the STOP-4 debug_asserts fired in DEBUG builds
//! on offline bundled-row bindings (release: silent wrong audit data).
//!
//! Placement: declared from config.rs via `#[path]` (33z
//! config_schema_tests precedent) — config_tests.rs was owned by an
//! in-flight sibling seat at authoring time; the campaign rule forbids
//! interleaving edits there.

use std::num::NonZeroU64;

use indexmap::IndexMap;

use crate::agent::config::{
    bind_messages_wire_model, resolve_model_list, Config, FieldSource, ModelEntry, ModelInfo,
};
use crate::sampling::ApiBackend;

/// A synthetic prefetched (live) row: the remote-hydration 256k cw
/// placeholder (seam-eligible for donor inheritance) and no api_backend
/// (built-in default — seam-eligible for fills). Mirrors the `live_row`
/// helper in catalog_bake_tests.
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

/// (1) Offline bundled row, explicit api_backend: a baked curated
/// gpt-6.x row from the current default_models.json (gpt-6.1-terra). No prefetched
/// row, no config
/// row — the effective resolver's answer is the bundled row itself, and
/// the 47b replay must attribute the explicit fields to BundledRow
/// (values read straight off the real resolver output — STOP-4). At
/// HEAD this binding panics the STOP-4 debug_assert in DEBUG builds
/// (replay sourced the built-in default: ChatCompletions vs the bundled
/// Responses) and the BundledRow variant does not exist.
#[test]
fn offline_bundled_row_fields_are_bundled_row_authority() {
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, None);
    let oracle = resolved
        .get("gpt-6.1-terra")
        .expect("gpt-6.1-terra rides the baked catalog");
    let view = bind_messages_wire_model(&cfg, None, "gpt-6.1-terra")
        .expect("offline bundled row binds (non-Messages backend passes the strict gate)");

    assert_eq!(view.model, oracle.info.model, "gpt-6.1-terra model");
    assert_eq!(
        view.api_backend.value, oracle.info.api_backend,
        "gpt-6.1-terra api_backend value (STOP-4: read off the resolver output)"
    );
    assert_eq!(view.api_backend.value, ApiBackend::Responses, "baked curated responses pin");
    assert!(
        matches!(view.api_backend.source, FieldSource::BundledRow),
        "offline explicit bundled api_backend must be BundledRow, got: {:?}",
        view.api_backend.source
    );
    assert_eq!(
        view.context_window.value, oracle.info.context_window,
        "gpt-6.1-terra context_window value (STOP-4)"
    );
    assert!(
        matches!(view.context_window.source, FieldSource::BundledRow),
        "offline bundled cw must be BundledRow, got: {:?}",
        view.context_window.source
    );
    assert_eq!(
        view.model_family.value.as_deref(),
        oracle.info.model_family.as_deref(),
        "gpt-6.1-terra model_family value (STOP-4)"
    );
    assert!(
        matches!(view.model_family.source, FieldSource::BundledRow),
        "offline explicit bundled model_family must be BundledRow, got: {:?}",
        view.model_family.source
    );
    // kb6 (CATALOG-REQUIRED-CURATION-1): the fill now curates
    // gpt-6.1-terra's menu in the overlay, so the bundled row arrives
    // menu-FULL — the
    // explicit field carries BundledRow authority (semantics unchanged:
    // explicit bundled fields are BundledRow; the attribution now simply
    // reflects a menu-full row).
    assert_eq!(
        view.reasoning_efforts.value, oracle.info.reasoning_efforts,
        "gpt-6.1-terra reasoning_efforts value (STOP-4)"
    );
    assert!(
        matches!(view.reasoning_efforts.source, FieldSource::BundledRow),
        "kb6 menu-full bundled row must be BundledRow, got: {:?}",
        view.reasoning_efforts.source
    );

    // CatalogInference menu-empty coverage (kb6): gpt-4.1 was the
    // menu-[] representative — it left the baked catalog at the
    // apex-ayl.129 curation cut. Every curated menu row is menu-full,
    // so the empty-menu slug-inference attribution path no longer has
    // a bundled-catalog representative (it still runs for
    // live/fetched rows at resolution).
}

/// (a) The donor contract applies to PREFETCHED rows only — unchanged
/// by the BundledRow tier: a live grok-4.6 row at the 256k hydration
/// placeholder inherits the bundled donor values (Donor tier). OFFLINE,
/// the same pre-bake key is its own bundled row — no donation happens
/// offline, so its explicit fields are BundledRow, not Donor.
#[test]
fn pre_bake_donor_contract_unchanged_by_bundled_row_tier() {
    let cfg = Config::default();
    let seed = crate::agent::config::default_model_entries(&cfg.endpoints);
    let active: Vec<_> = crate::agent::config::PRE_BAKE_SEED_KEYS
        .into_iter()
        .filter(|key| seed.contains_key(*key))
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
        "gemini-3.8-flash-cyber",
        "gemini-4-argon",
        "gemini-4-carbon",
        "gemini-4-neon",
        "gpt-6-luna",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6.2-sol",
        if historical { "grok-4.6" } else { "grok-4.7" },
    ];
    expected.sort_unstable();
    assert_eq!(
        seed.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
    let prefetched = IndexMap::from([("grok-4.6".to_string(), live_row("grok-4.6"))]);
    let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));
    let view = bind_messages_wire_model(&cfg, Some(prefetched), "grok-4.6")
        .expect("prefetched grok-4.6 binds");
    assert_eq!(
        view.context_window.value,
        resolved["grok-4.6"].info.context_window
    );
    assert_eq!(
        view.api_backend.value,
        resolved["grok-4.6"].info.api_backend
    );
    if historical {
        assert_eq!(
            view.context_window.source,
            FieldSource::Donor,
            "prefetched donor cw inheritance unchanged"
        );
        assert_eq!(
            view.api_backend.source,
            FieldSource::Donor,
            "prefetched donor api_backend inheritance unchanged"
        );
        assert_eq!(view.context_window.value.get(), 524_288);
    } else {
        assert_eq!(
            (view.context_window.value.get(), view.context_window.source),
            (256_000, FieldSource::BuiltIn)
        );
        assert_eq!(
            (view.api_backend.value, view.api_backend.source),
            (ApiBackend::Responses, FieldSource::CatalogInference)
        );
    }
    let offline = resolve_model_list(&cfg, None);
    let key = if historical {
        "grok-4.6"
    } else {
        assert!(!offline.contains_key("grok-4.6"));
        "grok-4.7"
    };
    let view = bind_messages_wire_model(&cfg, None, key).expect("offline Grok binds");
    assert_eq!(view.api_backend.value, offline[key].info.api_backend);
    assert_eq!(view.context_window.value, offline[key].info.context_window);
    assert_eq!(
        view.api_backend.value,
        if historical {
            ApiBackend::Responses
        } else {
            ApiBackend::ChatCompletions
        }
    );
    assert_eq!(
        view.api_backend.source,
        FieldSource::BundledRow,
        "offline explicit backend is BundledRow, not Donor"
    );
    assert_eq!(view.context_window.value, NonZeroU64::new(524_288).unwrap());
    assert_eq!(
        view.context_window.source,
        FieldSource::BundledRow,
        "offline Grok context is BundledRow"
    );
}

/// (b) Tier order unchanged: an explicit `[model.<key>]` config row
/// beats the bundled row for the same key (offline, no prefetched
/// row) — Config remains the highest tier of the 6-tier chain.
#[test]
fn config_tier_still_wins_over_the_bundled_row() {
    let toml_src = r#"
[model."gpt-5.6-terra"]
api_backend = "responses"
context_window = 250000
model_family = "codex"
"#;
    let cfg = Config::new_from_toml_cfg(&toml::from_str(toml_src).unwrap())
        .expect("config parses");
    let view = bind_messages_wire_model(&cfg, None, "gpt-5.6-terra")
        .expect("offline config-row binding");
    assert!(
        matches!(view.api_backend.source, FieldSource::Config),
        "config api_backend wins over the bundled row, got: {:?}",
        view.api_backend.source
    );
    assert_eq!(view.context_window.value, NonZeroU64::new(250_000).unwrap());
    assert!(
        matches!(view.context_window.source, FieldSource::Config),
        "config cw wins over the bundled row, got: {:?}",
        view.context_window.source
    );
    assert!(
        matches!(view.model_family.source, FieldSource::Config),
        "config family wins over the bundled row, got: {:?}",
        view.model_family.source
    );
}
