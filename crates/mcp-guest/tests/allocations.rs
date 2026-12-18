//! Isolated allocation regressions. Count only the measured test thread, not
//! test harness activity or setup, and bound bytes rather than allocator-specific
//! allocation counts.
#![recursion_limit = "256"]
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use mcp_guest::protocol::{CreateElicitationResult, TaskOrResult, ToolInfo};
use serde_json::json;

struct CountingAllocator;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record(bytes: usize) {
    let _ = ALLOCATED.try_with(|counter| {
        if let Some(total) = counter.get() {
            counter.set(Some(total.saturating_add(bytes)));
        }
    });
}

// SAFETY: All memory operations are delegated unchanged to the system allocator.
// Thread-local accounting does not allocate or access the allocated memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measured<T>(f: impl FnOnce() -> T) -> (T, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ALLOCATED.with(|counter| counter.set(None));
        }
    }
    ALLOCATED.with(|counter| counter.set(Some(0)));
    let reset = Reset;
    let result = f();
    let bytes = ALLOCATED.with(|counter| match counter.get() {
        Some(bytes) => bytes,
        None => unreachable!("measurement guard keeps accounting enabled"),
    });
    drop(reset);
    (result, bytes)
}

const PAYLOAD_BYTES: usize = 1024 * 1024;

#[test]
fn ui_parsing_does_not_copy_ignored_metadata() {
    let tool: ToolInfo = serde_json::from_value(json!({
        "name": "view",
        "inputSchema": {},
        "_meta": {"ui": {
            "resourceUri": "ui://test/view.html",
            "vendorPayload": "x".repeat(PAYLOAD_BYTES)
        }}
    }))
    .unwrap();
    let (ui, bytes) = measured(|| tool.ui().unwrap().unwrap());
    eprintln!("UI metadata parsing: {bytes} allocated bytes for {PAYLOAD_BYTES} ignored bytes");
    assert_eq!(ui.resource_uri.as_deref(), Some("ui://test/view.html"));
    assert!(
        bytes < PAYLOAD_BYTES / 2,
        "copied ignored payload: {bytes} bytes"
    );
    assert_eq!(
        tool.meta.as_ref().unwrap()["ui"]["vendorPayload"]
            .as_str()
            .unwrap()
            .len(),
        PAYLOAD_BYTES
    );
}

#[test]
fn untagged_response_parsing_does_not_clone_the_json_tree() {
    let value = json!({"action": "decline", "vendorPayload": "x".repeat(PAYLOAD_BYTES)});
    let (result, bytes) = measured(|| {
        serde_json::from_value::<TaskOrResult<CreateElicitationResult>>(value).unwrap()
    });
    eprintln!(
        "Untagged response parsing: {bytes} allocated bytes for {PAYLOAD_BYTES} ignored bytes"
    );
    assert!(result.as_result().is_some());
    assert!(
        bytes < PAYLOAD_BYTES / 2,
        "copied ignored payload: {bytes} bytes"
    );
}

#[cfg(feature = "http")]
mod catalog {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use mcp_guest::CallToolRequestParams;
    use mcp_guest::ClientCapabilities;
    use mcp_guest::ClientHandler;
    use mcp_guest::ClientHandlerResultFuture;
    use mcp_guest::ContentBlock;
    use mcp_guest::CreateElicitationRequest;
    use mcp_guest::CreateElicitationResponse;
    use mcp_guest::CreateElicitationResult;
    use mcp_guest::CreateMessageRequest;
    use mcp_guest::CreateMessageResponse;
    use mcp_guest::CreateMessageResult;
    use mcp_guest::ElicitationAction;
    use mcp_guest::GuestError;
    use mcp_guest::Icon;
    use mcp_guest::ListRootsResult;
    use mcp_guest::ReadResourceRequestParams;
    use mcp_guest::Role;
    use mcp_guest::Root;
    use mcp_guest::SamplingMessageContentBlock;
    use mcp_guest::TaskOrResult;
    use mcp_host::prelude::ExecutionContext;
    use mcp_host::prelude::Server;
    use mcp_host::prelude::ToolError;
    use mcp_host::prelude::ToolOutput;
    use mcp_host::protocol::types::CachePolicy;
    use mcp_host::protocol::types::CacheScope;
    use mcp_host::registry::resources::Resource;
    use mcp_host::registry::resources::ResourceReadFuture;
    use mcp_host::registry::steps::Answers;
    use mcp_host::registry::steps::Asks;
    use mcp_host::registry::steps::Step;
    use mcp_host::registry::steps::asking;
    use mcp_host::registry::steps::drive;
    use mcp_host::registry::steps::extension;
    use mcp_host::registry::tools::Tool;
    use mcp_host::registry::tools::ToolFuture;
    use mcp_host::transport::http::HttpTransport;
    use mcp_host::transport::http::HttpTransportConfig;
    use mcp_wire::protocol::types::InputRequest;
    use serde_json::Value;
    use serde_json::json;

    use super::PAYLOAD_BYTES;
    use super::measured;

    struct Described(&'static str, String);

    impl Tool for Described {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> Option<&str> {
            Some(&self.1)
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn execute<'a>(&'a self, _ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
            Box::pin(async { Ok(ToolOutput::text("ok")) })
        }
    }

    fn serve(server: Server) -> Result<String, Box<dyn std::error::Error>> {
        let config = HttpTransportConfig {
            bind_addr: "127.0.0.1:0".to_owned(),
            ..HttpTransportConfig::default()
        };
        let transport = HttpTransport::new(server, config);
        let health = transport.health_handle();
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().map(|runtime| runtime.block_on(transport.run()))
        });
        let bound = (0..500).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            health.snapshot().actual_bound_addr
        });
        Ok(format!(
            "http://{}/mcp",
            bound.ok_or("the server never bound")?
        ))
    }

    fn client() -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }

    #[test]
    fn a_cached_tool_call_does_not_copy_the_catalog() {
        let server = Server::builder("catalog", "1.0.0")
            .with_tools(true)
            .with_cache_policy(CachePolicy {
                ttl_ms: 60_000,
                cache_scope: CacheScope::Public,
            })
            .build();
        let tools = server.tool_registry();
        tools.register(Described("small", String::new())).unwrap();
        let huge = Described("huge", "x".repeat(PAYLOAD_BYTES));
        tools.register(huge).unwrap();
        let endpoint = serve(server).unwrap();
        let runtime = client().unwrap();
        let session = runtime
            .block_on(mcp_guest::http(&endpoint).connect())
            .unwrap();
        let cached = (0..200).any(|_| {
            runtime.block_on(async {
                session.list_tools().await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                session.tools().await.is_some_and(|tools| tools.len() == 2)
            })
        });
        assert!(cached, "the catalog was never cached");
        let (called, bytes) = measured(|| runtime.block_on(session.call_tool("small", None)));
        eprintln!("Cached tool call: {bytes} allocated bytes beside a {PAYLOAD_BYTES} byte tool");
        called.unwrap();
        assert!(
            bytes < PAYLOAD_BYTES / 2,
            "copied the catalog: {bytes} bytes"
        );
        runtime.block_on(session.disconnect()).unwrap();
    }

    #[test]
    fn a_stateless_request_owns_its_params_once() {
        let process = |server: Server| {
            let endpoint = serve(server).unwrap();
            let runtime = client().unwrap();
            let session = runtime
                .block_on(mcp_guest::http(&endpoint).connect())
                .unwrap();
            let stateless = session.is_stateless();
            let params = json!({"blob": "x".repeat(PAYLOAD_BYTES)});
            let (_, bytes) = measured(|| {
                runtime.block_on(session.request_value("vendor/process", Some(params)))
            });
            runtime.block_on(session.disconnect()).unwrap();
            (stateless, bytes)
        };
        let host = || Server::builder("process", "1.0.0");
        let (stateless, stateful) = (
            process(host().build()),
            process(host().with_sessions_only().build()),
        );
        eprintln!(
            "vendor/process: {} stateless, {} stateful bytes",
            stateless.1, stateful.1
        );
        assert_eq!((stateless.0, stateful.0), (true, false));
        assert!(
            stateless.1 < stateful.1 + PAYLOAD_BYTES / 2,
            "copied the params: {} stateless, {} stateful bytes",
            stateless.1,
            stateful.1
        );
    }

    #[test]
    fn a_stateless_payload_is_copied_once_for_the_retry() {
        let server = Server::builder("call", "1.0.0").with_tools(true).build();
        server
            .tool_registry()
            .register(Described("small", String::new()))
            .unwrap();
        let endpoint = serve(server).unwrap();
        let runtime = client().unwrap();
        let session = runtime
            .block_on(mcp_guest::http(&endpoint).connect())
            .unwrap();
        assert!(session.is_stateless());
        let blob = || json!({"blob": "x".repeat(PAYLOAD_BYTES)});
        let object = || blob().as_object().cloned();
        let params = Some(blob());
        let (_, processed) =
            measured(|| runtime.block_on(session.request_value("vendor/process", params)));
        let arguments = object();
        let (called, arguments) =
            measured(|| runtime.block_on(session.call_tool("small", arguments)));
        called.unwrap();
        let tool = CallToolRequestParams {
            name: "small".to_owned(),
            meta: Some(blob()),
            ..CallToolRequestParams::default()
        };
        let (called, tool_meta) = measured(|| runtime.block_on(session.call_tool_with(tool)));
        called.unwrap();
        let prompt = object();
        let (_, prompt) = measured(|| runtime.block_on(session.get_prompt("p", prompt)));
        let read = ReadResourceRequestParams {
            uri: "file:///r".to_owned(),
            meta: Some(blob()),
        };
        let (_, read) = measured(|| runtime.block_on(session.read_resource_with(read)));
        let sent = [
            ("tool arguments", arguments),
            ("tool _meta", tool_meta),
            ("prompt arguments", prompt),
            ("resource _meta", read),
        ];
        for (payload, bytes) in sent {
            eprintln!("Stateless {payload}: {bytes} bytes, vendor/process: {processed} bytes");
            assert!(
                bytes < processed + PAYLOAD_BYTES * 3 / 2,
                "copied the {payload} more than once: {bytes} against {processed} bytes"
            );
        }
        runtime.block_on(session.disconnect()).unwrap();
    }

    struct Headed;

    impl Tool for Headed {
        fn name(&self) -> &str {
            "region"
        }
        fn input_schema(&self) -> Value {
            let region = json!({"type": "string", "x-mcp-header": "Region"});
            json!({"type": "object", "properties": {"region": region}})
        }
        fn execute<'a>(&'a self, _ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
            Box::pin(async { Ok(ToolOutput::text("ok")) })
        }
    }

    #[test]
    fn a_header_relist_reads_one_tool_without_copying_the_catalog() {
        let relisted = |ttl_ms| {
            let server = Server::builder("relist", "1.0.0")
                .with_tools(true)
                .with_cache_policy(CachePolicy {
                    ttl_ms,
                    cache_scope: CacheScope::Public,
                })
                .build();
            let tools = server.tool_registry();
            tools.register(Headed).unwrap();
            tools
                .register(Described("huge", "x".repeat(PAYLOAD_BYTES)))
                .unwrap();
            let endpoint = serve(server.clone()).unwrap();
            let runtime = client().unwrap();
            let session = runtime
                .block_on(mcp_guest::http(&endpoint).connect())
                .unwrap();
            if ttl_ms > 0 {
                let cached = (0..200).any(|_| {
                    runtime.block_on(async {
                        session.list_tools().await.unwrap();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        session.tools().await.is_some()
                    })
                });
                assert!(cached, "the catalog was never cached");
                tools.register(Described("small", String::new())).unwrap();
                let invalidated = (0..200).any(|_| {
                    runtime.block_on(async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        session.tools().await.is_none()
                    })
                });
                assert!(invalidated, "the catalog was never invalidated");
            }
            let arguments = json!({"region": "eu"}).as_object().cloned();
            let (called, bytes) =
                measured(|| runtime.block_on(session.call_tool("region", arguments)));
            called.unwrap();
            runtime.block_on(session.disconnect()).unwrap();
            bytes
        };
        let (cacheable, uncacheable) = (relisted(60_000), relisted(0));
        eprintln!("Header relist: {cacheable} bytes cacheable, {uncacheable} uncacheable");
        assert!(
            cacheable < uncacheable + PAYLOAD_BYTES / 2,
            "the relist copied the catalog: {cacheable} against {uncacheable} bytes"
        );
    }

    const EXTENSION: &str = "com.example/ask";
    const ASKED_BYTES: usize = 32 * 1024;

    struct Asker;

    impl Tool for Asker {
        fn name(&self) -> &str {
            "ask"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn asks(&self) -> Option<Asks> {
            Some(asking(true, true, true).extension(EXTENSION))
        }
        fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
            let kind = ctx.params["kind"].as_str().unwrap_or_default().to_owned();
            let size = ctx.params["size"].as_u64().unwrap_or_default();
            Box::pin(async move {
                drive(&ctx, move |at: Option<u8>, _answers: Answers| {
                    let payload = "x".repeat(usize::try_from(size).unwrap_or_default());
                    let ask = match kind.as_str() {
                        "sampling" => serde_json::from_value(json!({
                            "method": "sampling/createMessage",
                            "params": {"messages": [], "maxTokens": 1, "systemPrompt": payload},
                        }))
                        .map_err(|error| ToolError::Execution(error.to_string())),
                        "roots" => Ok(InputRequest::Roots),
                        "elicitation" => serde_json::from_value(json!({
                            "method": "elicitation/create",
                            "params": {"message": "m", "requestedSchema": {
                                "type": "object",
                                "properties": {"a": {"type": "string"}},
                            }},
                        }))
                        .map_err(|error| ToolError::Execution(error.to_string())),
                        _ => Ok(extension(EXTENSION, json!({"payload": payload}))),
                    };
                    async move {
                        Ok::<_, ToolError>(match at {
                            None => Step::ask(1, "ask", ask?),
                            Some(_) => Step::Done(ToolOutput::text("asked")),
                        })
                    }
                })
                .await
            })
        }
    }

    struct Entered(AtomicUsize);

    impl Entered {
        fn record(&self) {
            let so_far = super::ALLOCATED.with(std::cell::Cell::get);
            self.0.store(so_far.unwrap_or_default(), Ordering::Relaxed);
        }
    }

    impl ClientHandler for Entered {
        fn create_message(
            &self,
            _request: CreateMessageRequest,
        ) -> ClientHandlerResultFuture<'_, CreateMessageResponse> {
            self.record();
            Box::pin(async { Err(GuestError::MethodNotSupported("sampling".into())) })
        }

        fn on_custom_request(
            &self,
            _method: String,
            _params: Option<Value>,
        ) -> ClientHandlerResultFuture<'_, Value> {
            self.record();
            Box::pin(async { Err(GuestError::MethodNotSupported("ask".into())) })
        }
    }

    #[test]
    fn an_input_request_reaches_its_handler_without_copies() {
        let server = Server::builder("asker", "1.0.0").with_tools(true).build();
        server.tool_registry().register(Asker).unwrap();
        let endpoint = serve(server).unwrap();
        let runtime = client().unwrap();
        let entered = Arc::new(Entered(AtomicUsize::new(0)));
        let capabilities = ClientCapabilities {
            extensions: Some([(EXTENSION.to_owned(), json!({}))].into()),
            ..ClientCapabilities::default()
        };
        let session = runtime
            .block_on(
                mcp_guest::http(&endpoint)
                    .capabilities(capabilities)
                    .enable_sampling()
                    .handler_arc(Arc::clone(&entered) as Arc<dyn ClientHandler>)
                    .connect(),
            )
            .unwrap();
        assert!(session.is_stateless());
        for kind in ["sampling", "extension"] {
            let mut before = [0; 2];
            for (at, size) in [0, ASKED_BYTES].into_iter().enumerate() {
                let arguments = json!({"kind": kind, "size": size}).as_object().cloned();
                let (asked, _) = measured(|| runtime.block_on(session.call_tool("ask", arguments)));
                asked.unwrap_err();
                before[at] = entered.0.swap(0, Ordering::Relaxed);
            }
            let grown = before[1] - before[0];
            eprintln!("{kind}: {grown} more bytes before the handler for a {ASKED_BYTES} payload");
            assert!(
                grown < ASKED_BYTES * 8,
                "{kind} copied its payload: {grown} bytes"
            );
        }
        runtime.block_on(session.disconnect()).unwrap();
    }

    struct Answering;

    impl Answering {
        fn payload() -> String {
            "x".repeat(PAYLOAD_BYTES)
        }

        fn wrapped() -> Value {
            Value::Object(
                [("a".to_owned(), Value::String(Self::payload()))]
                    .into_iter()
                    .collect(),
            )
        }
    }

    impl ClientHandler for Answering {
        fn list_roots(&self) -> ClientHandlerResultFuture<'_, ListRootsResult> {
            let root = Root {
                uri: Self::payload(),
                name: None,
                meta: None,
            };
            Box::pin(async move { Ok(ListRootsResult { roots: vec![root] }) })
        }

        fn create_message(
            &self,
            _request: CreateMessageRequest,
        ) -> ClientHandlerResultFuture<'_, CreateMessageResponse> {
            let text = SamplingMessageContentBlock::Text {
                text: Self::payload(),
                annotations: None,
                meta: None,
            };
            let result = CreateMessageResult {
                role: Role::Assistant,
                content: text.into(),
                model: "m".to_owned(),
                stop_reason: None,
                meta: None,
            };
            Box::pin(async move { Ok(TaskOrResult::Result(result)) })
        }

        fn create_elicitation(
            &self,
            _request: CreateElicitationRequest,
        ) -> ClientHandlerResultFuture<'_, CreateElicitationResponse> {
            let result = CreateElicitationResult {
                action: ElicitationAction::Accept,
                content: Some(Self::wrapped()),
            };
            Box::pin(async move { Ok(TaskOrResult::Result(result)) })
        }

        fn on_custom_request(
            &self,
            _method: String,
            _params: Option<Value>,
        ) -> ClientHandlerResultFuture<'_, Value> {
            let answer = Self::wrapped();
            Box::pin(async move { Ok(answer) })
        }
    }

    struct Linking(AtomicBool);

    impl ClientHandler for Linking {
        fn create_message(
            &self,
            _request: CreateMessageRequest,
        ) -> ClientHandlerResultFuture<'_, CreateMessageResponse> {
            let payload = "x".repeat(PAYLOAD_BYTES);
            let (uri, icons) = if self.0.load(Ordering::Relaxed) {
                let icon = Icon {
                    src: payload,
                    mime_type: None,
                    sizes: None,
                    theme: None,
                };
                ("file:///linked".to_owned(), Some(vec![icon]))
            } else {
                (payload, None)
            };
            let link = ContentBlock::ResourceLink {
                uri,
                name: "linked".to_owned(),
                title: None,
                description: None,
                mime_type: None,
                size: None,
                icons,
                annotations: None,
                meta: None,
            };
            let result = SamplingMessageContentBlock::ToolResult {
                tool_use_id: "u".to_owned(),
                content: vec![link],
                structured_content: None,
                is_error: None,
                meta: None,
            };
            let result = CreateMessageResult {
                role: Role::Assistant,
                content: result.into(),
                model: "m".to_owned(),
                stop_reason: None,
                meta: None,
            };
            Box::pin(async move { Ok(TaskOrResult::Result(result)) })
        }
    }

    #[test]
    fn an_icon_in_a_sampling_answer_is_moved() {
        let server = Server::builder("asker", "1.0.0").with_tools(true).build();
        server.tool_registry().register(Asker).unwrap();
        let endpoint = serve(server).unwrap();
        let runtime = client().unwrap();
        let capabilities = ClientCapabilities {
            extensions: Some([(EXTENSION.to_owned(), json!({}))].into()),
            ..ClientCapabilities::default()
        };
        let linking = Arc::new(Linking(AtomicBool::new(false)));
        let session = runtime
            .block_on(
                mcp_guest::http(&endpoint)
                    .capabilities(capabilities)
                    .enable_sampling()
                    .enable_roots(false)
                    .enable_form_elicitation()
                    .handler_arc(Arc::clone(&linking) as Arc<dyn ClientHandler>)
                    .connect(),
            )
            .unwrap();
        let answered = |icon: bool| {
            linking.0.store(icon, Ordering::Relaxed);
            let arguments = json!({"kind": "sampling", "size": 0}).as_object().cloned();
            measured(|| runtime.block_on(session.call_tool("ask", arguments))).1
        };
        let (in_uri, in_icon) = (answered(false), answered(true));
        eprintln!("Sampling link: {in_icon} bytes in an icon, {in_uri} in the uri");
        assert!(
            in_icon < in_uri + PAYLOAD_BYTES / 2,
            "the icon was copied: {in_icon} against {in_uri} bytes"
        );
        runtime.block_on(session.disconnect()).unwrap();
    }

    struct Subscribable(String);

    impl Resource for Subscribable {
        fn uri(&self) -> &str {
            &self.0
        }
        fn name(&self) -> &str {
            "subscribable"
        }
        fn is_subscribable(&self) -> bool {
            true
        }
        fn read<'a>(&'a self, _ctx: ExecutionContext<'a>) -> ResourceReadFuture<'a> {
            Box::pin(async move { Ok(vec![self.text_content("r")]) })
        }
    }

    #[test]
    fn a_repeated_subscription_does_not_copy_the_subscription_lists() {
        let repeated = |beside: bool| {
            let server = Server::builder("subscribe", "1.0.0")
                .with_resources(false, true)
                .build();
            let large = format!("file:///{}", "x".repeat(PAYLOAD_BYTES));
            let resources = server.resource_manager();
            resources
                .register(Subscribable("file:///small".to_owned()))
                .unwrap();
            resources.register(Subscribable(large.clone())).unwrap();
            let endpoint = serve(server).unwrap();
            let runtime = client().unwrap();
            let session = runtime
                .block_on(mcp_guest::http(&endpoint).connect())
                .unwrap();
            runtime
                .block_on(session.subscribe_resource("file:///small"))
                .unwrap();
            if beside {
                runtime.block_on(session.subscribe_resource(large)).unwrap();
            }
            let (again, bytes) =
                measured(|| runtime.block_on(session.subscribe_resource("file:///small")));
            again.unwrap();
            runtime.block_on(session.disconnect()).unwrap();
            bytes
        };
        let (alone, beside) = (repeated(false), repeated(true));
        eprintln!("Repeated subscription: {beside} bytes beside a large URI, {alone} alone");
        assert!(
            beside < alone + PAYLOAD_BYTES / 2,
            "the subscription lists were copied: {beside} against {alone} bytes"
        );
    }

    #[test]
    fn an_input_answer_is_moved_into_the_retry() {
        let server = Server::builder("asker", "1.0.0").with_tools(true).build();
        server.tool_registry().register(Asker).unwrap();
        let endpoint = serve(server).unwrap();
        let runtime = client().unwrap();
        let capabilities = ClientCapabilities {
            extensions: Some([(EXTENSION.to_owned(), json!({}))].into()),
            ..ClientCapabilities::default()
        };
        let session = runtime
            .block_on(
                mcp_guest::http(&endpoint)
                    .capabilities(capabilities)
                    .enable_sampling()
                    .enable_roots(false)
                    .enable_form_elicitation()
                    .handler(Answering)
                    .connect(),
            )
            .unwrap();
        let answered = |kind: &str| {
            let arguments = json!({"kind": kind, "size": 0}).as_object().cloned();
            measured(|| runtime.block_on(session.call_tool("ask", arguments))).1
        };
        let extension = answered("extension");
        for kind in ["sampling", "elicitation", "roots"] {
            let bytes = answered(kind);
            eprintln!("{kind} answer: {bytes} bytes, extension answer: {extension}");
            assert!(
                bytes < extension + PAYLOAD_BYTES / 2,
                "{kind} answer was copied: {bytes} against {extension} bytes"
            );
        }
        runtime.block_on(session.disconnect()).unwrap();
    }
}

#[cfg(feature = "stdio")]
mod stdio {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use mcp_guest::ClientHandler;
    use mcp_guest::ClientHandlerResultFuture;
    use mcp_guest::CreateElicitationRequest;
    use mcp_guest::CreateElicitationResponse;
    use mcp_guest::CreateMessageRequest;
    use mcp_guest::CreateMessageResponse;
    use mcp_guest::GuestError;
    use serde_json::Value;

    use super::PAYLOAD_BYTES;
    use super::measured;

    const SERVER: &str = r#"read init
        r='{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25",'
        printf '%s\n' "$r"'"capabilities":{},"serverInfo":{"name":"asker","version":"1"}}}'
        read initialized
        blob=$(head -c "$1" /dev/zero | tr '\0' x)
        user='{"role":"user","content":{"type":"text","text":'
        case "$0" in
        prompt) params='{"messages":['"$user"'"hi"}}],"maxTokens":1,"systemPrompt":"'"$blob"'"}'
            method=sampling/createMessage;;
        content) params='{"messages":['"$user"'"'"$blob"'"}}],"maxTokens":1}'
            method=sampling/createMessage;;
        mode|data) params='{"'"$0"'":"'"$blob"'"}'
            method=com.example/ask;;
        schema) field='{"type":"string","description":"'"$blob"'"}'
            schema='{"type":"object","properties":{"a":'"$field"'}}'
            params='{"message":"m","requestedSchema":'"$schema"'}'
            method=elicitation/create;;
        esac
        printf '%s\n' '{"jsonrpc":"2.0","id":"ask","method":"'"$method"'","params":'"$params"'}'
        exec cat >/dev/null"#;

    struct Entered(AtomicUsize);

    impl Entered {
        fn record(&self) {
            let so_far = super::ALLOCATED.with(std::cell::Cell::get);
            self.0.store(so_far.unwrap_or_default(), Ordering::Relaxed);
        }
    }

    impl ClientHandler for Entered {
        fn create_message(
            &self,
            _request: CreateMessageRequest,
        ) -> ClientHandlerResultFuture<'_, CreateMessageResponse> {
            self.record();
            Box::pin(async { Err(GuestError::MethodNotSupported("sampling".into())) })
        }

        fn create_elicitation(
            &self,
            _request: CreateElicitationRequest,
        ) -> ClientHandlerResultFuture<'_, CreateElicitationResponse> {
            self.record();
            Box::pin(async { Err(GuestError::MethodNotSupported("elicitation".into())) })
        }

        fn on_custom_request(
            &self,
            _method: String,
            _params: Option<Value>,
        ) -> ClientHandlerResultFuture<'_, Value> {
            self.record();
            Box::pin(async { Err(GuestError::MethodNotSupported("ask".into())) })
        }
    }

    fn before_handler(runtime: &tokio::runtime::Runtime, kind: &str) -> Result<usize, GuestError> {
        let entered = Arc::new(Entered(AtomicUsize::new(0)));
        let args = [
            "-c".to_owned(),
            SERVER.to_owned(),
            kind.to_owned(),
            PAYLOAD_BYTES.to_string(),
        ];
        let builder = mcp_guest::stdio("/bin/sh", &args)
            .sessions_only()
            .enable_sampling()
            .enable_form_elicitation()
            .handler_arc(Arc::clone(&entered) as Arc<dyn ClientHandler>);
        let (session, _) = measured(|| {
            runtime.block_on(async {
                let session = builder.connect().await?;
                while entered.0.load(Ordering::Relaxed) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok::<_, GuestError>(session)
            })
        });
        runtime.block_on(session?.disconnect())?;
        Ok(entered.0.load(Ordering::Relaxed))
    }

    fn current_thread() -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }

    #[test]
    fn a_stdio_input_request_reaches_its_handler_without_copies() {
        let runtime = current_thread().unwrap();
        let before_handler = |kind| before_handler(&runtime, kind).unwrap();
        let prompt = before_handler("prompt");
        for kind in ["content", "schema"] {
            let bytes = before_handler(kind);
            eprintln!("stdio {kind}: {bytes} bytes before the handler, systemPrompt: {prompt}");
            assert!(
                bytes < prompt + PAYLOAD_BYTES / 2,
                "{kind} was copied: {bytes} against {prompt} bytes"
            );
        }
    }

    #[test]
    fn an_extension_request_is_dispatched_without_copying_its_params() {
        let runtime = current_thread().unwrap();
        let data = before_handler(&runtime, "data").unwrap();
        let mode = before_handler(&runtime, "mode").unwrap();
        eprintln!("stdio extension: {mode} bytes before the handler for mode, {data} for data");
        assert!(
            mode < data + PAYLOAD_BYTES / 2,
            "mode was copied: {mode} against {data} bytes"
        );
    }
}
