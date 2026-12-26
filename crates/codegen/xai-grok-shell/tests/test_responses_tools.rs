//! Capture the authenticated ACP session's actual loopback POST, including
//! the header policy. A custom catalog cannot enroll an endpoint in Lite.

mod acp_harness;

use acp_harness::{
    AutoApproveClient, connect_and_auth_live, load_headless_config, new_session, prompt_turn,
    run_agent_test_with_models,
};
use xai_grok_test_support::MockModelEntry;

#[test]
fn codex_on_a_custom_origin_sends_standard_json_and_no_private_headers() {
    let model =
        MockModelEntry::with_agent_type("test-model", "codex").with_api_backend("responses");
    run_agent_test_with_models(vec![model], |cwd, server| async move {
        // Route the bundled fallback rows and the test row to the same mock,
        // using only the test harness's isolated home and synthetic key.
        let home = std::path::PathBuf::from(std::env::var_os("GROK_HOME").unwrap());
        std::fs::write(
            home.join("config.toml"),
            format!(
                r#"[endpoints]
models_base_url = "{}"
default_env_key = "XAI_API_KEY"
default_api_backend = "responses"
[agent]
name = "codex"
[model.test-model]
env_key = "XAI_API_KEY"
agent_type = "codex"
model_family = "codex"
api_backend = "responses"
"#,
                server.url()
            ),
        )
        .expect("write loopback config");
        let (conn, _) =
            connect_and_auth_live(AutoApproveClient, "test-client", load_headless_config()).await;
        let session = new_session(&conn, &cwd).await;
        let message = "Inspect the current edit tools. Do not edit files.";
        prompt_turn(&conn, &session, message).await;
        let post = server
            .requests()
            .into_iter()
            .find(|request| {
                request.path == "/v1/responses"
                    && request.body.as_ref().is_some_and(|body| {
                        body["model"] == "test-model"
                            && body["input"].to_string().contains(message)
                            && body["tools"]
                                .as_array()
                                .is_some_and(|tools| {
                                    tools.iter().any(|tool| tool["name"] != "session_title")
                                })
                    })
            })
            .expect("the foreground turn must reach Responses");
        for header in [
            "x-openai-internal-codex-responses-lite",
            "x-openai-subagent",
            "x-codex-parent-thread-id",
            "x-codex-turn-metadata",
            "x-codex-window-id",
        ] {
            assert_eq!(post.header(header), None, "{header}");
        }
        let body = post.body.unwrap();
        assert_ne!(body["prompt_cache_retention"], "24h");
        assert_ne!(body["prompt_cache_options"]["retention"], "24h");
        assert!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "additional_tools")
        );
        let tools = body["tools"].as_array().unwrap();
        let patch = tools
            .iter()
            .find(|tool| tool["name"] == "apply_patch")
            .unwrap_or_else(|| {
                let names: Vec<_> = tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect();
                panic!("missing apply_patch from Codex tools {names:?}");
            });
        assert_eq!(patch["type"], "function");
        assert_eq!(
            patch["parameters"]["required"],
            serde_json::json!(["patch"])
        );
        assert_eq!(patch["parameters"]["properties"]["patch"]["type"], "string");
        assert!(
            tools
                .iter()
                .all(|tool| tool["name"] != "search_replace" && tool["name"] != "hashline_edit")
        );
    });
}
