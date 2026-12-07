"""
Runs the layer's real entry path out of process, the way the Lambda runtime
does: `otel_wrapper.py` imports `dash0_opentelemetry`, which instruments the
handler named in ORIG_HANDLER. A fake extension receives the OTLP export.

Logging is left unconfigured in the child process, as on Lambda, so upstream
warnings reach stderr through Python's last-resort handler.
"""

import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

DISTRO_SRC = Path(__file__).resolve().parents[2]
WRAPPER_DIR = DISTRO_SRC.parents[1]  # opt/python, where otel_wrapper.py lives

METER_PROVIDER_WARNING = "MeterProvider was missing `force_flush` method"
INVOCATIONS = 3

SIMPLE_HANDLER = """
def handler(event, context):
    return {"statusCode": 200}
"""

# Registers its own SDK MeterProvider at import time, after the distro has
# loaded, as a function that records custom metrics would.
HANDLER_WITH_OWN_METER_PROVIDER = """
from opentelemetry import metrics
from opentelemetry.sdk.metrics import MeterProvider


class FunctionMeterProvider(MeterProvider):
    def force_flush(self, timeout_millis=10_000):
        print("FUNCTION_METER_PROVIDER_FLUSHED", flush=True)
        return super().force_flush(timeout_millis)


metrics.set_meter_provider(FunctionMeterProvider())


def handler(event, context):
    return {"statusCode": 200}
"""

# Registers a custom provider that cannot be flushed, so its metrics could be
# lost on a Lambda freeze. The upstream warning must still reach the user.
HANDLER_WITH_UNFLUSHABLE_METER_PROVIDER = """
from opentelemetry import metrics
from opentelemetry.metrics import NoOpMeter, MeterProvider


class UnflushableMeterProvider(MeterProvider):
    def get_meter(self, name, version=None, schema_url=None, attributes=None):
        return NoOpMeter(name)


metrics.set_meter_provider(UnflushableMeterProvider())


def handler(event, context):
    return {"statusCode": 200}
"""

INVOKE_SCRIPT = """
import otel_wrapper

class Context:
    function_name = "test-fn"
    invoked_function_arn = "arn:aws:lambda:eu-west-1:123456789012:function:test-fn"
    aws_request_id = "req"

for _ in range({count}):
    otel_wrapper.lambda_handler({{}}, Context())
print("INVOCATIONS_DONE")
"""


class _FakeExtensionHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.received_paths.append(self.path)
        self.send_response(200)
        self.end_headers()

    def log_message(self, *args):
        pass


def _run_invocations(tmp_path, count, handler_source=SIMPLE_HANDLER):
    """
    Invokes the handler `count` times in a child process and returns the
    completed process and the paths the fake extension received.
    """
    (tmp_path / "handler_module.py").write_text(handler_source)
    (tmp_path / "invoke.py").write_text(INVOKE_SCRIPT.format(count=count))

    server = ThreadingHTTPServer(("127.0.0.1", 0), _FakeExtensionHandler)
    server.received_paths = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        env = {
            "PATH": os.environ.get("PATH", ""),
            "PYTHONPATH": os.pathsep.join(
                [str(tmp_path), str(WRAPPER_DIR), str(DISTRO_SRC)]
            ),
            "ORIG_HANDLER": "handler_module.handler",
            "AWS_LAMBDA_FUNCTION_NAME": "test-fn",
            "DASH0_EXTENSION_ENDPOINT": f"http://127.0.0.1:{server.server_port}/v1/traces",
            # The dependency check reads a requirements.txt that only the
            # built layer places next to the package.
            "DASH0_DISABLE_PYTHON_DEPENDENCY_CHECK": "true",
        }
        result = subprocess.run(
            [sys.executable, str(tmp_path / "invoke.py")],
            cwd=tmp_path,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
    finally:
        server.shutdown()
        server.server_close()
    return result, server.received_paths


def test_invocations_log_no_meter_provider_warning(tmp_path):
    result, received_paths = _run_invocations(tmp_path, INVOCATIONS)

    # The handler ran through the instrumentation and its spans were flushed.
    assert "INVOCATIONS_DONE" in result.stdout, result.stderr
    assert received_paths.count("/v1/traces") >= INVOCATIONS, received_paths

    warnings = result.stderr.count(METER_PROVIDER_WARNING)
    assert warnings == 0, (
        f"{warnings} '{METER_PROVIDER_WARNING}' warnings in {INVOCATIONS} "
        f"invocations. stderr:\n{result.stderr}"
    )


def test_invocations_flush_the_meter_provider_registered_by_the_function(tmp_path):
    result, _ = _run_invocations(
        tmp_path, INVOCATIONS, handler_source=HANDLER_WITH_OWN_METER_PROVIDER
    )

    assert "INVOCATIONS_DONE" in result.stdout, result.stderr
    flushes = result.stdout.count("FUNCTION_METER_PROVIDER_FLUSHED")
    assert flushes == INVOCATIONS, (
        f"{flushes} flushes in {INVOCATIONS} invocations. "
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )
    assert METER_PROVIDER_WARNING not in result.stderr, result.stderr


def test_invocations_warn_when_the_function_registers_an_unflushable_meter_provider(
    tmp_path,
):
    result, _ = _run_invocations(
        tmp_path, INVOCATIONS, handler_source=HANDLER_WITH_UNFLUSHABLE_METER_PROVIDER
    )

    assert "INVOCATIONS_DONE" in result.stdout, result.stderr
    warnings = result.stderr.count(METER_PROVIDER_WARNING)
    assert warnings == INVOCATIONS, (
        f"{warnings} '{METER_PROVIDER_WARNING}' warnings in {INVOCATIONS} "
        f"invocations. stderr:\n{result.stderr}"
    )
