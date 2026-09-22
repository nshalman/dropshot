// Copyright 2026 Oxide Computer Company

//! Tests of the per-request `tracing` span (the `tracing` feature).
//!
//! These capture spans with a minimal recording subscriber built only on the
//! `tracing` facade.  The subscriber deliberately leaves
//! `Subscriber::current_span` at its trait default, which reports no current
//! span: Dropshot must not depend on a subscriber implementing it, so these
//! tests would fail if the request path looked the span up through
//! `tracing::Span::current()` instead of holding it explicitly.
//!
//! Each test runs on a current-thread runtime, so the server, its handler
//! tasks, and the client all run on the test's thread, and installs its
//! recorder for that thread only; tests running concurrently in other
//! threads don't perturb each other.
//!
//! The recorders are reached through one process-wide subscriber rather
//! than installed with `tracing::subscriber::set_default`.  With scoped
//! subscribers only, tracing-core can wrongly cache a callsite's interest as
//! "never": while exactly one scoped subscriber is registered, a callsite
//! first hit on a thread that has none (here, another test's server) gets its
//! interest from that thread's no-op default alone.  The stale interest lasts
//! until the next subscriber is registered, long enough for a test to miss
//! its spans.  The process-wide subscriber always reports "sometimes", so
//! every span is offered to it, and it hands spans to the current thread's
//! recorder, if any.

use dropshot::{
    ApiDescription, ApiEndpoint, ApiEndpointVersions, Body, ConfigDropshot,
    ConfigTls, HandlerTaskMode, HttpError, HttpResponseOk, HttpServer, Path,
    RequestContext, ServerBuilder, endpoint,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};

// The recording subscriber.

#[derive(Debug)]
struct SpanRecord {
    name: &'static str,
    target: &'static str,
    parent: Option<u64>,
    fields: BTreeMap<String, String>,
    refs: usize,
    closed: bool,
}

#[derive(Default)]
struct RecorderState {
    next_id: u64,
    spans: HashMap<u64, SpanRecord>,
    /// Entered spans.  All entering happens on the test's one thread.
    stack: Vec<u64>,
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<RecorderState>>);

/// Records every field value as a string (strings without quotes).
struct FieldVisitor<'a>(&'a mut BTreeMap<String, String>);

impl Visit for FieldVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_string(), format!("{:?}", value));
    }
}

impl Subscriber for Recorder {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut state = self.0.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        let parent = if let Some(parent) = attrs.parent() {
            Some(parent.into_u64())
        } else if attrs.is_contextual() {
            state.stack.last().copied()
        } else {
            None
        };
        let mut fields = BTreeMap::new();
        attrs.record(&mut FieldVisitor(&mut fields));
        state.spans.insert(
            id,
            SpanRecord {
                name: attrs.metadata().name(),
                target: attrs.metadata().target(),
                parent,
                fields,
                refs: 1,
                closed: false,
            },
        );
        Id::from_u64(id)
    }

    fn record(&self, id: &Id, values: &Record<'_>) {
        let mut state = self.0.lock().unwrap();
        let span = state.spans.get_mut(&id.into_u64()).unwrap();
        assert!(!span.closed, "field recorded on closed span {:?}", span);
        values.record(&mut FieldVisitor(&mut span.fields));
    }

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, id: &Id) {
        self.0.lock().unwrap().stack.push(id.into_u64());
    }

    fn exit(&self, id: &Id) {
        let popped = self.0.lock().unwrap().stack.pop();
        assert_eq!(popped, Some(id.into_u64()), "unbalanced span exit");
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.0.lock().unwrap().spans.get_mut(&id.into_u64()).unwrap().refs += 1;
        id.clone()
    }

    fn try_close(&self, id: Id) -> bool {
        let mut state = self.0.lock().unwrap();
        let span = state.spans.get_mut(&id.into_u64()).unwrap();
        span.refs -= 1;
        if span.refs == 0 {
            span.closed = true;
        }
        span.closed
    }
}

// Routing spans to the current test's recorder.

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

/// The process-wide subscriber: hands everything to the current thread's
/// recorder, if any.
struct Forwarder;

impl Forwarder {
    fn with<T>(f: impl FnOnce(&Recorder) -> T) -> Option<T> {
        RECORDER.with(|r| r.borrow().as_ref().map(f))
    }
}

impl Subscriber for Forwarder {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        Forwarder::with(|_| ()).is_some()
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        Forwarder::with(|r| r.new_span(attrs))
            .expect("span created with no recorder installed")
    }
    fn record(&self, id: &Id, values: &Record<'_>) {
        Forwarder::with(|r| r.record(id, values));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, id: &Id) {
        Forwarder::with(|r| r.enter(id));
    }
    fn exit(&self, id: &Id) {
        Forwarder::with(|r| r.exit(id));
    }
    fn clone_span(&self, id: &Id) -> Id {
        Forwarder::with(|r| r.clone_span(id)).unwrap_or_else(|| id.clone())
    }
    fn try_close(&self, id: Id) -> bool {
        Forwarder::with(|r| r.try_close(id)).unwrap_or(false)
    }
}

/// Uninstalls the thread's recorder when dropped.
struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        RECORDER.with(|r| r.borrow_mut().take());
    }
}

/// Installs `recorder` as this thread's recorder until the returned guard
/// is dropped.
fn install(recorder: &Recorder) -> Installed {
    static GLOBAL: Once = Once::new();
    GLOBAL.call_once(|| {
        tracing::subscriber::set_global_default(Forwarder).unwrap();
    });
    RECORDER.with(|r| {
        let previous = r.borrow_mut().replace(recorder.clone());
        assert!(previous.is_none(), "recorder already installed");
    });
    Installed
}

/// A snapshot of one recorded span.
#[derive(Debug)]
struct Snapshot {
    id: u64,
    target: &'static str,
    parent: Option<u64>,
    fields: BTreeMap<String, String>,
    closed: bool,
}

impl Snapshot {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

impl Recorder {
    /// Returns the `dropshot_request` span whose `field` is `value`, if any.
    fn request_span(&self, field: &str, value: &str) -> Option<Snapshot> {
        let state = self.0.lock().unwrap();
        let mut found = state.spans.iter().filter(|(_, s)| {
            s.name == "dropshot_request"
                && s.fields.get(field).map(String::as_str) == Some(value)
        });
        let (id, span) = found.next()?;
        assert!(found.next().is_none(), "several spans with {field}={value}");
        Some(Snapshot {
            id: *id,
            target: span.target,
            parent: span.parent,
            fields: span.fields.clone(),
            closed: span.closed,
        })
    }

    /// Returns the parent of each span named `name`.
    fn parents_of(&self, name: &str) -> Vec<Option<u64>> {
        let state = self.0.lock().unwrap();
        state
            .spans
            .values()
            .filter(|s| s.name == name)
            .map(|s| s.parent)
            .collect()
    }

    /// Waits for the request span with `field` = `value` to satisfy `done`,
    /// returning it, or panics after a generous timeout.
    async fn wait_for(
        &self,
        field: &str,
        value: &str,
        done: impl Fn(&Snapshot) -> bool,
    ) -> Snapshot {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let span = self.request_span(field, value);
            if let Some(span) = span.filter(&done) {
                return span;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting on the span with {field}={value}: {:?}",
                self.request_span(field, value)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

// The server.

/// Lets the test control the `/slow` handler.
#[derive(Default)]
struct Gates {
    started: Notify,
    release: Notify,
}

type Context = Arc<Gates>;

#[derive(Deserialize, JsonSchema)]
struct ThingPath {
    #[allow(dead_code)]
    id: u32,
}

#[endpoint {
    method = GET,
    path = "/things/{id}",
}]
async fn thing_get(
    _rqctx: RequestContext<Context>,
    _path: Path<ThingPath>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    tracing::info_span!("handler_inner").in_scope(|| ());
    Ok(HttpResponseOk(1))
}

#[endpoint {
    method = GET,
    path = "/bad",
}]
async fn bad_get(
    _rqctx: RequestContext<Context>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    Err(HttpError::for_bad_request(None, "bad request".to_string()))
}

#[endpoint {
    method = GET,
    path = "/ise",
}]
async fn ise_get(
    _rqctx: RequestContext<Context>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    Err(HttpError::for_internal_error("secret internal".to_string()))
}

/// A 5xx response that the handler builds itself rather than reporting as
/// an `HttpError`.
#[endpoint {
    method = GET,
    path = "/unavailable",
}]
async fn unavailable_get(
    _rqctx: RequestContext<Context>,
) -> Result<http::Response<Body>, HttpError> {
    Ok(http::Response::builder()
        .status(http::StatusCode::SERVICE_UNAVAILABLE)
        .body(Body::empty())
        .unwrap())
}

#[endpoint {
    method = GET,
    path = "/panic",
}]
async fn panic_get(
    _rqctx: RequestContext<Context>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    panic!("deliberate panic");
}

#[endpoint {
    method = GET,
    path = "/slow",
}]
async fn slow_get(
    rqctx: RequestContext<Context>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    let gates = rqctx.context();
    gates.started.notify_one();
    gates.release.notified().await;
    tracing::info_span!("slow_inner").in_scope(|| ());
    Ok(HttpResponseOk(1))
}

/// An endpoint for a non-standard method, which the endpoint macro can't
/// declare; registered with `ApiEndpoint::new`.
async fn purge(
    _rqctx: RequestContext<Context>,
) -> Result<HttpResponseOk<u64>, HttpError> {
    Ok(HttpResponseOk(1))
}

fn start_server(mode: HandlerTaskMode, gates: Context) -> HttpServer<Context> {
    start_server_tls(mode, gates, None)
}

fn start_server_tls(
    mode: HandlerTaskMode,
    gates: Context,
    tls: Option<ConfigTls>,
) -> HttpServer<Context> {
    let mut api = ApiDescription::new();
    api.register(ApiEndpoint::new(
        "purge".to_string(),
        purge,
        http::Method::from_bytes(b"PURGE").unwrap(),
        "application/json",
        "/purgeable",
        ApiEndpointVersions::All,
    ))
    .unwrap();
    api.register(thing_get).unwrap();
    api.register(bad_get).unwrap();
    api.register(ise_get).unwrap();
    api.register(unavailable_get).unwrap();
    api.register(panic_get).unwrap();
    api.register(slow_get).unwrap();
    let config = ConfigDropshot {
        default_handler_task_mode: mode,
        ..Default::default()
    };
    let log = slog::Logger::root(slog::Discard, slog::o!());
    ServerBuilder::new(api, gates, log).config(config).tls(tls).start().unwrap()
}

const MODES: [HandlerTaskMode; 2] =
    [HandlerTaskMode::Detached, HandlerTaskMode::CancelOnDisconnect];

const TRACEPARENT: &str =
    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
const TRACESTATE: &str = "vendor1=opaque1,vendor2=opaque2";

/// What a raw HTTP/1.1 exchange produced.
struct Exchange {
    /// The client's end of the connection.
    client_addr: SocketAddr,
    status: u16,
    request_id: String,
}

/// Makes a GET request over a fresh connection, with any extra header
/// lines, and reads the complete response.
async fn get(
    server: SocketAddr,
    path_and_query: &str,
    extra: &str,
) -> Exchange {
    request(server, "GET", path_and_query, extra).await
}

/// Makes a request with the given method (sent exactly as given) over a
/// fresh connection, with any extra header lines, and reads the complete
/// response.
async fn request(
    server: SocketAddr,
    method: &str,
    path_and_query: &str,
    extra: &str,
) -> Exchange {
    let request = format!(
        "{method} {path_and_query} HTTP/1.1\r\nhost: test\r\n\
         connection: close\r\n{extra}\r\n"
    );
    raw_exchange(server, &request).await
}

/// Sends `request` verbatim over a fresh connection and reads the complete
/// response, which must close the connection.
async fn raw_exchange(server: SocketAddr, request: &str) -> Exchange {
    let mut stream = tokio::net::TcpStream::connect(server).await.unwrap();
    let client_addr = stream.local_addr().unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    parse_response(client_addr, &response)
}

/// Extracts the status and request id from a response.
fn parse_response(client_addr: SocketAddr, response: &str) -> Exchange {
    let head = response.split("\r\n\r\n").next().unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let request_id = lines
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-request-id")
                .then(|| value.trim().to_string())
        })
        .expect("response has no x-request-id header");
    Exchange { client_addr, status: status.parse().unwrap(), request_id }
}

// The tests.

#[tokio::test(flavor = "current_thread")]
async fn test_request_span_success() {
    for mode in MODES {
        let recorder = Recorder::default();
        let _installed = install(&recorder);
        let server = start_server(mode, Context::default());

        let extra = format!(
            "user-agent: span-test\r\ntraceparent: {TRACEPARENT}\r\n\
             tracestate: {TRACESTATE}\r\n"
        );
        let ex = get(server.local_addr(), "/things/5?x=1", &extra).await;
        assert_eq!(ex.status, 200);
        let span = recorder
            .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
            .await;

        let expected = [
            ("http.request.method", "GET"),
            ("url.path", "/things/5"),
            ("url.query", "x=1"),
            ("dropshot.request_id", ex.request_id.as_str()),
            ("url.scheme", "http"),
            ("network.protocol.version", "1.1"),
            ("server.address", "test"),
            ("server.port", "80"),
            ("client.address", "127.0.0.1"),
            ("network.peer.address", "127.0.0.1"),
            ("network.peer.port", &ex.client_addr.port().to_string()),
            ("user_agent.original", "span-test"),
            ("http.request.header.traceparent", TRACEPARENT),
            ("http.request.header.tracestate", TRACESTATE),
            ("otel.kind", "server"),
            ("otel.name", "GET /things/{id}"),
            ("http.route", "/things/{id}"),
            ("dropshot.operation_id", "thing_get"),
            ("http.response.status_code", "200"),
        ];
        let expected: BTreeMap<String, String> = expected
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(span.fields, expected, "mode {:?}", mode);
        // Consumers find request spans by name and target, so the target is
        // part of the contract.
        assert_eq!(span.target, "dropshot::instrument");
        assert_eq!(span.parent, None);

        // The span the handler created is a child of the request span, in
        // both modes (in the detached mode, on another task).
        assert_eq!(
            recorder.parents_of("handler_inner"),
            [Some(span.id)],
            "mode {:?}",
            mode
        );

        server.close().await.unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_request_span_errors() {
    for mode in MODES {
        let recorder = Recorder::default();
        let _installed = install(&recorder);
        let server = start_server(mode, Context::default());

        // A client error is not an error for a server span.
        let ex = get(server.local_addr(), "/bad", "").await;
        assert_eq!(ex.status, 400);
        let span = recorder
            .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
            .await;
        assert_eq!(span.field("http.response.status_code"), Some("400"));
        assert_eq!(span.field("dropshot.operation_id"), Some("bad_get"));
        assert_eq!(span.field("error.type"), None);
        assert_eq!(span.field("otel.status_code"), None);
        assert_eq!(span.field("otel.status_description"), None);
        assert_eq!(span.field("dropshot.error.message"), Some("bad request"));
        assert_eq!(
            span.field("dropshot.error.message_external"),
            Some("bad request")
        );
        assert_eq!(span.field("url.query"), None);
        assert_eq!(span.field("http.request.header.traceparent"), None);
        assert_eq!(span.field("http.request.header.tracestate"), None);
        assert_eq!(span.field("user_agent.original"), None);

        // A server error is, and the internal message stays internal.
        let ex = get(server.local_addr(), "/ise", "").await;
        assert_eq!(ex.status, 500);
        let span = recorder
            .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
            .await;
        assert_eq!(span.field("http.response.status_code"), Some("500"));
        assert_eq!(span.field("error.type"), Some("500"));
        assert_eq!(span.field("otel.status_code"), Some("ERROR"));
        assert_eq!(
            span.field("otel.status_description"),
            Some("secret internal")
        );
        assert_eq!(
            span.field("dropshot.error.message"),
            Some("secret internal")
        );
        assert_eq!(
            span.field("dropshot.error.message_external"),
            Some("Internal Server Error")
        );

        // A 5xx response is an error however the handler produced it.  This
        // one is not an HttpError, so there are no error messages.
        let ex = get(server.local_addr(), "/unavailable", "").await;
        assert_eq!(ex.status, 503);
        let span = recorder
            .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
            .await;
        assert_eq!(span.field("http.response.status_code"), Some("503"));
        assert_eq!(span.field("error.type"), Some("503"));
        assert_eq!(span.field("otel.status_code"), Some("ERROR"));
        assert_eq!(span.field("otel.status_description"), None);
        assert_eq!(span.field("dropshot.error.message"), None);
        assert_eq!(span.field("dropshot.error.message_external"), None);

        // No endpoint: nothing about routing is recorded.
        let ex = get(server.local_addr(), "/nope", "").await;
        assert_eq!(ex.status, 404);
        let span = recorder
            .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
            .await;
        assert_eq!(span.field("http.response.status_code"), Some("404"));
        assert_eq!(span.field("dropshot.operation_id"), None);
        assert_eq!(span.field("http.route"), None);
        assert_eq!(span.field("otel.name"), Some("GET"));
        assert_eq!(span.field("error.type"), None);
        assert_eq!(span.field("otel.status_code"), None);

        server.close().await.unwrap();
    }
}

/// A client that disconnects before its response is reported with no status
/// code, since none was sent.  In the detached mode the handler keeps running, and
/// keeps the span open until it finishes; when cancelled, the span closes.
#[tokio::test(flavor = "current_thread")]
async fn test_request_span_client_disconnect() {
    for mode in MODES {
        let recorder = Recorder::default();
        let _installed = install(&recorder);
        let gates = Context::default();
        let server = start_server(mode, Arc::clone(&gates));

        let mut stream =
            tokio::net::TcpStream::connect(server.local_addr()).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        gates.started.notified().await;
        drop(stream);

        let span = recorder
            .wait_for("url.path", "/slow", |s| s.field("error.type").is_some())
            .await;
        // No response was sent, so there is no status code.
        assert_eq!(span.field("http.response.status_code"), None);
        assert_eq!(span.field("error.type"), Some("client_disconnect"));
        assert_eq!(span.field("otel.status_code"), Some("ERROR"));
        assert_eq!(
            span.field("otel.status_description"),
            Some("client disconnected before response returned")
        );

        match mode {
            HandlerTaskMode::Detached => {
                assert!(!span.closed, "span closed while handler still runs");
                gates.release.notify_one();
                let span =
                    recorder.wait_for("url.path", "/slow", |s| s.closed).await;
                assert_eq!(recorder.parents_of("slow_inner"), [Some(span.id)]);
                // The handler's eventual success is not recorded.
                assert_eq!(span.field("http.response.status_code"), None);
                assert_eq!(span.field("error.type"), Some("client_disconnect"));
            }
            HandlerTaskMode::CancelOnDisconnect => {
                recorder.wait_for("url.path", "/slow", |s| s.closed).await;
                assert!(recorder.parents_of("slow_inner").is_empty());
            }
        }

        server.close().await.unwrap();
    }
}

/// A handler panic that propagates out of request handling is reported the
/// same way as a client disconnect.
#[tokio::test(flavor = "current_thread")]
async fn test_request_span_handler_panic() {
    for mode in MODES {
        let recorder = Recorder::default();
        let _installed = install(&recorder);
        let server = start_server(mode, Context::default());

        let mut stream =
            tokio::net::TcpStream::connect(server.local_addr()).await.unwrap();
        stream
            .write_all(b"GET /panic HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        // The connection is aborted without a response; ignore how.
        let _ = stream.read_to_end(&mut Vec::new()).await;

        let span = recorder.wait_for("url.path", "/panic", |s| s.closed).await;
        assert_eq!(span.field("http.response.status_code"), None);
        assert_eq!(span.field("error.type"), Some("client_disconnect"));
        assert_eq!(span.field("otel.status_code"), Some("ERROR"));
        assert_eq!(span.field("dropshot.operation_id"), Some("panic_get"));

        server.close().await.unwrap();
    }
}

/// The method is reported in its canonical form if it is known (standard, or
/// handled by some endpoint), however its case was sent, and as `_OTHER`
/// otherwise; `http.request.method_original` then has the method as sent.
#[tokio::test(flavor = "current_thread")]
async fn test_request_span_methods() {
    let recorder = Recorder::default();
    let _installed = install(&recorder);
    let server = start_server(HandlerTaskMode::Detached, Context::default());

    // Dropshot routes methods case-insensitively.
    let ex = request(server.local_addr(), "get", "/things/5", "").await;
    assert_eq!(ex.status, 200);
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("GET"));
    assert_eq!(span.field("http.request.method_original"), Some("get"));
    assert_eq!(span.field("otel.name"), Some("GET /things/{id}"));

    // A standard method sent in its canonical form has no original.
    let ex = get(server.local_addr(), "/things/5", "").await;
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("GET"));
    assert_eq!(span.field("http.request.method_original"), None);

    // An unknown method.
    let ex = request(server.local_addr(), "FOO", "/things/5", "").await;
    assert_eq!(ex.status, 405);
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("_OTHER"));
    assert_eq!(span.field("http.request.method_original"), Some("FOO"));
    assert_eq!(span.field("otel.name"), Some("HTTP"));
    assert_eq!(span.field("http.route"), None);

    // A non-standard method that some endpoint handles is known too, and
    // canonicalized the same way, even on a path that doesn't handle it.
    let ex = request(server.local_addr(), "PURGE", "/purgeable", "").await;
    assert_eq!(ex.status, 200);
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("PURGE"));
    assert_eq!(span.field("http.request.method_original"), None);
    assert_eq!(span.field("otel.name"), Some("PURGE /purgeable"));
    let ex = request(server.local_addr(), "purge", "/purgeable", "").await;
    assert_eq!(ex.status, 200);
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("PURGE"));
    assert_eq!(span.field("http.request.method_original"), Some("purge"));
    let ex = request(server.local_addr(), "PURGE", "/things/5", "").await;
    assert_eq!(ex.status, 405);
    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("http.request.method"), Some("PURGE"));
    assert_eq!(span.field("otel.name"), Some("PURGE"));

    server.close().await.unwrap();
}

/// Request header and authority handling.
#[tokio::test(flavor = "current_thread")]
async fn test_request_span_headers() {
    let recorder = Recorder::default();
    let _installed = install(&recorder);
    let server = start_server(HandlerTaskMode::Detached, Context::default());
    let addr = server.local_addr();
    let span_for = |ex: Exchange| {
        let recorder = recorder.clone();
        async move {
            recorder
                .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
                .await
        }
    };

    // Multiple tracestate headers are combined, as W3C Trace Context
    // requires.
    let ex =
        get(addr, "/things/5", "tracestate: a=1\r\ntracestate: b=2\r\n").await;
    let span = span_for(ex).await;
    assert_eq!(span.field("http.request.header.tracestate"), Some("a=1,b=2"));

    // An absolute-form request URI's authority takes precedence over Host.
    let ex = raw_exchange(
        addr,
        "GET http://abs.example:8081/things/5 HTTP/1.1\r\nhost: test\r\n\
         connection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ex.status, 200);
    let span = span_for(ex).await;
    assert_eq!(span.field("server.address"), Some("abs.example"));
    assert_eq!(span.field("server.port"), Some("8081"));

    // IPv6 literals are recorded without brackets.
    let ex = get_with_host(addr, "[::1]:8080").await;
    let span = span_for(ex).await;
    assert_eq!(span.field("server.address"), Some("::1"));
    assert_eq!(span.field("server.port"), Some("8080"));

    // An invalid or empty port is omitted, not replaced with the default.
    for host in ["test:99999", "test:"] {
        let ex = get_with_host(addr, host).await;
        let span = span_for(ex).await;
        assert_eq!(span.field("server.address"), Some("test"), "{}", host);
        assert_eq!(span.field("server.port"), None, "{}", host);
    }

    // A malformed Host omits both.
    let ex = get_with_host(addr, "bad host").await;
    let span = span_for(ex).await;
    assert_eq!(span.field("server.address"), None);
    assert_eq!(span.field("server.port"), None);

    // So does a missing one (allowed in HTTP/1.0).
    let ex = raw_exchange(addr, "GET /things/5 HTTP/1.0\r\n\r\n").await;
    assert_eq!(ex.status, 200);
    let span = span_for(ex).await;
    assert_eq!(span.field("network.protocol.version"), Some("1.0"));
    assert_eq!(span.field("server.address"), None);
    assert_eq!(span.field("server.port"), None);

    server.close().await.unwrap();
}

/// Makes a GET request with the given Host header.
async fn get_with_host(server: SocketAddr, host: &str) -> Exchange {
    raw_exchange(
        server,
        &format!(
            "GET /things/5 HTTP/1.1\r\nhost: {host}\r\n\
             connection: close\r\n\r\n"
        ),
    )
    .await
}

/// Over TLS, the scheme is https and its default port is 443.
#[tokio::test(flavor = "current_thread")]
async fn test_request_span_https() {
    let recorder = Recorder::default();
    let _installed = install(&recorder);
    let (certs, key) = crate::common::generate_tls_key();
    let (cert_bytes, key_bytes) =
        crate::common::tls_key_to_buffer(&certs, &key);
    let tls = ConfigTls::AsBytes { certs: cert_bytes, key: key_bytes };
    let server = start_server_tls(
        HandlerTaskMode::Detached,
        Context::default(),
        Some(tls),
    );

    // Trust the test chain's root, and speak HTTP/1.1 over TLS.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certs.last().unwrap().clone()).unwrap();
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let tcp =
        tokio::net::TcpStream::connect(server.local_addr()).await.unwrap();
    let client_addr = tcp.local_addr().unwrap();
    let server_name =
        rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut stream = connector.connect(server_name, tcp).await.unwrap();
    stream
        .write_all(
            b"GET /things/5 HTTP/1.1\r\nhost: test\r\n\
              connection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    // The server may end the TLS session without close_notify; what was
    // read is all that's needed.
    let _ = stream.read_to_end(&mut response).await;
    let ex = parse_response(client_addr, &String::from_utf8_lossy(&response));
    assert_eq!(ex.status, 200);

    let span = recorder
        .wait_for("dropshot.request_id", &ex.request_id, |s| s.closed)
        .await;
    assert_eq!(span.field("url.scheme"), Some("https"));
    assert_eq!(span.field("server.address"), Some("test"));
    assert_eq!(span.field("server.port"), Some("443"));

    server.close().await.unwrap();
}
