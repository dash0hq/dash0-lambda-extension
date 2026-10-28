#!/bin/bash

# The wrapper and extension run in separate processes. Both must agree that
# this is the ZIP adapter before treating the handler as a startup script.
detect_web_adapter() {
  unset _DASH0_WEB_ADAPTER
  if [[ -x /opt/extensions/lambda-adapter && -x /opt/bootstrap ]]; then
    export _DASH0_WEB_ADAPTER=true
  fi
}

setup_otel_env() {
  export AWS_LAMBDA_RUNTIME_API="127.0.0.1:9009"

  detect_web_adapter
  if [[ "${_DASH0_WEB_ADAPTER:-}" == true ]]; then
    # The adapter also forwards Lambda's X-Ray header. It must not override
    # the handler's traceparent on the HTTP server span.
    export OTEL_PROPAGATORS="${OTEL_PROPAGATORS:-tracecontext,baggage}"
    # A web server has no Lambda handler exit hook to flush the span batch.
    export OTEL_BSP_SCHEDULE_DELAY="${OTEL_BSP_SCHEDULE_DELAY:-5}"
  fi

  LAMBDA_RESOURCE_ATTRIBUTES="cloud.region=$AWS_REGION,cloud.provider=aws,cloud.platform=aws_lambda,faas.name=$AWS_LAMBDA_FUNCTION_NAME,faas.version=$AWS_LAMBDA_FUNCTION_VERSION,faas.instance=$AWS_LAMBDA_LOG_STREAM_NAME";

  # Add extension git hash if the file was baked in at build time
  if [[ -f /opt/dash0_git_hash ]]; then
    LAMBDA_RESOURCE_ATTRIBUTES="$LAMBDA_RESOURCE_ATTRIBUTES,faas.extension.git_hash=$(cat /opt/dash0_git_hash)"
  fi

  if [ -z "${OTEL_RESOURCE_ATTRIBUTES}" ]; then
      export OTEL_RESOURCE_ATTRIBUTES=$LAMBDA_RESOURCE_ATTRIBUTES;
  else
      export OTEL_RESOURCE_ATTRIBUTES="$LAMBDA_RESOURCE_ATTRIBUTES,$OTEL_RESOURCE_ATTRIBUTES";
  fi

  if [ -z "${OTEL_SERVICE_NAME}" ]; then
      export OTEL_SERVICE_NAME=$AWS_LAMBDA_FUNCTION_NAME;
  fi

  if [[ -z "$OTEL_PROPAGATORS" ]]; then
    export OTEL_PROPAGATORS="tracecontext,baggage,xray-lambda"
  fi

  if [[ -z "$OTEL_TRACES_SAMPLER" ]]; then
    export OTEL_TRACES_SAMPLER="always_on"
  fi

  if [[ -z "$ENABLE_KINESIS_INSTRUMENTATION" ]]; then
    export ENABLE_KINESIS_INSTRUMENTATION="true"
  fi

  map_masking_env
  setup_log_tee
}

start_runtime() {
  if [[ "${_DASH0_WEB_ADAPTER:-}" == true ]]; then
    exec /opt/bootstrap "$@"
  fi
  exec "$@"
}

# DASH0_NEXT log tee: send the runtime's log channels through the extension, which forwards
# every byte to the originals and keeps a copy. Runs only when the extension created the FIFOs
# and its process holds them (the ready file holds its PID, which a stale file may name for an
# unrelated process); otherwise the runtime keeps its channels untouched. The originals must be
# pipes, which the extension can reopen through /proc/<pid>/fd: runtime.pid names the fds they
# were copied to ("<pid> <stdout fd> <stderr fd> [<log fd>]"). The extension answers on the ack
# FIFO once it holds them all, and only then are the channels redirected and the copies closed,
# so the runtime and its children keep no descriptor of the originals. Nothing is redirected
# unless every step worked.
setup_log_tee() {
  local dir="${_DASH0_LOG_TEE_DIR:-/tmp/dash0-log-tee}" pid f held="" answer=""
  local out="" err="" tl="" out_fifo="" err_fifo="" tl_fifo="" ack=""
  pid="$(cat "$dir/ready" 2>/dev/null)" || return 0
  [[ "$pid" =~ ^[0-9]+$ && -p "$dir/tl" && -p "$dir/out" && -p "$dir/err" && -p "$dir/ack" ]] || return 0
  for f in "/proc/$pid/fd/"*; do
    if [[ "$f" -ef "$dir/out" ]]; then held=1; break; fi
  done
  [[ -n "$held" && -p "/proc/$$/fd/1" && -p "/proc/$$/fd/2" ]] || return 0
  local log_fd="${_LAMBDA_TELEMETRY_LOG_FD-}"
  if [[ ! "$log_fd" =~ ^[0-9]+$ ]] || [[ ! -e "/proc/$$/fd/$log_fd" ]]; then
    log_fd=""
  elif ((log_fd <= 2)) || [[ ! -p "/proc/$$/fd/$log_fd" ]]; then
    # A standard fd: redirecting it would close the runtime's stdin, stdout or stderr.
    return 0
  fi
  # Each open on its own, so that a failure closes exactly what is open. Read-write opens of a
  # FIFO never block, even if the extension stops reading.
  if exec {out_fifo}<>"$dir/out" && exec {err_fifo}<>"$dir/err" && exec {ack}<>"$dir/ack" &&
    { [[ -z "$log_fd" ]] || exec {tl_fifo}<>"$dir/tl"; } &&
    # A FIFO removed in the meantime turns into a regular file.
    [[ -p "/proc/$$/fd/$out_fifo" && -p "/proc/$$/fd/$err_fifo" ]] &&
    { [[ -z "$log_fd" ]] || [[ -p "/proc/$$/fd/$tl_fifo" ]]; } &&
    exec {out}>&1 && exec {err}>&2 && { [[ -z "$log_fd" ]] || exec {tl}>&"$log_fd"; } &&
    # The wrapper execs the runtime, so this PID stays the runtime's.
    { echo "$$ $out $err $tl" > "$dir/runtime.pid.tmp" && mv "$dir/runtime.pid.tmp" "$dir/runtime.pid"; } 2>/dev/null &&
    read -r -t 2 answer <&"$ack" && [[ "$answer" == ok ]]; then
    exec 1>&"$out_fifo" 2>&"$err_fifo"
    if [[ -n "$log_fd" ]]; then
      eval "exec ${log_fd}>&-"
      export _LAMBDA_TELEMETRY_LOG_FD="$tl_fifo"
      tl_fifo=""
    fi
  fi
  for f in out err tl out_fifo err_fifo tl_fifo ack; do
    if [[ -n "${!f}" ]]; then eval "exec ${!f}>&-"; fi
  done
  return 0
}

# Default secret-masking patterns. Must match DEFAULT_MASKING_PATTERNS in src/otlp/masking.rs.
DASH0_DEFAULT_MASK_RULES='[".*pass.*",".*key.*",".*secret.*",".*credential.*",".*passphrase.*",".*token.*",".*signature.*",".*authorization.*",".*cookie.*"]'

# The Node and Python distros mask payloads with Lumigo's core libraries, which only read
# LUMIGO_SECRET_MASKING_REGEX*, once, when they are first loaded. Map the documented
# DASH0_MASK_* variables onto them here, before the runtime starts. A DASH0_MASK_* value
# overrides its LUMIGO_* counterpart; LUMIGO_* still works on its own for backwards
# compatibility. Values (a JSON array of regexes, or "all") are passed through verbatim.
# Any other value, including malformed JSON such as '[null]' or '["a",]', is ignored with a
# warning, so that it falls back to DASH0_MASK_RULES or the defaults, as in the Rust
# extension, rather than to the Lumigo libraries' own built-in defaults.
is_valid_mask_value() {
  # A JSON array of strings is a regular language, so it can be validated exactly here.
  local string='"([^"\\]|\\.)*"'
  local array="^[[:space:]]*\[[[:space:]]*(${string}[[:space:]]*(,[[:space:]]*${string}[[:space:]]*)*)?\][[:space:]]*$"
  [[ "$1" == "all" || "$1" =~ $array ]]
}

valid_mask_value_of() {
  local name="$1"
  if [[ -z "${!name}" ]]; then
    return 1
  fi
  if ! is_valid_mask_value "${!name}"; then
    echo "[dash0] Ignoring $name: expected a JSON array of regular expressions or \"all\"" >&2
    return 1
  fi
}

LUMIGO_MASK_VARS=(
  LUMIGO_SECRET_MASKING_REGEX
  LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES
  LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES
  LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_HEADERS
  LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_HEADERS
  LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS
  LUMIGO_SECRET_MASKING_REGEX_ENVIRONMENT
)

# Same truthy values as payload_masking::rules() in src/otlp/payload_masking.rs.
masks_in_extension() {
  case "$DASH0_MASK_IN_EXTENSION" in
    1 | [Tt][Rr][Uu][Ee] | [Yy] | [Yy][Ee][Ss]) return 0 ;;
    *) return 1 ;;
  esac
}

map_masking_env() {
  # The extension masks at export time, so the distros must not: '[]' means "no rules" to both
  # Lumigo libraries (unset would fall back to their own defaults), and they still truncate.
  # This also overrides any LUMIGO_* masking variable the user set.
  if masks_in_extension; then
    local var
    for var in "${LUMIGO_MASK_VARS[@]}"; do
      export "$var=[]"
    done
    return
  fi

  if valid_mask_value_of DASH0_MASK_RULES; then
    export LUMIGO_SECRET_MASKING_REGEX="$DASH0_MASK_RULES"
  elif [[ -z "$LUMIGO_SECRET_MASKING_REGEX" && -z "$LUMIGO_BLACKLIST_REGEX" ]]; then
    export LUMIGO_SECRET_MASKING_REGEX="$DASH0_DEFAULT_MASK_RULES"
  fi

  local mapping dash0_var lumigo_var
  for mapping in \
    DASH0_MASK_REQUEST_BODY:LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES \
    DASH0_MASK_RESPONSE_BODY:LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES \
    DASH0_MASK_REQUEST_HEADERS:LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_HEADERS \
    DASH0_MASK_RESPONSE_HEADERS:LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_HEADERS \
    DASH0_MASK_QUERY_PARAMS:LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS \
    DASH0_MASK_ENV_VARS:LUMIGO_SECRET_MASKING_REGEX_ENVIRONMENT; do
    dash0_var="${mapping%%:*}"
    lumigo_var="${mapping#*:}"
    if valid_mask_value_of "$dash0_var"; then
      export "$lumigo_var=${!dash0_var}"
    fi
  done
}

write_env_vars() {
  env -0 2>/dev/null | {
    echo -n "{"
    first=true
    while IFS= read -r -d '' entry; do
      [ -z "$entry" ] && continue
      key="${entry%%=*}"
      value="${entry#*=}"
      key="${key//\\/\\\\}"
      key="${key//\"/\\\"}"
      value="${value//\\/\\\\}"
      value="${value//\"/\\\"}"
      value="${value//$'\n'/\\n}"
      value="${value//$'\t'/\\t}"
      value="${value//$'\r'/\\r}"
      if [ "$first" = true ]; then first=false; else echo -n ","; fi
      echo -n "\"$key\":\"$value\""
    done
    echo -n "}"
  } > /tmp/dash0_env_vars 2>/dev/null || true
}
