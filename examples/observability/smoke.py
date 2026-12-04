"""Check the loopback-only stack and clean up the containers owned by this run."""

import base64
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parent
BINARY = ROOT / "target/debug/laravel-observability-example"
HOST = "127.0.0.1"
MESSAGE = b"Processed an example item request"
PROJECT = f"laravel-rust-observability-smoke-{os.getpid()}"
COMPOSE = [
    "docker", "compose", "--env-file", os.devnull, "--project-name", PROJECT,
    "--file", str(ROOT / "compose.yaml"),
]
OPENER = build_opener(ProxyHandler({}))


def free_ports(count):
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in listeners:
            listener.bind((HOST, 0))
        return [listener.getsockname()[1] for listener in listeners]


def get(port, path, headers=None):
    request = Request(f"http://{HOST}:{port}{path}", headers=headers or {})
    with OPENER.open(request, timeout=2) as response:
        if response.geturl() != request.full_url:
            raise RuntimeError(f"Unexpected redirect for the example HTTP request to {path}")
        return response.read(1024 * 1024)


def wait_for(description, condition, seconds=35):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if condition():
                return
        except (URLError, TimeoutError, ConnectionError):
            pass
        time.sleep(0.5)
    raise RuntimeError(f"Timed out waiting for {description}")


def compose(*args, timeout=30, capture=False):
    try:
        return subprocess.run(
            [*COMPOSE, *args], check=True, timeout=timeout, text=True,
            stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).stdout
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        raise RuntimeError(f"Compose {args[0]} failed") from error


def port_ready(port):
    with socket.create_connection((HOST, port), timeout=1):
        return True


def collector_ready():
    try:
        get(COLLECTOR, "/v1/traces")
    except HTTPError as error:
        return error.code == 405
    return False


@contextmanager
def app(enabled):
    args = [str(BINARY), "--port", str(APP)]
    if enabled:
        args.extend(["--otel", "--otlp-port", str(COLLECTOR)])
    with tempfile.TemporaryFile() as local_log:
        process = subprocess.Popen(args, env={}, stdout=subprocess.DEVNULL, stderr=local_log)
        try:
            wait_for("the example app to start", lambda: port_ready(APP), seconds=8)
            yield
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGINT)
            try:
                exit_status = process.wait(timeout=9)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)
                raise RuntimeError("Timed out waiting for the example app to shut down") from None
            if exit_status != 0:
                raise RuntimeError(f"The example app exited with status {exit_status}")
        local_log.seek(0)
        if not any(MESSAGE in line for line in local_log):
            raise RuntimeError("The local log channel did not emit the example event")


def sample_request():
    trace = secrets.token_hex(16)
    parent = secrets.token_hex(8)
    body = get(APP, "/api/items/42", {"traceparent": f"00-{trace}-{parent}-01"})
    if body != b"Item found\n":
        raise RuntimeError("The example endpoint returned an unexpected response")
    return trace


def has_trace(port, prefix, trace):
    payload = get(port, f"{prefix}/api/traces/{trace}", {"Accept": "application/json"})
    encoded_id = base64.b64encode(bytes.fromhex(trace))
    return (trace.encode() in payload or encoded_id in payload) and b"GET /api/items/{id}" in payload


def has_log(port, prefix, trace, template=None):
    selector = 'service_name="laravel-rust-observability"'
    expression = template or '{${__tags}} | trace_id="${__trace.traceId}"'
    expression = expression.replace("${__tags}", selector).replace("${__trace.traceId}", trace)
    query = urlencode({
        "query": expression,
        "start": time.time_ns() - 120_000_000_000,
        "limit": 5,
    })
    result = json.loads(get(port, f"{prefix}/loki/api/v1/query_range?{query}"))
    return any(
        line[1].encode() == MESSAGE
        for stream in result["data"]["result"] for line in stream["values"]
    )


def check_grafana(trace):
    get(GRAFANA, "/explore")
    for plugin in ("loki", "tempo"):
        settings = json.loads(get(GRAFANA, f"/api/plugins/{plugin}/settings"))
        if settings.get("signature") != "valid":
            raise RuntimeError(f"Grafana did not verify the {plugin} data source signature")
    metrics = get(GRAFANA, "/metrics").splitlines()
    if b'grafana_feature_toggles_info{name="zanzana"} 0' not in metrics:
        raise RuntimeError("Grafana's Zanzana feature must be disabled for this example")
    tempo = json.loads(get(GRAFANA, "/api/datasources/uid/example-tempo"))["jsonData"]
    loki = json.loads(get(GRAFANA, "/api/datasources/uid/example-loki"))["jsonData"]
    links = tempo["tracesToLogsV2"]
    field = loki["derivedFields"][0]
    if (
        links["datasourceUid"] != "example-loki"
        or links["tags"] != [{"key": "service.name", "value": "service_name"}]
        or links["query"] != '{${__tags}} | trace_id="${__trace.traceId}"'
    ):
        raise RuntimeError("Unexpected Grafana Tempo-to-Loki link configuration")
    if (
        field["datasourceUid"] != "example-tempo"
        or field["matcherType"] != "label"
        or field["matcherRegex"] != "^trace_id$"
        or field["url"] != "${__value.raw}"
    ):
        raise RuntimeError("Unexpected Grafana Loki-to-Tempo link configuration")
    if not has_trace(GRAFANA, "/api/datasources/proxy/uid/example-tempo", trace):
        raise RuntimeError("The Grafana Tempo proxy query failed")
    if not has_log(GRAFANA, "/api/datasources/proxy/uid/example-loki", trace, links["query"]):
        raise RuntimeError("The Grafana Loki proxy query failed")


def smoke():
    wait_for("the Collector to become ready", collector_ready)
    wait_for("Tempo to become ready", lambda: get(TEMPO, "/ready"))
    wait_for("Loki to become ready", lambda: get(LOKI, "/ready"))
    wait_for("Grafana to become ready", lambda: get(GRAFANA, "/api/health"))

    with app(enabled=False):
        disabled = sample_request()
    try:
        get(TEMPO, f"/api/traces/{disabled}")
    except HTTPError as error:
        if error.code != 404:
            raise
    else:
        raise RuntimeError("The example exported a trace with telemetry disabled")
    print("Verified HTTP responses and local logs with telemetry disabled", flush=True)

    with app(enabled=True):
        first = sample_request()
        wait_for("the trace in Tempo", lambda: has_trace(TEMPO, "", first))
        wait_for("the log in Loki", lambda: has_log(LOKI, "", first))
        check_grafana(first)
        last = sample_request()
    wait_for("the trace flushed on shutdown", lambda: has_trace(TEMPO, "", last))
    wait_for("the log flushed on shutdown", lambda: has_log(LOKI, "", last))
    print("Verified trace and log correlation, Grafana access and links, and shutdown flushing", flush=True)

    compose("stop", "--timeout", "4", "collector")
    with app(enabled=True):
        sample_request()
    print("Verified HTTP responses and local logs while the Collector was stopped", flush=True)


def interrupt(_signum, _frame):
    raise KeyboardInterrupt


def main():
    global APP, GRAFANA, LOKI, TEMPO, COLLECTOR
    if not BINARY.is_file():
        raise RuntimeError("Build the example with cargo build --locked first")
    APP, GRAFANA, LOKI, TEMPO, COLLECTOR = free_ports(5)
    os.environ["LARAVEL_OBS_GRAFANA_PORT"] = str(GRAFANA)
    os.environ["LARAVEL_OBS_LOKI_PORT"] = str(LOKI)
    os.environ["LARAVEL_OBS_TEMPO_PORT"] = str(TEMPO)
    os.environ["LARAVEL_OBS_OTLP_PORT"] = str(COLLECTOR)
    os.environ["LARAVEL_OBS_GRAFANA_ROLE"] = "Editor"
    if compose("ps", "--all", "--quiet", capture=True).strip():
        raise RuntimeError("Example containers already exist for this project name")
    try:
        compose("up", "--build", "--detach", timeout=240)
        smoke()
    except (RuntimeError, URLError, TimeoutError, ConnectionError):
        try:
            states = compose("ps", "--all", "--format", "{{.Service}} {{.State}}", capture=True)
            print(states.strip(), file=sys.stderr)
        except RuntimeError:
            pass
        raise
    finally:
        compose("down", "--timeout", "4")
        if compose("ps", "--all", "--quiet", capture=True).strip():
            raise RuntimeError("Some example containers are still present")
        print("Example containers remaining: 0", flush=True)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    try:
        main()
    except (RuntimeError, URLError, TimeoutError, ConnectionError) as error:
        print(f"Smoke test failed: {error}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        sys.exit(130)
