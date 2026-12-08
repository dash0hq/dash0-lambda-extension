from typing import Union

from opentelemetry.instrumentation._semconv import (
    _OpenTelemetrySemanticConventionStability,
    _OpenTelemetryStabilitySignalType,
    _StabilityMode,
)
from opentelemetry.trace.span import Span

from dash0_opentelemetry.libs.general_utils import dash0_safe_execute

PAYLOAD_MAX_SIZE = 4 * 1024


def database_semconv_mode() -> _StabilityMode:
    """The database conventions the upstream instrumentations emit (OTEL_SEMCONV_STABILITY_OPT_IN)."""
    _OpenTelemetrySemanticConventionStability._initialize()
    return _OpenTelemetrySemanticConventionStability._get_opentelemetry_stability_opt_in_mode(
        _OpenTelemetryStabilitySignalType.DATABASE
    )


def add_body_attribute(
    span: Span, body: Union[str, bytes, None], attr_name: str
) -> None:
    with dash0_safe_execute(f"set body attribute ({attr_name})"):
        if isinstance(body, str):
            value = body[:PAYLOAD_MAX_SIZE]
        elif isinstance(body, bytes):
            try:
                value = body.decode("utf-8")[:PAYLOAD_MAX_SIZE]
            except UnicodeDecodeError:
                value = "0x" + body.hex()[:PAYLOAD_MAX_SIZE]
        else:
            value = str(body)

        span.set_attribute(attr_name, value)
