from collections.abc import Mapping, Sequence
from typing import Any, Dict

import wrapt
from opentelemetry import trace
from opentelemetry.instrumentation._semconv import (
    _report_new,
    _report_old,
    _StabilityMode,
)
from opentelemetry.instrumentation.dbapi import CursorTracer
from opentelemetry.instrumentation.utils import is_instrumentation_enabled

from dash0_opentelemetry.instrumentations.instrumentation_utils import (
    database_semconv_mode,
)
from dash0_opentelemetry.libs.general_utils import dash0_safe_execute

_installed = False


def query_parameter_attributes(
    parameters: Any, mode: _StabilityMode, is_batch: bool
) -> Dict[str, str]:
    """The query parameter attributes as opentelemetry-instrumentation-dbapi 0.67b1 sets them.

    The new conventions record one db.query.parameter.<key> per parameter: named parameters
    by name, positional ones by their 0-based index, never for batch operations. The old
    conventions record all parameters as one db.statement.parameters string.
    """
    attributes: Dict[str, str] = {}
    if _report_old(mode):
        attributes["db.statement.parameters"] = str(parameters)
    if not _report_new(mode) or is_batch or parameters is None:
        return attributes
    if isinstance(parameters, Mapping):
        items = parameters.items()
    elif isinstance(parameters, (str, bytes, bytearray)):
        return attributes
    elif isinstance(parameters, Sequence):
        items = enumerate(parameters)
    else:
        return attributes
    for key, value in items:
        attributes[f"db.query.parameter.{key}"] = str(value)
    return attributes


def capture_query_parameters() -> None:
    """Records the query parameters on every DB-API span (psycopg, psycopg2, pymysql)."""
    global _installed
    if _installed:
        return
    _installed = True

    def traced_execution(wrapped, instance, args, kwargs):  # type: ignore
        # args: (cursor, query_method, *query_args); the parameters are query_args[1]
        if len(args) < 4 or not is_instrumentation_enabled():
            return wrapped(*args, **kwargs)
        cursor, query_method, *query_args = args
        is_batch = getattr(query_method, "__name__", None) == "executemany"

        # The DB span is the current span when traced_execution calls query_method.
        def query_method_with_parameters(*method_args, **method_kwargs):  # type: ignore
            with dash0_safe_execute("set db query parameters"):
                span = trace.get_current_span()
                if span.is_recording():
                    span.set_attributes(
                        query_parameter_attributes(
                            query_args[1], database_semconv_mode(), is_batch
                        )
                    )
            return query_method(*method_args, **method_kwargs)

        return wrapped(cursor, query_method_with_parameters, *query_args, **kwargs)

    wrapt.wrap_function_wrapper(CursorTracer, "traced_execution", traced_execution)
    wrapt.wrap_function_wrapper(
        CursorTracer, "traced_execution_async", traced_execution
    )
