# First-party hosted profile: gpt-6.1-terra

Hosted variant of the first-party profile. The row sets `tool_search = "server"` on `gpt-6.1-terra` so Responses emits the bare `{"type":"tool_search"}` declaration when at least one tool is deferred.

`deferred_tools` is the builtin `list_dir`. MCP tools are not deferred on the Responses wire in this build, so this profile proves hosted-search mechanics on a builtin. It is not the MCP path named H5.

`remote_compaction_v2` is on, `model_family` is `codex`, and `max_completion_tokens` is 20000. A headless `/compact` then uses the production Codex remote builder: `POST /responses` with header `x-codex-beta-features: remote_compaction_v2`.

Paths are `${...}` placeholders expanded at init. Binary version and sha are pinned to the release build used for the re-run. Evidence stays outside git. Proxy arms are not this profile.

The first-prompt session title is a provider POST and this profile cannot turn it off. `features.turn_summary` stays false, which also keeps the later title refresh off.
