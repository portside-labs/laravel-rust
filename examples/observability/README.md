# Log and trace correlation in Laravel Rust

This example sends the server span for `GET /api/items/{id}` and a Laravel `Log::info` event to the OpenTelemetry Collector. The Collector routes traces to Tempo and logs to Loki. Grafana Explore lets you correlate both signals by `trace_id`.

The example is a standalone Cargo project that uses Laravel Rust's public Illuminate HTTP, routing, and logging components directly. It honors a valid incoming `traceparent` and measures the request until the HTTP handler returns a response. The `http.route` attribute contains the registered route template. The span records the HTTP method, route template, and status code. Only the fixed demo message is exported as an OTLP log.

## Run the example

You need Rust 1.89 or later and Docker Compose v2 with BuildKit on a Linux AMD64 or ARM64 Docker engine. Docker Desktop can provide the Linux engine. Run these commands from the repository root.

```sh
cd examples/observability
cargo build --locked
LARAVEL_OBS_GRAFANA_ROLE=Editor docker compose --env-file /dev/null up --build -d
cargo run --locked -- --otel
```

Compose publishes ports on `127.0.0.1` only. The app uses `18080`, Grafana uses `13000`, Loki uses `13100`, Tempo uses `13200`, and the Collector accepts OTLP/HTTP on `14318`. The default anonymous Grafana role is `Viewer`. The command above selects `Editor` so you can open Explore in this local example. Omit `--otel` to run the app with its normal HTTP responses and standard error logging.

Pass `--port` to the app if its default port is in use. To change the Collector port, set `LARAVEL_OBS_OTLP_PORT` in Compose and pass the same value to the app with `--otlp-port`. Set the other published Compose ports with `LARAVEL_OBS_GRAFANA_PORT`, `LARAVEL_OBS_LOKI_PORT`, or `LARAVEL_OBS_TEMPO_PORT`.

Use synthetic data in this local stack. The containers drop all Linux capabilities and run with `no-new-privileges`. The mounted Grafana configuration disables the experimental Zanzana authorization service and automatic preinstallation of optional plugins. Review image advisories and configure authentication and TLS before using the stack with live data.

The first build downloads a pinned Grafana slim development image and two data source plugins from Grafana's public endpoints. BuildKit verifies the plugin archive checksums before extraction, and Grafana validates their signatures at startup. The Loki archive is pinned to a Grafana source revision. The Tempo server also uses an official development image pinned by digest, with its image signature and build provenance verified. [Grafana plugin signatures](https://grafana.com/docs/grafana/latest/administration/plugin-management/plugin-sign/) · [Tempo image verification](https://grafana.com/docs/tempo/latest/operations/verify-container-images/)

## Find the span and log for a request

Send one test request from another terminal.

```sh
curl -fsS --max-time 3 \
  -H 'traceparent: 00-11111111111111111111111111111111-aaaaaaaaaaaaaaaa-01' \
  http://127.0.0.1:18080/api/items/42
```

1. In Grafana Explore, select the Tempo data source and look up trace ID `11111111111111111111111111111111`. The span is named `GET /api/items/{id}`.
2. Open **Logs for this span** to find the corresponding Loki log. Use the LogQL below to query Loki directly.
3. Select **Trace ID** in the Loki log details to return to the same trace in Tempo.

```logql
{service_name="laravel-rust-observability"} | trace_id="11111111111111111111111111111111"
```

To stop the example, press `Ctrl+C` in the app terminal, then run the command below from the example directory. The example stores data in size-limited temporary filesystems that are discarded when the containers stop.

```sh
docker compose --env-file /dev/null down --timeout 4
```

## Verify locally

```sh
cargo fmt --check
cargo clippy --locked --all-targets
cargo test --locked
python3 smoke.py
```

`smoke.py` uses available loopback ports and a dedicated Compose project. It checks trace and log correlation, Grafana Explore access, both data source signatures, proxy queries and link settings, flushing on graceful shutdown, and app responses when the Collector is down. The script removes its project's containers on success, failure, or interruption and checks the remaining container count.

Each signal has a queue limit of 256 records and a batch size of 64. The export timeout is two seconds. A full queue can drop new records destined for OTLP. Standard error logging remains available.
