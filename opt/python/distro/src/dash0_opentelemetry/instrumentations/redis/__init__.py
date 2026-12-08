from typing import Any, Dict, List

from opentelemetry.trace.span import Span

from dash0_opentelemetry.instrumentations import AbstractInstrumentor
from dash0_opentelemetry.instrumentations.instrumentation_utils import (
    add_body_attribute,
    database_semconv_mode,
)
from dash0_opentelemetry.libs.general_utils import dash0_safe_execute


class RedisInstrumentor(AbstractInstrumentor):
    def __init__(self) -> None:
        super().__init__("redis")

    def assert_instrumented_package_importable(self) -> None:
        import redis  # noqa

    def install_instrumentation(self) -> None:
        from opentelemetry.instrumentation._semconv import _report_new
        from opentelemetry.instrumentation.redis import RedisInstrumentor

        from redis.connection import Connection

        def request_hook(
            span: Span, instance: Connection, args: List[Any], kwargs: Dict[Any, Any]
        ) -> None:
            with dash0_safe_execute("redis_request_hook"):
                if _report_new(database_semconv_mode()):
                    # The RedisInstrumentor sets db.query.text to the sanitized command,
                    # such as "SET ? ?". Record the values behind the placeholders.
                    for index, arg in enumerate(args[1:]):
                        add_body_attribute(span, arg, f"db.query.parameter.{index}")
                else:
                    # The old conventions have no parameter attributes, so db.statement
                    # carries the whole command instead of the sanitized one.
                    add_body_attribute(
                        span, " ".join(str(arg) for arg in args), "db.statement"
                    )

        def response_hook(span: Span, instance: Connection, response: Any) -> None:
            with dash0_safe_execute("redis_response_hook"):
                add_body_attribute(span, response, "db.response.body")

        RedisInstrumentor().instrument(
            request_hook=request_hook,
            response_hook=response_hook,
        )


instrumentor: AbstractInstrumentor = RedisInstrumentor()
