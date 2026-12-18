# mcp-guest

Async Rust client for Model Context Protocol servers, with tool discovery,
invocation, and result handling over stdio or HTTP. Uses Tokio; the protocol
types come from [`mcp-wire`](https://crates.io/crates/mcp-wire).

## Installation

Requires Rust 1.99 or newer.

```toml
[dependencies]
mcp-guest = "0.34"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

The default `stdio` feature connects to local server processes. Enable `http`
for remote servers, or use `default-features = false, features = ["http"]` for
HTTP-only clients.

HTTPS needs a rustls crypto provider, and the crate forces none: enable
`tls-aws-lc` or `tls-ring` (each implies `http`), or rely on a provider your
application already compiles into rama and installs as rustls' process
default. Applications that standardised on one provider build only that one.

From the workspace root, `just qa-tls ring` and `just qa-tls aws-lc` validate
the two backends independently, including a dependency-graph guard against
compiling both providers. AWS-LC validation requires CMake; the default
application QA path does not.

Servers behind OAuth need the `oauth` feature (implies `http`). It speaks the
MCP authorization flow (discovery, client registration, PKCE, a loopback
redirect, refresh) and hands tokens to the transport through
`HttpBuilder::authorizer`. Opening the browser and keeping the tokens are
yours.

```toml
mcp-guest = { version = "0.34", default-features = false, features = ["tls-aws-lc"] }
```

```rust,no_run
# #[cfg(feature = "stdio")]
# async fn example() -> Result<(), mcp_guest::GuestError> {
let session = mcp_guest::stdio("my-mcp-server", &[]).connect().await?;
for tool in session.list_tools().await? {
    println!("{}", tool.name);
}
session.disconnect().await?;
# Ok(())
# }
```

## Sessions

With the `http` feature enabled, connect to a remote MCP server:

```rust,no_run
# #[cfg(feature = "http")]
# async fn example() -> Result<(), mcp_guest::GuestError> {
let session = mcp_guest::http("https://example.test/mcp")
    .connect()
    .await?;
session.disconnect().await?;
# Ok(())
# }
```

An `McpSession` owns its runtime task and transport. Calling `disconnect()` is
idempotent: it first requests graceful shutdown, then force-closes the transport
and aborts the runtime if either exceeds its deadline. Stdio transports kill and
reap child processes during forced shutdown, so a configuration refresh cannot
leave superseded MCP server generations running.

Use `.shutdown_timeout(duration)` on the stdio connection builder to bound transport
shutdown for a server with a known termination budget.

### Protocol

`connect()` asks the server for `server/discover` first. A server that answers
with MCP 2026-07-28 is used statelessly: no `initialize`, no session id, every
request carries its own `_meta`. Any other server gets the stateful protocol,
`initialize` (2025-11-25), as before. `session.is_stateless()` tells which; the
calls are the same.

- The probe takes at most a quarter of the request timeout, 3 s at most; the
  rest is left to `initialize`. `.sessions_only()` skips it, for a server whose
  features need a session.
- A `tools/call`, `prompts/get` or `resources/read` result asking for input is
  answered through the `ClientHandler` and the request retried, at most 64
  times: `create_elicitation`, `create_message`, `list_roots`, and
  `on_custom_request` for an extension's request, which the client must have
  declared in `extensions` or `experimental` under the method or a prefix of it
  ending at a `/`. A stateless server's own requests are refused.
- A URL elicitation's `elicitation_id` is `None` on a stateless connection,
  which has no such id; a stateful one must send it.
- List changes and resource updates come from a `subscriptions/listen` stream,
  reopened when it ends; `.enable_sse_stream(false)` leaves it closed.
  `subscribe_resource` returns once the server acknowledged the URI and fails
  when it does not, or when there is no stream.
- A list is cached while that stream reports its changes, for the `ttlMs` the
  server gave it. Without a valid cache a view read by `read_ui_resource` gets no
  listing metadata.
- A connection serves one principal: the authorizer refreshes that principal's
  token, and switching account means connecting again.
- `set_logging_level` needs no request of its own. Over HTTP a client
  notification has nowhere to go: `notify` returns `MethodNotSupported`.
- Over HTTP, a tool argument its schema marks `x-mcp-header` is mirrored into
  `Mcp-Param-*` from a cached listing, or from a fresh one after the call was
  refused for that header: HTTP 400, its own id, -32020. A tool whose
  annotations conflict is left out of `tools/list`.
- A server over its request limit answers an error that `is_retryable()`, with
  its `Retry-After` in `retry_after()`.
- The tasks extension is not declared on a stateless connection: use
  `.sessions_only()` for a server whose tools need tasks.
- `.request_meta(|method| ..)` adds `_meta` entries to every request on either
  protocol, discovery and `initialize` included. It is asked once per call or
  list, whatever the pages or input rounds that takes. A request's own `_meta`
  wins over its entries, the client's keys over both. A cached list is kept per
  answer, and the listen stream reopens when the answer for
  `subscriptions/listen` changes, which is checked at each request.

### Telemetry

Requests emit `mcp.guest.request` spans through the application's existing
`tracing` subscriber. They include the RPC method and completion status, never
parameters, response bodies, or error text. Request context follows queued
transport sends; no subscriber or OTLP exporter is installed by this library.
Cross-process trace-context propagation is not provided by these local spans.


## MCP Apps (`ui://`)

`mcp-host` 0.6 MCP Apps views use `ui://` resource URIs and the MIME type
`text/html;profile=mcp-app`. `ToolInfo::ui()` parses tool `_meta.ui` links and
model/app visibility. `list_ui_resources()`, `read_ui_resource(uri)`, and
`read_tool_ui(&tool)` discover and read views through the same MCP session.
Tool-linked views do not have to appear in `resources/list`.

```rust,no_run
# #[cfg(feature = "stdio")]
# async fn example() -> Result<(), mcp_guest::GuestError> {
let session = mcp_guest::stdio("my-mcp-server", &[]).connect().await?;
// Cache listing metadata for views that omit contents-level `_meta.ui`.
session.list_ui_resources().await?;
for tool in session.list_tools().await? {
    if let Some(view) = session.read_tool_ui(&tool).await? {
        let html = view.html()?; // Text or base64-encoded UTF-8 HTML.
        // Pass html and view.ui to your sandboxed renderer.
        // Original contents-level metadata remains in view.contents.
        let _ = html;
    }
}
session.disconnect().await?;
# Ok(())
# }
```

Content-level `_meta.ui` replaces cached listing metadata, rather than merging
permissions. CSP origins are validated; missing policy means no allowed
external origins or browser permissions. Malformed metadata is an error.

The client does **not** render HTML, implement the iframe bridge, or grant
permissions. Only applications that provide a sandboxed MCP Apps renderer
should call `.enable_mcp_apps()` on either connection builder (or
`ClientCapabilities::with_mcp_apps()`). This advertises
`capabilities.extensions["io.modelcontextprotocol/ui"].mimeTypes` during
initialization. Apps support is off by default; raw server declarations alone
never enable it. Once enabled, hosts may expose app-only tools: embedding
applications must use `ToolUi::is_visible_to(UiVisibility::Model)` when building
the model's tool catalog.

## Error classification

`GuestError` exposes `is_retryable()`, `is_timeout()`, and `retry_after()` as
inherent methods.

## License

BSD-3-Clause.
