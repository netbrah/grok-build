# Native-history selector cutover

The directive: "Port the session-aware selector now, but keep production pinned to Inactive until the cutover." The decision was made 2026-12-01 and is applied in netbrah/grok-build#36.

Until the cutover, `select_native_history` resolves Inactive on every production row. The per-row predicate (`row_native_history_eligible`) answers only inside a test that opts in with `ROW_SELECTOR_OPT_IN`.

## Flip back to production at cutover

At the cutover, remove the `ROW_SELECTOR_OPT_IN` wrapper and the directive comment from each test below, and restore the original name where one is given. The bodies and assertions were left unchanged, so after the flip each test asserts production Selected again.

| Test | Original name |
|---|---|
| `session::acp_session::native_history_policy_tests::native_history_u9_u10_all_send_stays_inactive` | |
| `session::acp_session::native_history_policy_tests::primary_rows_send_without_native_history_refusal` | |
| `session::acp_session::native_history_policy_tests::native_history_opted_in_selected_requires_valid_plan` | `native_history_production_selected_requires_valid_plan` |
| `session::acp_session::native_history_policy_tests::kp_port_b_n3_empty_candidates_with_nonempty_bridge_stays_inactive` | |
| `session::acp_session::native_history_policy_tests::kp_port_b_n3_nonempty_candidates_with_empty_bridge_selects` | |
| `session::acp_session::native_history_policy_tests::kp_port_b_n3_bridge_only_strip_edge_is_inactive_after_the_strip` | |
| `session::acp_session::native_messages_replay_tests::messages_opted_in_native_selection_requires_valid_replay_plan` | `messages_production_native_selection_requires_valid_replay_plan` |
| `session::acp_session::native_messages_replay_tests::native_history_selector_is_per_row` | |
| `session::acp_session::native_messages_replay_tests::native_history_row_selector_negative_controls` | |
| `session::acp_session::native_messages_replay_tests::h6_u6_row_selector_selects_from_declared_tools` | |
| `session::acp_session::sampler_turn::tests::native_history_bridge_r11_uses_neutral_group_projection` | |
| `session::acp_session::side_call::tests::kp_port_b_s1_side_calls_stay_inactive_over_discovery_history` | |
| `session::acp_session::native_history_policy_tests::native_history_ordered_checkpoint_emits_each_block_once` | |
| `session::acp_session::native_history_policy_tests::native_history_actual_outgoing_bytes_require_plan` | |
| `session::acp_session::native_history_policy_tests::native_history_pending_input_and_compaction_respect_lifecycle` | |
| `session::acp_session::native_history_policy_tests::native_history_paused_a_binding_and_fresh_b_policy` | |
| `session::acp_session::native_history_policy_tests::messages_admitted_first_turn_sends_search_declaration` | |
| `session::acp_session::native_history_policy_tests::messages_discovery_history_sends_without_stale_history` | |
| `session::acp_session::native_history_policy_tests::local_tool_search_guard_refuses_orphan_before_send` | |
| `session::acp_session::native_history_policy_tests::selected_row_uses_tools_for_checkpoint_switch_and_undeclared_handoff` | |
| `session::acp_session::native_history_policy_tests::stale_history_race_rebuilds_from_actor_memory` | |
| `session::acp_session::native_history_policy_tests::responses_admitted_first_turn_declares_deferred_mcp` | |
| `session::acp_session::native_messages_replay_tests::messages_pending_holds_harness_user_content`, u6 arm `L15m-inactive-guard-system-head` (`u6b_l15m_inactive_guard`, assertion `H6_L15M_PRODUCTION_SELECTOR_ON`) | |

These go together at the cutover:

- `select_native_history`: drop the pin. Condition (øp, 2026-12-07 20:09 ET), verbatim: "Do not drop the production selector pin until a fix lands and a 300-tool Selected session completes live."
- `current_row_native_history`: drop the early return.
- `side_call.rs` (`prepare_side_call`): move from `select_native_history(..., false)` onto `vote_native_history(..., &[] as &[ToolSpec], |spec| spec.name.as_str()).settle(&[])` so no non-test caller outside `switch_projection.rs` invokes `select_native_history` directly.
- `turn.rs`: decide whether the local tool-search guard stays Selected-only.

## Citation note (`Selected -> Inactive` flips)

- `kp_port_b_n3_bridge_only_strip_edge_is_inactive_after_the_strip` (`Selected -> Inactive` flip): apex-harness ruling 1 (`swarm/native-playback/HANDOFF-apex-harness.md:9-32@6bdc87b`, `:19`, `:23`, `:28`), as amended by ruling 4 (`swarm/native-playback/HANDOFF-apex-harness.md:81-90@6bdc87b`, `:87`).
- `S1_ROW_DEMOTES_CLIENT_DISCOVERY` (`Selected -> Inactive` flip): apex-harness ruling 4 (`swarm/native-playback/HANDOFF-apex-harness.md:81-90@6bdc87b`, `:87`).
