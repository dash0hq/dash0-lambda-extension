import sys
import unittest
from collections import namedtuple

from unittest import TestCase
from unittest.mock import patch, Mock

from opentelemetry.sdk.trace import SpanProcessor

from dash0_opentelemetry import init

VersionInfo = namedtuple("version_info", ["major", "minor", "micro", "releaselevel", "serial"])


class TestDistroInit(unittest.TestCase):
    def test_access_trace_providers(self):
        result = init()
        tracer_provider = result.get("tracer_provider")

        self.assertIsNotNone(tracer_provider)
        self.assertTrue(hasattr(tracer_provider, "force_flush"))
        self.assertTrue(hasattr(tracer_provider, "shutdown"))


class TestPythonVersionCheck(TestCase):
    @patch("sys.version_info", VersionInfo(3, 8, 0, "final", 0))
    def test_python_version_too_old(self):
        with self.assertLogs("dash0-opentelemetry", level="WARNING") as cm:
            result = init()

        self.assertEqual(result, {})
        self.assertIn(
            "Unsupported Python version 3.8; only Python 3.9 to 3.14 are supported.",
            cm.output[0],
        )

    @patch("sys.version_info", VersionInfo(3, 9, 0, "final", 0))
    def test_python_version_supported(self):
        with self.assertLogs("dash0-opentelemetry", level="DEBUG"):
            result = init()

        self.assertIsInstance(result, dict)

    @patch("sys.version_info", VersionInfo(3, 14, 0, "final", 0))
    def test_python_version_314_supported(self):
        with self.assertLogs("dash0-opentelemetry", level="DEBUG"):
            result = init()

        self.assertIsInstance(result, dict)

    @patch("sys.version_info", VersionInfo(3, 15, 0, "final", 0))
    def test_python_version_too_new(self):
        with self.assertLogs("dash0-opentelemetry", level="WARNING") as cm:
            result = init()

        self.assertEqual(result, {})
        self.assertIn(
            "Unsupported Python version 3.15; only Python 3.9 to 3.14 are supported.",
            cm.output[0],
        )


class TestLoggerOutput(TestCase):
    # The Lambda runtime installs its handler on the root logger before it imports
    # `otel_wrapper`; Dash0's messages must go through it to get the runtime's level,
    # timestamp and request id. A fresh interpreter, because conftest forces propagation.
    def test_messages_go_through_the_root_handler(self):
        import os
        import subprocess

        script = (
            "import logging, sys\n"
            "h = logging.StreamHandler(sys.stdout)\n"
            "h.setFormatter(logging.Formatter('RUNTIME [%(levelname)s] %(message)s'))\n"
            "logging.getLogger().addHandler(h)\n"
            "import dash0_opentelemetry\n"
        )
        result = subprocess.run(
            [sys.executable, "-c", script],
            env={
                **os.environ,
                "DASH0_SWITCH_OFF": "true",
                "DASH0_DISABLE_PYTHON_DEPENDENCY_CHECK": "true",
                "PYTHONPATH": os.pathsep.join(sys.path),
            },
            capture_output=True,
            text=True,
            check=True,
        )

        self.assertIn(
            "RUNTIME [INFO] Dash0 OpenTelemetry distribution disabled via the 'DASH0_SWITCH_OFF' environment variable",
            result.stdout,
        )
        self.assertNotIn("#DASH0#", result.stdout + result.stderr)
