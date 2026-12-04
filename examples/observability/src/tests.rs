use http::{HeaderMap, HeaderValue};
use illuminate_http::Request;
use illuminate_support::json;
use opentelemetry::Value;
use opentelemetry::trace::{SpanId, SpanKind, Status, TraceId};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};

use super::*;

const TRACE_A: &str = "11111111111111111111111111111111";
const TRACE_B: &str = "22222222222222222222222222222222";
const PARENT: &str = "3333333333333333";

struct Captured {
    spans: InMemorySpanExporter,
    logs: InMemoryLogExporter,
    providers: (SdkTracerProvider, SdkLoggerProvider),
}

impl Captured {
    fn new() -> Self {
        let spans = InMemorySpanExporter::default();
        let logs = InMemoryLogExporter::default();
        let resource = Resource::builder_empty()
            .with_service_name(telemetry::SERVICE_NAME)
            .build();
        let providers = (
            SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_simple_exporter(spans.clone())
                .build(),
            SdkLoggerProvider::builder()
                .with_resource(resource)
                .with_simple_exporter(logs.clone())
                .build(),
        );
        Self {
            spans,
            logs,
            providers,
        }
    }
}

fn demo_request(id: u8, trace_id: &str) -> Request {
    let mut headers = HeaderMap::new();
    headers.insert(
        "traceparent",
        HeaderValue::from_str(&format!("00-{trace_id}-{PARENT}-01")).unwrap(),
    );
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer synthetic"),
    );
    headers.insert("cookie", HeaderValue::from_static("demo=synthetic"));
    Request::create_with(
        &format!("/api/items/{id}?raw=synthetic"),
        "GET",
        json!({"synthetic_payload": true}),
        headers,
    )
}

fn attribute<'a>(span: &'a SpanData, name: &str) -> Option<&'a Value> {
    span.attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == name)
        .map(|attribute| &attribute.value)
}

#[tokio::test]
async fn real_handler_correlates_two_parent_traces_without_request_data() {
    let captured = Captured::new();
    let handler = app_handler(Some(&captured.providers));
    let (first, second) = tokio::join!(
        handler(demo_request(42, TRACE_A)),
        handler(demo_request(43, TRACE_B))
    );
    assert_eq!((first.status_code(), second.status_code()), (200, 200));

    let spans = captured.spans.get_finished_spans().unwrap();
    let logs = captured.logs.get_emitted_logs().unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(logs.len(), 2);
    for trace_id in [TRACE_A, TRACE_B] {
        let trace_id = TraceId::from_hex(trace_id).unwrap();
        let span = spans
            .iter()
            .find(|span| span.span_context.trace_id() == trace_id)
            .unwrap();
        assert_eq!(span.parent_span_id, SpanId::from_hex(PARENT).unwrap());
        assert_eq!(span.span_kind, SpanKind::Server);
        assert_eq!(span.name, "GET /api/items/{id}");
        assert_eq!(span.status, Status::Unset);
        assert_eq!(span.attributes.len(), 3);
        assert_eq!(
            attribute(span, "http.route"),
            Some(&Value::from("/api/items/{id}"))
        );
        assert_eq!(
            attribute(span, "http.request.method"),
            Some(&Value::from("GET"))
        );
        assert_eq!(
            attribute(span, "http.response.status_code"),
            Some(&Value::I64(200))
        );

        let log = logs
            .iter()
            .find(|log| {
                log.record
                    .trace_context()
                    .is_some_and(|context| context.trace_id == trace_id)
            })
            .unwrap();
        assert_eq!(
            log.record.trace_context().unwrap().span_id,
            span.span_context.span_id()
        );
        assert_eq!(log.record.body(), Some(&DEMO_MESSAGE.into()));
        assert_eq!(log.record.attributes_iter().count(), 0);
    }
}

#[tokio::test]
async fn real_handler_records_final_errors_and_ignores_unmatched_route_paths() {
    let captured = Captured::new();
    let handler = app_handler(Some(&captured.providers));
    let missing = handler(Request::create("/missing/local-id", "GET")).await;
    let options = handler(Request::create("/api/items/123", "OPTIONS")).await;
    let failure = handler(Request::create("/api/failure", "GET")).await;
    assert_eq!(
        (
            missing.status_code(),
            options.status_code(),
            failure.status_code()
        ),
        (404, 200, 500)
    );

    let spans = captured.spans.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 3);
    assert_eq!(
        attribute(&spans[0], "http.response.status_code"),
        Some(&Value::I64(404))
    );
    assert!(attribute(&spans[0], "http.route").is_none());
    assert_eq!(spans[0].status, Status::Unset);
    assert!(attribute(&spans[1], "http.route").is_none());
    assert_eq!(
        attribute(&spans[2], "http.response.status_code"),
        Some(&Value::I64(500))
    );
    assert_eq!(
        attribute(&spans[2], "error.type"),
        Some(&Value::from("500"))
    );
    assert_eq!(spans[2].status, Status::error(""));
}

#[tokio::test]
async fn missing_or_invalid_traceparent_starts_a_new_trace() {
    let captured = Captured::new();
    let handler = app_handler(Some(&captured.providers));
    let mut headers = HeaderMap::new();
    headers.insert("traceparent", HeaderValue::from_static("invalid"));
    handler(Request::create("/api/items/1", "GET")).await;
    handler(Request::create_with(
        "/api/items/2",
        "GET",
        json!({}),
        headers,
    ))
    .await;
    let spans = captured.spans.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 2);
    assert_ne!(
        spans[0].span_context.trace_id(),
        spans[1].span_context.trace_id()
    );
    assert!(
        spans
            .iter()
            .all(|span| span.span_context.is_valid() && span.parent_span_id == SpanId::INVALID)
    );
}

#[tokio::test]
async fn disabled_handler_still_responds_and_does_not_export() {
    let captured = Captured::new();
    let handler = app_handler(None);
    let response = handler(demo_request(42, TRACE_A)).await;
    assert_eq!(response.status_code(), 200);
    assert_eq!(response.content_string(), "Item found\n");
    assert!(captured.spans.get_finished_spans().unwrap().is_empty());
    assert!(captured.logs.get_emitted_logs().unwrap().is_empty());
}
