/*
 * Copyright 2026 Dash0 LTD
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *   http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
package io.dash0.javaagent.instrumentation.kafkaclients.v0_11;

import static org.assertj.core.api.Assertions.assertThat;

import io.opentelemetry.api.common.AttributeKey;
import io.opentelemetry.instrumentation.testing.junit.AgentInstrumentationExtension;
import io.opentelemetry.instrumentation.testing.junit.InstrumentationExtension;
import io.opentelemetry.sdk.trace.data.SpanData;
import java.util.Collections;
import java.util.Iterator;
import java.util.List;
import java.util.stream.Collectors;
import org.apache.kafka.clients.consumer.ConsumerRecord;
import org.apache.kafka.clients.consumer.ConsumerRecords;
import org.apache.kafka.common.TopicPartition;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.RegisterExtension;

/**
 * The payload wrappers capture the message only where upstream creates its own process span. A
 * framework that creates the process span itself, such as Kafka Streams, suppresses that through
 * KafkaClientsConsumerProcessTracing.processSpanSuppression().
 */
class PayloadTracingWrapTest {

  @RegisterExtension
  static final InstrumentationExtension testing = AgentInstrumentationExtension.create();

  private static final AttributeKey<String> PAYLOAD =
      AttributeKey.stringKey("messaging.message.payload");

  private static final TopicPartition PARTITION = new TopicPartition("topic", 0);

  private Object acquiredSuppression;

  @AfterEach
  void releaseSuppression() throws Exception {
    if (acquiredSuppression != null) {
      acquiredSuppression.getClass().getMethod("release").invoke(acquiredSuppression);
      acquiredSuppression = null;
    }
  }

  // The agent relocates ScopedThreadSuppression, so test code reaches it through reflection.
  private void suppressProcessSpans() throws Exception {
    Object suppression =
        Class.forName(
                "io.opentelemetry.javaagent.bootstrap.kafka.KafkaClientsConsumerProcessTracing")
            .getMethod("processSpanSuppression")
            .invoke(null);
    assertThat(suppression.getClass().getMethod("tryAcquire").invoke(suppression)).isEqualTo(true);
    acquiredSuppression = suppression;
  }

  private static ConsumerRecords<String, String> records() {
    List<ConsumerRecord<String, String>> records =
        Collections.singletonList(new ConsumerRecord<>("topic", 0, 0L, "key", "jane@example.com"));
    return new ConsumerRecords<>(Collections.singletonMap(PARTITION, records));
  }

  // Upstream starts each process span as a new trace from the record, so iterate at the root. The
  // marker span closes the run.
  private List<SpanData> iterate(Iterator<ConsumerRecord<String, String>> iterator, int traces) {
    while (iterator.hasNext()) {
      iterator.next();
    }
    testing.runWithSpan("marker", () -> {});
    return testing.waitForTraces(traces).stream()
        .flatMap(List::stream)
        .collect(Collectors.toList());
  }

  private static boolean capturedPayload(List<SpanData> spans) {
    return spans.stream()
        .anyMatch(span -> "jane@example.com".equals(span.getAttributes().get(PAYLOAD)));
  }

  @Test
  void capturesPayloadWhenProcessSpansAreEnabled() {
    assertThat(capturedPayload(iterate(records().iterator(), 2))).isTrue();
  }

  @Test
  void capturesPayloadFromRecordsPerPartition() {
    assertThat(capturedPayload(iterate(records().records(PARTITION).iterator(), 2))).isTrue();
  }

  @Test
  void leavesTheFrameworkSpanAloneWhenAFrameworkSuppressesProcessSpans() throws Exception {
    suppressProcessSpans();
    Iterator<ConsumerRecord<String, String>> iterator = records().iterator();
    // The framework's own process span is current while its listener reads the records.
    testing.runWithSpan(
        "framework process",
        () -> {
          while (iterator.hasNext()) {
            iterator.next();
          }
        });

    List<SpanData> spans = testing.waitForTraces(1).get(0);
    assertThat(spans).extracting(SpanData::getName).containsExactly("framework process");
    assertThat(capturedPayload(spans)).isFalse();
  }
}
