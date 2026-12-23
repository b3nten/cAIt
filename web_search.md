# `genai` serializes cait’s `web_search` as a provider-native tool

**Status:** Open. Confirmed by source inspection in `genai` 0.7.7 (Cargo.lock); no live request was captured.

## Symptom and impact

In a Codex session, the model saw the DeepSeek-backed `functions.web_fetch` and provider-side `web.run`, but not cait’s `functions.web_search`. The serialization bug explains the missing function. Whether it also caused `web.run` to appear is unverified.

If the provider executes a native search, the query may go to a different service without passing through cait’s local approval flow. No unapproved search was confirmed.

## Cause

1. `crates/cait-tools/src/web/mod.rs:37–41,153–158` registers `web_search` when a DeepSeek key source is configured. Its schema requires `query` and accepts optional `count`.
2. `crates/cait-core/src/model/genai.rs:456–463` converts the tool to `ToolName::Custom("web_search")` with its description and schema.
3. In `genai` 0.7.7, `src/adapter/adapters/openai_resp/adapter_impl.rs:720–757` converts both `ToolName::WebSearch` and `ToolName::Custom("web_search")` to the same string. It then matches on that string, emitting `{"type":"web_search"}` instead of a `function` named `web_search`. The function description and parameters are dropped.

## Reproduction and regression test

Extend the mock Responses endpoint test in `crates/cait-core/src/model/genai.rs` (`codex_sends_headers_and_responses_payload_to_the_backend`). Send a custom `web_search` spec and inspect the recorded request’s `tools` array. No live credentials or searches are needed.

- **Expected:** A `function` named `web_search` retaining its description, required `query`, and optional `count`.
- **Current adapter behavior:** A native `web_search` entry without the function schema.
- **Control:** In a separate adapter test, verify that an explicit `ToolName::WebSearch` still produces a native tool.

## Fix options

- **Upstream:** Match on the `ToolName` enum before converting it to a string. Preserve custom names as functions.
- **Local workaround:** Rename the custom tool to `search_web` consistently across registration, argument parsing, approval and review, UI, tests, and documentation. Verify that calls still reach cait’s approval flow and DeepSeek executor.