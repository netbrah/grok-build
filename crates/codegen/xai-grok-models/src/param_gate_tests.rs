//! Selftest for the P1 param gate (apex-ayl.130 ZC-PARAMSCHEMA-GATE-1).
//!
//! Runs the exact gate logic that `build.rs` executes: the happy path must
//! pass, and a mutated temp schema (fake property added / required property
//! removed) must produce the expected failure. The committed
//! `config.schema.json` is never touched by the tests.

mod param_gate_check {
    include!("param_gate_check.rs");
}
use param_gate_check as gate;

fn manifest() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn real_inputs() -> (String, String, String) {
    let m = manifest();
    (
        std::fs::read_to_string(m.join("../xai-grok-shell/config.schema.json"))
            .expect("read config.schema.json"),
        std::fs::read_to_string(m.join("src/lib.rs")).expect("read src/lib.rs"),
        std::fs::read_to_string(m.join("default_models.json")).expect("read default_models.json"),
    )
}

#[test]
fn selftest_baked_context_windows_and_native_transport_are_modeled() {
    let (schema, lib, baked) = real_inputs();
    let mut value: serde_json::Value = serde_json::from_str(&baked).unwrap();
    value["models"][0]["context_windows"] = serde_json::json!([262144, 500000, 1000000]);
    value["models"][0]["base_url"] = serde_json::json!("https://proxy.example.invalid/v1beta");
    value["models"][0]["server_tools"] = serde_json::json!("code_execution");
    let report = gate::run_gate(&schema, &lib, &serde_json::to_string(&value).unwrap());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn selftest_happy_path_passes() {
    let (schema, lib, baked) = real_inputs();
    let report = gate::run_gate(&schema, &lib, &baked);
    assert!(
        report.errors.is_empty(),
        "unexpected gate errors on the real inputs: {:?}",
        report.errors
    );
    // Derived-constant pins (regression ratchet — update only on an
    // intentional contract change, alongside the gate's allowlists).
    assert_eq!(report.effort_values.len(), 8);
    assert!(report.effort_values.contains(&"xhigh".to_string()));
    assert!(report.effort_values.contains(&"ultra".to_string()));
    assert_eq!(report.required_fields.len(), 17);
    assert!(
        report
            .required_fields
            .contains(&"wire_capabilities".to_string())
    );
    assert!(report.required_fields.contains(&"api_backend".to_string()));
    assert!(
        report
            .required_fields
            .contains(&"reasoning_efforts".to_string())
    );
    assert!(!report.required_fields.contains(&"model".to_string()));
    assert!(
        !report
            .required_fields
            .contains(&"context_window".to_string())
    );
    assert_eq!(report.schema_properties.len(), 59); // + config-only normalize_content_types, + tool_search enum, + native Messages search selection
    assert!(
        report
            .schema_properties
            .contains(&"normalize_content_types".to_string())
    );
    assert!(gate::SCHEMA_ONLY_ALLOWED.contains(&"normalize_content_types"));
    assert!(
        !report
            .required_fields
            .contains(&"normalize_content_types".to_string())
    );
    assert!(
        report
            .schema_properties
            .contains(&"api_backend".to_string())
    );
    assert!(
        report
            .schema_properties
            .contains(&"temperature".to_string())
    );
    assert_eq!(report.struct_fields.len(), 30); // + tool_search, + native Messages search selection
    assert!(
        report
            .struct_fields
            .contains(&"tool_search_variants".to_string())
    );
    assert!(
        report
            .schema_properties
            .contains(&"tool_search_variants".to_string())
    );
    assert!(!gate::SCHEMA_ONLY_ALLOWED.contains(&"tool_search_variants"));
    assert!(
        !report
            .required_fields
            .contains(&"tool_search_variants".to_string())
    );
    assert!(report.struct_fields.contains(&"auth_scheme".to_string()));
    assert!(
        report
            .schema_properties
            .contains(&"auth_scheme".to_string())
    );
    assert!(!gate::SCHEMA_ONLY_ALLOWED.contains(&"auth_scheme"));
    assert!(!report.required_fields.contains(&"auth_scheme".to_string()));
    assert!(report.struct_fields.contains(&"tool_search".to_string()));
    assert!(
        report
            .schema_properties
            .contains(&"tool_search".to_string())
    );
    assert!(
        !report.required_fields.contains(&"tool_search".to_string()),
        "absent tool_search stays off; it is not curation-required"
    );
    assert_eq!(report.struct_fields.first().map(String::as_str), Some("id"));
    assert_eq!(
        report.struct_fields.last().map(String::as_str),
        Some("extra_headers")
    );
}

#[test]
fn selftest_fake_property_added_fails() {
    let (schema, lib, baked) = real_inputs();
    // Mutated TEMP schema (written to a temp dir, committed file untouched):
    // a fake property is added to ConfigModelOverride.
    let mut value: serde_json::Value = serde_json::from_str(&schema).expect("parse schema");
    value["definitions"]["ConfigModelOverride"]["properties"]["sneaky_new_param"] =
        serde_json::json!({ "type": ["string", "null"] });
    let dir = std::env::temp_dir().join(format!("zc130-selftest-fake-prop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("config.schema.json");
    std::fs::write(&path, serde_json::to_string(&value).expect("serialize"))
        .expect("write temp schema");
    let mutated = std::fs::read_to_string(&path).expect("read temp schema");
    let report = gate::run_gate(&mutated, &lib, &baked);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        report.errors.len(),
        1,
        "expected exactly one drift error for the fake property, got: {:?}",
        report.errors
    );
    assert!(
        report.errors[0].contains("sneaky_new_param"),
        "{}",
        report.errors[0]
    );
    assert!(
        report.errors[0].contains("no DefaultModelEntry field"),
        "{}",
        report.errors[0]
    );
}

#[test]
fn selftest_required_property_removed_fails() {
    let (schema, lib, baked) = real_inputs();
    // Mutated temp schema (in-memory): a required curation property
    // (`reasoning_efforts`) is removed from ConfigModelOverride.
    let mut value: serde_json::Value = serde_json::from_str(&schema).expect("parse schema");
    value["definitions"]["ConfigModelOverride"]["properties"]
        .as_object_mut()
        .expect("properties object")
        .remove("reasoning_efforts");
    let mutated = serde_json::to_string(&value).expect("serialize");
    let report = gate::run_gate(&mutated, &lib, &baked);
    // Both directions report the same drift: the struct field lost its schema
    // definition (A), and the baked row key lost its schema definition (C).
    assert_eq!(
        report.errors.len(),
        2,
        "expected the drift in both directions, got: {:?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .all(|e| e.contains("reasoning_efforts")),
        "{:?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("no definition in config.schema.json")),
        "{:?}",
        report.errors
    );
}

#[test]
fn selftest_new_struct_field_without_schema_def_fails() {
    let (schema, lib, baked) = real_inputs();
    // New struct field with no schema definition (the headline drift case).
    let mutated = lib.replacen(
        "    pub model: String,\n",
        "    pub model: String,\n    pub sneaky_field: Option<String>,\n",
        1,
    );
    assert_ne!(mutated, lib, "lib.rs mutation anchor not found");
    let report = gate::run_gate(&schema, &mutated, &baked);
    assert_eq!(
        report.errors.len(),
        1,
        "expected exactly one drift error for the new struct field, got: {:?}",
        report.errors
    );
    assert!(
        report.errors[0].contains("sneaky_field"),
        "{}",
        report.errors[0]
    );
    assert!(
        report.errors[0].contains("no definition in config.schema.json"),
        "{}",
        report.errors[0]
    );
}

#[test]
fn selftest_baked_row_key_drift_fails() {
    let (schema, lib, baked) = real_inputs();
    // A row key that is neither struct-modeled nor schema-defined.
    let mut value: serde_json::Value = serde_json::from_str(&baked).expect("parse baked");
    value["models"][0]["bogus_cap"] = serde_json::json!(123);
    let mutated = serde_json::to_string(&value).expect("serialize");
    let report = gate::run_gate(&schema, &lib, &mutated);
    assert!(
        !report.errors.is_empty(),
        "expected drift errors for the bogus row key"
    );
    assert!(
        report.errors.iter().all(|e| e.contains("bogus_cap")),
        "{:?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("not modeled by DefaultModelEntry")),
        "{:?}",
        report.errors
    );
}

#[test]
fn selftest_config_only_policy_fields_stay_out_of_bake() {
    let (schema, lib, baked) = real_inputs();
    let fields = ["max_request_bytes", "reasoning_summary", "notice"];
    let mut schema: serde_json::Value = serde_json::from_str(&schema).expect("parse schema");
    for field in fields {
        schema["definitions"]["ConfigModelOverride"]["properties"][field] =
            serde_json::json!({ "type": "null" });
    }
    let schema = serde_json::to_string(&schema).expect("serialize schema");
    let report = gate::run_gate(&schema, &lib, &baked);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    for field in fields {
        let mut value: serde_json::Value = serde_json::from_str(&baked).expect("parse baked");
        value["models"][0][field] = serde_json::Value::Null;
        let report = gate::run_gate(
            &schema,
            &lib,
            &serde_json::to_string(&value).expect("serialize"),
        );
        assert_eq!(
            report.errors,
            vec![format!(
                "param-gate: default_models.json row key '{field}' is not modeled by DefaultModelEntry — serde would silently drop it from the baked catalog"
            )],
        );
    }
}

#[test]
fn selftest_struct_field_parser_sanity() {
    let (_schema, lib, _baked) = real_inputs();
    let fields = gate::parse_struct_fields(&lib).expect("parse DefaultModelEntry fields");
    assert_eq!(fields.len(), 30); // + tool_search, + native Messages search selection
    assert_eq!(fields[0], "id");
    assert_eq!(fields[1], "model");
    assert_eq!(fields.last().map(String::as_str), Some("extra_headers"));
    assert_eq!(gate::STRUCT_NAME, "DefaultModelEntry");
    // A file without the struct must fail loudly (never silently pass).
    let missing = gate::parse_struct_fields("pub struct Other { pub a: u8 }");
    assert!(missing.is_err());
}

fn catalog_errors(baked: &str, overlay: &str) -> Vec<String> {
    let (schema, lib, _) = real_inputs();
    let mut report = gate::run_gate(&schema, &lib, baked);
    report.check_catalog(baked, overlay, include_str!("../catalog_generated.json"));
    report.errors
}

#[test]
fn curated_and_baked_policies_are_checked_at_build_time() {
    use serde_json::{Value, json};

    let baked = crate::DEFAULT_MODELS_JSON;
    let overlay = include_str!("../catalog_overlay.json");
    assert_eq!(catalog_errors(baked, overlay), Vec::<String>::new());

    let id = "claude-opus-5.5";
    for (field, value) in [
        ("anthropic_betas", json!(["unknown"])),
        (
            "anthropic_betas",
            json!(["effort-2025-11-24", "effort-2025-11-24"]),
        ),
        ("input_modalities", json!(["pdf"])),
        ("input_modalities", json!(["text", "text"])),
        ("responses_framing", json!("lite")),
        (
            "context_management",
            json!({"clear_thinking_20251015": true}),
        ),
        ("tool_search", json!("client")),
        ("max_output_tokens", json!(1)),
    ] {
        let mut bad: Value = serde_json::from_str(overlay).unwrap();
        bad["models"][id]["wire_capabilities"][field] = value;
        let errors = catalog_errors(baked, &bad.to_string());
        assert!(
            errors
                .iter()
                .any(|e| e.contains("catalog_overlay.json") && e.contains(id) && e.contains(field)),
            "{field} missing from {errors:?}"
        );
    }
    for (field, value) in [
        ("model_family", json!("unknown")),
        ("max_completion_tokens", json!(0)),
        ("max_completion_tokens", json!(127999)),
        ("context_window", json!(0)),
        (
            "extra_headers",
            json!({"Anthropic-Beta": "effort-2025-11-24"}),
        ),
        ("extra_headers", json!({"Authorization": "reserved"})),
        ("model", json!("different-wire-slug")),
    ] {
        let mut bad: Value = serde_json::from_str(baked).unwrap();
        bad["models"][0][field] = value;
        let errors = catalog_errors(&bad.to_string(), overlay);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("default_models.json") && e.contains(id) && e.contains(field)),
            "{field} missing from {errors:?}"
        );
    }
}

#[test]
fn catalog_gate_distinguishes_unbaked_curation_and_duplicate_ids() {
    use serde_json::Value;

    let baked = crate::DEFAULT_MODELS_JSON;
    let overlay = include_str!("../catalog_overlay.json");
    let mut additional: Value = serde_json::from_str(overlay).unwrap();
    additional["models"]["between-build"] = additional["models"]["claude-opus-5.5"].clone();
    assert_eq!(
        catalog_errors(baked, &additional.to_string()),
        Vec::<String>::new()
    );
    additional["models"]["between-build"]["wire_capabilities"] = Value::Null;
    let errors = catalog_errors(baked, &additional.to_string());
    assert!(
        errors
            .iter()
            .any(|e| e.contains("between-build.wire_capabilities"))
    );

    let duplicate = overlay.replacen(
        r#""claude-opus-5.5": {"#,
        r#""claude-opus-5.5": {}, "claude-opus-5.5": {"#,
        1,
    );
    assert!(
        catalog_errors(baked, &duplicate)
            .iter()
            .any(|e| e.contains("duplicate models id claude-opus-5.5"))
    );
    let mut duplicate: Value = serde_json::from_str(baked).unwrap();
    let first = duplicate["models"][0].clone();
    duplicate["models"].as_array_mut().unwrap().push(first);
    assert!(
        catalog_errors(&duplicate.to_string(), overlay)
            .iter()
            .any(|e| e.contains("claude-opus-5.5.id is duplicated"))
    );
}
