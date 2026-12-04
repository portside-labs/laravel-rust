use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, Method};
use illuminate_http::server::Handler;
use illuminate_log::{Handler as LogHandler, Level, Log, LogRecord, Monolog};
use illuminate_routing::CurrentRoute;
use opentelemetry::logs::{LogRecord as _, Logger, Severity};
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer, TracerProvider};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{LogExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{
    BatchConfigBuilder as LogBatchConfigBuilder, BatchLogProcessor, SdkLogger, SdkLoggerProvider,
};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider};

pub(crate) const DEMO_MESSAGE: &str = "Processed an example item request";
pub(crate) const SERVICE_NAME: &str = "laravel-rust-observability";
pub(crate) const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);
const BATCH_INTERVAL: Duration = Duration::from_millis(200);
const QUEUE_SIZE: usize = 256;
const BATCH_SIZE: usize = 64;

pub(crate) fn providers(
    endpoint: &str,
) -> Result<(SdkTracerProvider, SdkLoggerProvider), Box<dyn Error + Send + Sync>> {
    let resource = Resource::builder_empty()
        .with_service_name(SERVICE_NAME)
        .build();
    let spans = SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{endpoint}/v1/traces"))
        .with_timeout(EXPORT_TIMEOUT)
        .build()?;
    let span_batch = BatchConfigBuilder::default()
        .with_scheduled_delay(BATCH_INTERVAL)
        .with_max_queue_size(QUEUE_SIZE)
        .with_max_export_batch_size(BATCH_SIZE)
        .build();
    let traces = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_span_processor(
            BatchSpanProcessor::builder(spans)
                .with_batch_config(span_batch)
                .build(),
        )
        .build();

    let logs = LogExporter::builder()
        .with_http()
        .with_endpoint(format!("{endpoint}/v1/logs"))
        .with_timeout(EXPORT_TIMEOUT)
        .build()?;
    let logs = SdkLoggerProvider::builder()
        .with_resource(resource)
        .with_log_processor(log_processor(logs))
        .build();
    Ok((traces, logs))
}

fn log_processor(exporter: LogExporter) -> BatchLogProcessor {
    let config = LogBatchConfigBuilder::default()
        .with_scheduled_delay(BATCH_INTERVAL)
        .with_max_queue_size(QUEUE_SIZE)
        .with_max_export_batch_size(BATCH_SIZE)
        .build();
    BatchLogProcessor::builder(exporter)
        .with_batch_config(config)
        .build()
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.to_str().ok()
    }

    fn keys(&self) -> Vec<&str> {
        self.0
            .keys()
            .map(http::header::HeaderName::as_str)
            .collect()
    }
}

pub(crate) fn trace_requests(handler: Handler, provider: &SdkTracerProvider) -> Handler {
    let tracer = provider.tracer("laravel-observability-example");
    Arc::new(move |request| {
        let handler = handler.clone();
        let tracer = tracer.clone();
        Box::pin(async move {
            let method = request.method();
            let method_attribute = standard_method(&method);
            let method_name = if method_attribute == "_OTHER" {
                "HTTP"
            } else {
                method_attribute
            };
            let parent = TraceContextPropagator::new()
                .extract_with_context(&Context::new(), &Headers(&request.headers()));
            let span = tracer
                .span_builder(method_name)
                .with_kind(SpanKind::Server)
                .with_attributes([KeyValue::new("http.request.method", method_attribute)])
                .start_with_context(&tracer, &parent);
            let context = parent.with_span(span);
            let response = handler(request.clone()).with_context(context.clone()).await;

            let span = context.span();
            let status = response.status_code();
            span.set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(status),
            ));
            if (500..600).contains(&status) {
                span.set_status(Status::error(""));
                span.set_attribute(KeyValue::new("error.type", status.to_string()));
            }
            // The router can synthesize an OPTIONS route from the raw URI.
            if method != Method::OPTIONS
                && let Some(route) = request.extension::<CurrentRoute>()
            {
                let route = format!("/{}", route.uri().trim_start_matches('/'));
                span.update_name(format!("{method_name} {route}"));
                span.set_attribute(KeyValue::new("http.route", route));
            }
            span.end();
            response
        })
    })
}

fn standard_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

pub(crate) fn install_log_channel(logger: SdkLogger) {
    Log::extend("example_otlp", move |_, _| {
        Ok(Monolog::new("example_otlp").with_handler(ExampleLogHandler(logger.clone())))
    });
}

struct ExampleLogHandler(SdkLogger);

impl LogHandler for ExampleLogHandler {
    fn is_handling(&self, level: Level) -> bool {
        level == Level::Info
    }

    fn handle(&self, record: &LogRecord) -> illuminate_support::Result<bool> {
        // The demo only exports its fixed event, keeping arbitrary messages and context local.
        if record.message == DEMO_MESSAGE {
            let mut log = self.0.create_log_record();
            log.set_body(DEMO_MESSAGE.into());
            log.set_severity_number(Severity::Info);
            log.set_severity_text("INFO");
            let context = Context::current();
            let span = context.span();
            let span_context = span.span_context();
            if span_context.is_valid() {
                log.set_trace_context(
                    span_context.trace_id(),
                    span_context.span_id(),
                    Some(span_context.trace_flags()),
                );
            }
            self.0.emit(log);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::logs::LoggerProvider;
    use opentelemetry_sdk::logs::InMemoryLogExporter;

    #[test]
    fn only_the_demo_event_is_exported_and_a_span_is_optional() {
        let exporter = InMemoryLogExporter::default();
        let provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let handler = ExampleLogHandler(provider.logger("test"));

        for message in ["an unrelated local message", DEMO_MESSAGE] {
            let record = LogRecord::new("test", Level::Info, message, Default::default());
            assert!(!handler.handle(&record).unwrap());
        }
        let logs = exporter.get_emitted_logs().unwrap();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].record.trace_context().is_none());
        assert_eq!(logs[0].record.body(), Some(&DEMO_MESSAGE.into()));
    }
}
