# Adding an MCP tool

`jiraiya-mcp` exposes operations to MCP clients through `rmcp` tool routers; the
architecture is recorded in [ADR-0021](../adrs/adr-0021.md). This recipe adds a
tool end to end, using `jira_watcher_list` in
[`src/mcp/jira_tools.rs`](../../src/mcp/jira_tools.rs) as the example. The rules
behind it are [STYLE-0026](../STYLE_GUIDE.md#style-0026-mcp-tool-and-resource-authoring-conventions)
(wiring) and
[STYLE-0029](../STYLE_GUIDE.md#style-0029-mcp-tool--parameter-description-checklist)
(descriptions).

## Files you'll touch

| File                                                                                  | Edit                                                                   |
|---------------------------------------------------------------------------------------|------------------------------------------------------------------------|
| [`src/atlassian/`](../../src/atlassian)                                               | The API call, if the client does not have it yet                       |
| `src/mcp/<area>_tools.rs`                                                             | Parameter struct, helper and tool handler                              |
| [`src/mcp/server.rs`](../../src/mcp/server.rs)                                        | Add the tool to the registration tests; wire a new router, if any      |
| `src/cli/atlassian/`                                                                  | Name the tool in the matching command's help                           |
| [`tests/mcp_integration_test.rs`](../../tests/mcp_integration_test.rs)                | Exercise the tool through the protocol                                 |
| [`docs/mcp.md`](../mcp.md)                                                            | Add the tool to the catalogue and update its count                     |
| `changelog.d/`                                                                        | A [fragment](../../changelog.d/README.md)                              |

## Walkthrough

### 1. API call

Tools and commands share one implementation. Put the request in the client or
API layer under `src/atlassian/`, with `wiremock` tests
([STYLE-0024](../STYLE_GUIDE.md#style-0024-wiremock-tests-for-atlassian-client-methods)),
and call the same function from the CLI command and the tool. Do not
reimplement a command's logic in the tool.

### 2. Parameter struct

```rust
/// Parameters for the `jira_watcher_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WatcherListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}
```

Each field's doc comment becomes its description in the JSON schema, which is all
an assistant knows about it. Optional fields are `Option<T>` with
`#[serde(default)]`; say what happens when they are omitted.

The server refuses an argument the schema does not declare, so a misspelled
`dry_run` fails rather than being ignored, and it sets `additionalProperties:
false` on the schema itself: the struct needs no `deny_unknown_fields`. A struct
used as a field's type, or as the items of a list, is not covered by that check;
give it `#[serde(deny_unknown_fields)]`.

### 3. Helper

Keep the work in a function that takes a client and returns the text of the
result, so that a test can point it at a mock server:

```rust
pub(crate) async fn watcher_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let watchers = client.get_watchers(key).await?;
    serde_norway::to_string(&watchers).context("Failed to serialize watchers as YAML")
}
```

### 4. Handler

Add the method to the module's `#[tool_router]` block:

```rust
/// Tool: list watchers on an issue.
#[tool(
    description = "List watchers on a JIRA issue. Returns YAML with watch_count and an \
                   array of watcher accounts. Mirrors `jiraiya jira watcher list`.",
    annotations(
        title = "List Jira watchers",
        read_only_hint = true,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    )
)]
pub async fn jira_watcher_list(
    &self,
    Parameters(params): Parameters<WatcherListParams>,
) -> Result<CallToolResult, McpError> {
    let yaml = (async {
        let (client, _) = create_client()?;
        watcher_list_yaml(&client, &params.key).await
    })
    .await
    .map_err(tool_error)?;
    Ok(CallToolResult::success(vec![Content::text(yaml)]))
}
```

- Name the tool for its domain and action. Names start with `jira_`,
  `confluence_`, `atlassian_` or `log_`; a test rejects others.
- Set all five `annotations`, by the rules in
  [Annotations](../mcp.md#annotations). `every_tool_is_annotated` fails a tool
  without them, and a delete, `confirm` or local-file tool that is not
  `destructive_hint = true`.
- Return errors through [`tool_error`](../../src/mcp/error.rs), which keeps the
  whole error chain. `JiraiyaServer::call_tool` sends every error a tool
  returns to the client as a tool error result (`isError: true`), as the MCP
  specification asks of a tool execution error.
- Build the client inside the call, so that a change of credentials applies
  without a restart.
- Wrap blocking work in `tokio::task::spawn_blocking`.

In the CLI command's doc comment, add the reverse reference,
`(mirrors the `jira_watcher_list` MCP tool)`. That changes `--help`, so follow the
[update-snapshots](../../.claude/skills/update-snapshots/SKILL.md) steps.

### 5. Tools that change things

- **Delete, remove or revoke:** take `confirm: bool` and refuse unless it is
  true, *before* creating the client, so that the refusal needs no credentials
  ([ADR-0027](../adrs/adr-0027.md)).
- **Create or write:** consider a `dry_run` parameter that returns the request
  with [`dry_run_request_yaml`](../../src/mcp/dry_run.rs). A dry run should fail
  wherever the real call would fail before writing.
- Never prompt, open an editor or print to standard output: the protocol uses
  it.

### 6. Large input and output

- A text body parameter gets a `_path` sibling, resolved with
  [`content_input`](../../src/mcp/content_input.rs).
- A tool that returns a document gets a `*_to_file` sibling that takes
  `output_file` ([`output_file`](../../src/mcp/output_file.rs)), as
  `jira_read_to_file` does for `jira_read`. The read tool itself writes
  nothing, so it stays read-only.
- Every result is built by [`truncate`](../../src/mcp/truncate.rs), and the
  handler returns `Result<CallToolResult, McpError>`; a test fails otherwise.
  `build_truncated_result` caps a result at `mcp.max_response_bytes` and says
  that it did. It is for reads. `whole_document_result` is only for a document
  the caller may write back.
- A tool not annotated `readOnlyHint: true` must keep the record of what it
  wrote (a new ID, a task ID, `status: ok`) whole under the cap; a test fails
  otherwise. Use `write_result` for a short answer, `warned_write_result` when
  a `warnings` list opens it, `opening_record_result` when it goes on to echo
  content, or `build_record_result` for any other record, and add the tool to
  the [response size cap table](../mcp.md#response-size-cap) unless its whole
  answer is kept. A wrapper around these in another module is listed in the
  test's `RECORD_WRAPPERS`. Bound what the record quotes with
  `shorten_reason`. Only a tool that writes local files and nothing to the site
  belongs in its `LOCAL_FILE_TOOLS`.

### 7. A new router

A tool added to an existing module needs no wiring. For a new module, declare it
in [`src/mcp.rs`](../../src/mcp.rs), define its router as
`#[tool_router(router = area_tool_router, vis = "pub")]` and add
`Self::area_tool_router()` to the sum in `JiraiyaServer::new`
([`server.rs`](../../src/mcp/server.rs)). Without `vis = "pub"` the generated
function is private. The macro generates it without a doc comment, hence the
`#[allow(missing_docs)]` above each router block.

## Exposing a resource

Content that a client reads by URI, with no parameters beyond the URI, can be a
resource instead. In [`src/mcp/resources.rs`](../../src/mcp/resources.rs), add a
`ResourceUri` variant and its arm in `ResourceUri::parse`, handle it in
`read_resource`, and add a template to `resource_templates` (the integration test
counts them). An embedded reference document is instead an entry in `REGISTRY` in
[`src/resources.rs`](../../src/resources.rs), which serves both
`jiraiya resources show` and `jiraiya://`; a `specs/` entry is also listed by
`resources/list`, which holds concrete resources only, never a template.
Return a failed read through `read_error`, which keeps the error chain and
reserves `resource_not_found` for something that does not exist.

## Testing

- Unit-test the helper against a `wiremock::MockServer`, asserting the request
  that is sent, for success and for an API error. No test needs real
  credentials.
- Add the tool name to the router tests in `server.rs`.
- In `tests/mcp_integration_test.rs`, call the tool through an in-memory
  transport. The test `all_tools_advertise_descriptions_and_param_schemas` fails
  for a tool or parameter without a description.

```bash
cargo test --all-features
```
