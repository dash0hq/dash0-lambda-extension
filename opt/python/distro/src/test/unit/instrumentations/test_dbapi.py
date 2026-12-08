import sqlite3

import pytest
from opentelemetry.instrumentation import dbapi
from opentelemetry.instrumentation._semconv import (
    _OpenTelemetrySemanticConventionStability,
)
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import (
    InMemorySpanExporter,
)

from dash0_opentelemetry.instrumentations.shared import dbapi as dash0_dbapi


@pytest.fixture
def run_queries(monkeypatch):
    def run(opt_in, queries):
        if opt_in is None:
            monkeypatch.delenv("OTEL_SEMCONV_STABILITY_OPT_IN", raising=False)
        else:
            monkeypatch.setenv("OTEL_SEMCONV_STABILITY_OPT_IN", opt_in)
        # The upstream instrumentations read the opt-in once per process.
        _OpenTelemetrySemanticConventionStability._initialized = False
        dash0_dbapi.capture_query_parameters()
        exporter = InMemorySpanExporter()
        provider = TracerProvider()
        provider.add_span_processor(SimpleSpanProcessor(exporter))
        dbapi.wrap_connect(
            "test", sqlite3, "connect", "sqlite", tracer_provider=provider
        )
        try:
            connection = sqlite3.connect(":memory:")
            cursor = connection.cursor()
            cursor.execute("CREATE TABLE entries (id TEXT, note TEXT)")
            for method, query, parameters in queries:
                getattr(cursor, method)(query, parameters)
        finally:
            dbapi.unwrap_connect(sqlite3, "connect")
        return [dict(span.attributes) for span in exporter.get_finished_spans()[1:]]

    yield run
    # Later tests read the opt-in again, from the environment monkeypatch restores.
    _OpenTelemetrySemanticConventionStability._initialized = False


def parameter_attributes(attributes):
    return {
        key: value
        for key, value in attributes.items()
        if key.startswith("db.query.parameter.") or key == "db.statement.parameters"
    }


def test_new_conventions_record_each_positional_parameter(run_queries):
    [span] = run_queries(
        "database",
        [("execute", "INSERT INTO entries VALUES (?, ?)", ("a-1", 0))],
    )
    assert parameter_attributes(span) == {
        "db.query.parameter.0": "a-1",
        "db.query.parameter.1": "0",
    }
    assert span["db.query.text"] == "INSERT INTO entries VALUES (?, ?)"


def test_new_conventions_key_named_parameters_by_name(run_queries):
    [span] = run_queries(
        "database",
        [
            (
                "execute",
                "SELECT * FROM entries WHERE id = :id",
                {"id": "a-1"},
            )
        ],
    )
    assert parameter_attributes(span) == {"db.query.parameter.id": "a-1"}


def test_new_conventions_skip_batch_parameters(run_queries):
    [span] = run_queries(
        "database",
        [("executemany", "INSERT INTO entries VALUES (?, ?)", [("a", "1"), ("b", "2")])],
    )
    assert parameter_attributes(span) == {}


def test_old_conventions_keep_one_parameters_string(run_queries):
    [span] = run_queries(
        None,
        [("execute", "INSERT INTO entries VALUES (?, ?)", ("a-1", 0))],
    )
    assert parameter_attributes(span) == {"db.statement.parameters": "('a-1', 0)"}
    assert span["db.statement"] == "INSERT INTO entries VALUES (?, ?)"


def test_dup_records_both(run_queries):
    [span] = run_queries(
        "database/dup",
        [("execute", "INSERT INTO entries VALUES (?, ?)", ("a-1", 0))],
    )
    assert parameter_attributes(span) == {
        "db.statement.parameters": "('a-1', 0)",
        "db.query.parameter.0": "a-1",
        "db.query.parameter.1": "0",
    }
