#!/usr/bin/env bash
#
# Tests for opt/shared.sh, which every language wrapper sources before the runtime starts.
#
# Covers the resource attributes setup_otel_env puts in OTEL_RESOURCE_ATTRIBUTES, and
# map_masking_env: mapping the documented DASH0_MASK_* variables onto the
# LUMIGO_SECRET_MASKING_REGEX* variables read by the Node and Python distros. Whether the
# mapped values then mask what each distro captures is tested in that distro's own suite
# (e.g. opt/node/test/masking-env.test.ts).
#
# Usage: bash opt/test/shared.test.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_SH="$SCRIPT_DIR/../shared.sh"
RUST_MASKING="$SCRIPT_DIR/../../src/otlp/masking.rs"
NODE_FETCH_MASKING="$SCRIPT_DIR/../node/distro/src/instrumentations/undici/responseBody.ts"

DEFAULT_RULES='[".*pass.*",".*key.*",".*secret.*",".*credential.*",".*passphrase.*",".*token.*",".*signature.*",".*authorization.*",".*cookie.*"]'

failures=0
tests=0

# run_mapping <env assignments...> -- prints the environment after map_masking_env,
# one VAR=value per line, restricted to the masking variables. stderr goes to $STDERR_FILE.
STDERR_FILE="$(mktemp)"
trap 'rm -f "$STDERR_FILE"' EXIT

mapped() {
  local var="$1"
  shift
  env -i PATH="$PATH" "$@" bash -c 'source "$1" && map_masking_env && printf "%s" "${!2-<unset>}"' \
    bash "$SHARED_SH" "$var" 2>"$STDERR_FILE"
}

assert_eq() {
  local name="$1" expected="$2" actual="$3"
  tests=$((tests + 1))
  if [[ "$expected" == "$actual" ]]; then
    echo "ok - $name"
  else
    failures=$((failures + 1))
    echo "not ok - $name"
    echo "    expected: $expected"
    echo "    actual:   $actual"
  fi
}

assert_contains() {
  local name="$1" needle="$2" haystack="$3"
  tests=$((tests + 1))
  if [[ "$haystack" == *"$needle"* ]]; then
    echo "ok - $name"
  else
    failures=$((failures + 1))
    echo "not ok - $name"
    echo "    expected to contain: $needle"
    echo "    actual:              $haystack"
  fi
}

# --- defaults ---------------------------------------------------------------------------

assert_eq "injects the unified default rules when nothing is configured" \
  "$DEFAULT_RULES" "$(mapped LUMIGO_SECRET_MASKING_REGEX)"

rust_rules="[$(sed -n '/DEFAULT_MASKING_PATTERNS: &\[&str\] = &\[/,/\];/p' "$RUST_MASKING" |
  grep -o '"[^"]*"' | paste -sd, -)]"
assert_eq "uses the same default rules as the Rust extension (src/otlp/masking.rs)" \
  "$DEFAULT_RULES" "$rust_rules"

node_fetch_rules="[$(sed -n '/^const DEFAULT_RULES = \[/,/\];/p' "$NODE_FETCH_MASKING" |
  grep -o "'[^']*'" | tr "'" '"' | paste -sd, -)]"
assert_eq "uses the same default rules as the Node.js fetch response masker (responseBody.ts)" \
  "$DEFAULT_RULES" "$node_fetch_rules"

assert_eq "does not inject defaults over a legacy LUMIGO_BLACKLIST_REGEX" \
  "<unset>" "$(mapped LUMIGO_SECRET_MASKING_REGEX LUMIGO_BLACKLIST_REGEX='[".*x.*"]')"

assert_eq "does not inject defaults over a legacy LUMIGO_SECRET_MASKING_REGEX" \
  '[".*x.*"]' "$(mapped LUMIGO_SECRET_MASKING_REGEX LUMIGO_SECRET_MASKING_REGEX='[".*x.*"]')"

# --- mapping ----------------------------------------------------------------------------

value='[".*a b.*", "x\"y"]'
for mapping in \
  DASH0_MASK_RULES:LUMIGO_SECRET_MASKING_REGEX \
  DASH0_MASK_REQUEST_BODY:LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES \
  DASH0_MASK_RESPONSE_BODY:LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES \
  DASH0_MASK_REQUEST_HEADERS:LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_HEADERS \
  DASH0_MASK_RESPONSE_HEADERS:LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_HEADERS \
  DASH0_MASK_QUERY_PARAMS:LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS \
  DASH0_MASK_ENV_VARS:LUMIGO_SECRET_MASKING_REGEX_ENVIRONMENT; do
  dash0_var="${mapping%%:*}"
  lumigo_var="${mapping#*:}"
  assert_eq "maps $dash0_var onto $lumigo_var verbatim" \
    "$value" "$(mapped "$lumigo_var" "$dash0_var=$value")"
  assert_eq "$dash0_var overrides $lumigo_var" \
    '[".*email.*"]' "$(mapped "$lumigo_var" "$lumigo_var=[\".*x.*\"]" "$dash0_var=[\".*email.*\"]")"
  assert_eq "accepts $dash0_var=all" "all" "$(mapped "$lumigo_var" "$dash0_var=all")"
done

assert_eq "leaves legacy per-payload LUMIGO_* vars alone" \
  '[".*x.*"]' \
  "$(mapped LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES='[".*x.*"]')"

assert_eq "does not set per-payload vars that are not configured" \
  "<unset>" "$(mapped LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES DASH0_MASK_RULES='[".*x.*"]')"

# --- invalid values ---------------------------------------------------------------------

for invalid in 'not json' '[".*email.*"' '".*email.*"' '{"a": 1}' \
  '[null]' '[1]' '[".*email.*",]' '[.*email.*]' '[".*a.*" ".*b.*"]' '[".*a.*\"]' '[[".*a.*"]]'; do
  assert_eq "DASH0_MASK_RULES=$invalid falls back to the defaults, like the Rust extension" \
    "$DEFAULT_RULES" "$(mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_RULES="$invalid")"
done

assert_eq "an invalid DASH0_MASK_RULES leaves a legacy LUMIGO_SECRET_MASKING_REGEX in place" \
  '[".*x.*"]' \
  "$(mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_RULES='not json' LUMIGO_SECRET_MASKING_REGEX='[".*x.*"]')"

assert_eq "an invalid per-payload var is dropped, so that payload falls back to DASH0_MASK_RULES" \
  "<unset>" "$(mapped LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES DASH0_MASK_REQUEST_BODY=nope)"

mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_RULES='not json' DASH0_MASK_QUERY_PARAMS=nope >/dev/null
stderr="$(cat "$STDERR_FILE")"
assert_contains "warns on stderr naming DASH0_MASK_RULES" "DASH0_MASK_RULES" "$stderr"
assert_contains "warns on stderr naming DASH0_MASK_QUERY_PARAMS" "DASH0_MASK_QUERY_PARAMS" "$stderr"

mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_RULES=$' [".*a.*"]\n' DASH0_MASK_REQUEST_BODY=all >/dev/null
assert_eq "accepts JSON arrays with surrounding whitespace and \"all\" without warning" \
  "" "$(cat "$STDERR_FILE")"

for valid in '[]' '[ ]' '[".*a.*", ".*b.*"]' $'[\n  ".*a.*",\n  ".*b.*"\n]' '["^x\\.y$"]' '["say \"hi\""]' '[",", "]"]'; do
  assert_eq "accepts the JSON array $valid" \
    "$valid" "$(mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_RULES="$valid")"
done

# --- DASH0_MASK_IN_EXTENSION ------------------------------------------------------------

lumigo_vars=(LUMIGO_SECRET_MASKING_REGEX LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES
  LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_HEADERS
  LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_HEADERS LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS
  LUMIGO_SECRET_MASKING_REGEX_ENVIRONMENT)

for flag in true TRUE True 1 yes y Y; do
  for lumigo_var in "${lumigo_vars[@]}"; do
    assert_eq "DASH0_MASK_IN_EXTENSION=$flag turns off distro masking: $lumigo_var=[]" \
      "[]" "$(mapped "$lumigo_var" DASH0_MASK_IN_EXTENSION="$flag")"
  done
done

assert_eq "DASH0_MASK_IN_EXTENSION=true ignores DASH0_MASK_* for the distros" \
  "[]" "$(mapped LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES DASH0_MASK_IN_EXTENSION=true \
    DASH0_MASK_RULES=all DASH0_MASK_REQUEST_BODY='[".*email.*"]')"

assert_eq "DASH0_MASK_IN_EXTENSION=true overrides a user-set LUMIGO_* variable" \
  "[]" "$(mapped LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS DASH0_MASK_IN_EXTENSION=true \
    LUMIGO_SECRET_MASKING_REGEX_HTTP_QUERY_PARAMS=all)"

for flag in false 0 no '' on; do
  assert_eq "DASH0_MASK_IN_EXTENSION=$flag keeps distro masking as before" \
    "$DEFAULT_RULES" "$(mapped LUMIGO_SECRET_MASKING_REGEX DASH0_MASK_IN_EXTENSION="$flag")"
done

# --- resource attributes ----------------------------------------------------------------

resource_attributes() {
  env -i PATH="$PATH" "$@" \
    bash -c 'source "$1" && setup_otel_env && printf "%s" "$OTEL_RESOURCE_ATTRIBUTES"' bash "$SHARED_SH"
}

assert_eq "sets the Lambda resource attributes, with cloud.platform spelled per the semantic conventions" \
  "cloud.region=eu-central-1,cloud.provider=aws,cloud.platform=aws_lambda,faas.name=fn,faas.version=\$LATEST,faas.instance=stream" \
  "$(resource_attributes AWS_REGION=eu-central-1 AWS_LAMBDA_FUNCTION_NAME=fn \
    'AWS_LAMBDA_FUNCTION_VERSION=$LATEST' AWS_LAMBDA_LOG_STREAM_NAME=stream)"

assert_eq "appends the user's OTEL_RESOURCE_ATTRIBUTES after the Lambda ones" \
  "cloud.region=eu-central-1,cloud.provider=aws,cloud.platform=aws_lambda,faas.name=fn,faas.version=1,faas.instance=stream,cloud.platform=custom" \
  "$(resource_attributes AWS_REGION=eu-central-1 AWS_LAMBDA_FUNCTION_NAME=fn \
    AWS_LAMBDA_FUNCTION_VERSION=1 AWS_LAMBDA_LOG_STREAM_NAME=stream \
    OTEL_RESOURCE_ATTRIBUTES=cloud.platform=custom)"

# --- setup_log_tee (DASH0_NEXT live log tee) ---------------------------------------------

# fake_extension <dir> <reply> -- plays the extension: holds the FIFOs open, marks the tee ready
# with its PID, records the inodes that the fds named in runtime.pid reach (as the extension opens
# them through /proc), and answers the wrapper with <reply> ("" for no answer). Run it in the
# background.
fake_extension() {
  local dir="$1" reply="$2" pid o e t n seen=()
  mkfifo "$dir/tl" "$dir/out" "$dir/err" "$dir/ack"
  exec 3<>"$dir/tl" 4<>"$dir/out" 5<>"$dir/err" 6<>"$dir/ack"
  echo "$BASHPID" > "$dir/ready"
  until [[ -s "$dir/runtime.pid" ]]; do sleep 0.005; done
  read -r pid o e t < "$dir/runtime.pid"
  for n in $o $e $t; do seen+=("$(stat -L -c %i "/proc/$pid/fd/$n" 2>/dev/null)"); done
  echo "${seen[*]}" > "$dir/seen"
  [[ -n "$reply" ]] && echo "$reply" >&6
  exec sleep 30
}

# with_tee <reply> <ext setup> <before> <after> [env...] -- starts a fake extension answering
# <reply>, runs <ext setup> (shell code that may change "$dir" first), then a runtime that runs
# <before>, sources shared.sh, runs setup_log_tee and then <after>, with $2 set to the tee
# directory. The runtime's stdout and stderr are one pipe, as on Lambda, or a regular file when
# RUNTIME_STDOUT=file. Prints what the runtime wrote to "$2/result".
with_tee() {
  local reply="$1" setup="$2" before="$3" after="$4" dir fake
  shift 4
  dir="$(mktemp -d)"
  fake_extension "$dir" "$reply" &
  fake=$!
  until [[ -s "$dir/ready" ]]; do sleep 0.005; done
  eval "$setup"
  local runtime=(env -i PATH="$PATH" _DASH0_LOG_TEE_DIR="$dir" "$@" bash -c "$before
    source \"\$1\" && setup_log_tee
    # Let the fake extension look at the runtime's fds before it exits.
    if [[ -e \$2/runtime.pid ]]; then until [[ -e \$2/seen ]]; do sleep 0.005; done; fi
    $after" bash "$SHARED_SH" "$dir")
  if [[ "${RUNTIME_STDOUT-}" == file ]]; then
    "${runtime[@]}" > "$dir/stdout.txt" 2>&1
  else
    "${runtime[@]}" 2>&1 | cat > /dev/null
  fi
  cat "$dir/result" 2>/dev/null
  kill "$fake" 2>/dev/null
  wait "$fake" 2>/dev/null
  rm -rf "$dir"
}

# Writes "fifo" when stdout goes to the extension's FIFO, else "unchanged".
STDOUT_TARGET='target=unchanged; [[ /proc/$$/fd/1 -ef $2/out ]] && target=fifo; echo "$target" > "$2/result"'

assert_eq "log tee: leaves stdout alone when the extension did not mark the tee ready" \
  "unchanged" "$(with_tee ok 'rm "$dir/ready"' '' "$STDOUT_TARGET")"

assert_eq "log tee: leaves stdout alone when the ready extension process is gone" \
  "unchanged" "$(with_tee ok 'echo 999999999 > "$dir/ready"' '' "$STDOUT_TARGET")"

assert_eq "log tee: points stdout at the extension's FIFO when a live extension is ready" \
  "fifo" "$(with_tee ok '' '' "$STDOUT_TARGET")"

assert_eq "log tee: leaves stdout alone when the ready PID is a live process that does not hold the FIFOs" \
  "unchanged" "$(with_tee ok 'echo $$ > "$dir/ready"' '' "$STDOUT_TARGET")"

assert_eq "log tee: leaves stdout alone when the extension cannot open the original channels" \
  "unchanged" "$(with_tee fail '' '' "$STDOUT_TARGET")"

assert_eq "log tee: leaves stdout alone when the extension does not answer" \
  "unchanged" "$(with_tee '' '' '' "$STDOUT_TARGET")"

assert_eq "log tee: leaves stdout alone when it is a file, which the extension cannot reopen in place" \
  "unchanged" "$(RUNTIME_STDOUT=file with_tee ok '' '' "$STDOUT_TARGET")"

# Removes the out FIFO right before setup_log_tee opens it, as a restarting extension could.
VANISH="$(mktemp)"
trap 'rm -f "$STDERR_FILE" "$VANISH"' EXIT
cat > "$VANISH" <<'EOF_TRAP'
set -T
out_fifo='"$dir/out"'
trap '[[ $BASH_COMMAND == exec*"$out_fifo" ]] && rm -f "$_DASH0_LOG_TEE_DIR/out"' DEBUG
EOF_TRAP
assert_eq "log tee: leaves stdout alone when the FIFO vanishes before it is opened" \
  "unchanged" "$(with_tee ok '' 'source "$VANISH"' "trap - DEBUG; $STDOUT_TARGET" VANISH="$VANISH")"

assert_eq "log tee: the runtime keeps no descriptor of its original stdout" \
  "fifo" "$(with_tee ok '' 'original=$(stat -L -c %i /proc/$$/fd/1)' '
    leaks=""
    for f in /proc/$$/fd/*; do
      [[ "$(stat -L -c %i "$f" 2>/dev/null)" == "$original" ]] && leaks+=" ${f##*/}"
    done
    if [[ -n "$leaks" ]]; then echo "leaked fds$leaks"; else echo fifo; fi > "$2/result"')"

# tee_log_fd <log fd> -- opens the runtime's log channel (a pipe) on <log fd>, runs setup_log_tee,
# and prints whether the extension found that channel behind the log fd named in runtime.pid
# ("saved"), whether the exported _LAMBDA_TELEMETRY_LOG_FD is the FIFO ("fifo"), and whether the
# saved stdout and log channels differ ("distinct").
tee_log_fd() {
  with_tee ok '' 'mkfifo "$2/channel"; eval "exec $_LAMBDA_TELEMETRY_LOG_FD<>\"\$2/channel\""' '
    read -r o _ t < "$2/seen"
    {
      [[ "$(stat -L -c %i "$2/channel")" == "$t" ]] && echo saved
      [[ /proc/$$/fd/$_LAMBDA_TELEMETRY_LOG_FD -ef $2/tl ]] && echo fifo
      [[ -n "$t" && "$o" != "$t" ]] && echo distinct
    } > "$2/result"' _LAMBDA_TELEMETRY_LOG_FD="$1" | tr '\n' ' '
}

for fd in 3 17 18 19 20 62; do
  assert_eq "log tee: saves a log channel on fd $fd and points the runtime at the FIFO" \
    "saved fifo distinct " "$(tee_log_fd "$fd")"
done

# A log fd of 0, 1 or 2 is one of the runtime's standard channels: redirecting it to the tl FIFO
# would close stdout or stderr. Writes "closed" when stdout or stderr is no longer open.
STD_OPEN='target=unchanged; [[ /proc/$$/fd/1 -ef $2/out ]] && target=fifo
  [[ -e /proc/$$/fd/1 && -e /proc/$$/fd/2 ]] || target=closed; echo "$target" > "$2/result"'
for fd in 0 1 2; do
  assert_eq "log tee: leaves the channels alone when the log fd is the standard fd $fd" \
    "unchanged" "$(with_tee ok '' '' "$STD_OPEN" _LAMBDA_TELEMETRY_LOG_FD="$fd")"
done

assert_eq "log tee: leaves stdout alone when the log channel is not a pipe" \
  "unchanged" "$(with_tee ok '' 'exec 62>"$2/channel.txt"' "$STDOUT_TARGET" _LAMBDA_TELEMETRY_LOG_FD=62)"

assert_eq "log tee: leaves the channels alone when runtime.pid cannot be written" \
  "unchanged" "$(with_tee ok 'mkdir "$dir/runtime.pid.tmp"' '' "$STDOUT_TARGET")"

assert_contains "log tee: runs as part of setup_otel_env" \
  "setup_log_tee" "$(declare -f setup_otel_env 2>/dev/null || (source "$SHARED_SH" && declare -f setup_otel_env))"

# --- wiring -----------------------------------------------------------------------------

assert_eq "runs as part of setup_otel_env, which every language wrapper calls" \
  '[".*email.*"]' \
  "$(env -i PATH="$PATH" DASH0_MASK_RULES='[".*email.*"]' \
    bash -c 'source "$1" && setup_otel_env && printf "%s" "$LUMIGO_SECRET_MASKING_REGEX"' bash "$SHARED_SH")"

for wrapper in "$SCRIPT_DIR"/../{node,python,java,manual}/wrapper; do
  assert_contains "$(basename "$(dirname "$wrapper")")/wrapper calls setup_otel_env" \
    "setup_otel_env" "$(cat "$wrapper")"
done

# Stage the ZIP layers in a private directory, without writing to /opt.
layer="$(mktemp -d)"
trap 'rm -rf "$layer"; rm -f "$STDERR_FILE"' EXIT
mkdir "$layer/extensions"
sed "s|/opt/|$layer/|g; s|/tmp/dash0_env_vars|$layer/env|g" "$SHARED_SH" > "$layer/shared.sh"
printf '#!/bin/bash\nexec "$LAMBDA_TASK_ROOT/$_HANDLER"\n' > "$layer/bootstrap"
printf '#!/bin/bash\nexec /usr/bin/env\n' > "$layer/start.sh"
chmod +x "$layer/bootstrap" "$layer/start.sh"

run_wrapper() {
  local runtime="$1"
  shift
  sed "s|/opt/|$layer/|g" "$SCRIPT_DIR/../$runtime/wrapper" > "$layer/wrapper"
  env -i PATH="$PATH" LAMBDA_TASK_ROOT="$layer" _HANDLER=start.sh "$@" \
    bash "$layer/wrapper" printf '%s' 'normal runtime'
}

assert_eq "an unrelated bootstrap does not replace the runtime" "normal runtime" "$(run_wrapper node)"
ln -s /bin/true "$layer/extensions/lambda-adapter"
sed "s|/opt/|$layer/|g" "$SCRIPT_DIR/../entrypoint" > "$layer/entrypoint"
ln -s "$layer/start.sh" "$layer/dash0_$(uname -m)"
output="$(env -i PATH="$PATH" DASH0_LISTENER_PORT=9012 bash "$layer/entrypoint" 2>&1)"
assert_contains "extension detects the adapter independently" '_DASH0_WEB_ADAPTER=true' "$output"
assert_contains "suggests the instrumentation wrapper" "AWS_LAMBDA_EXEC_WRAPPER=$layer/wrapper" "$output"
assert_contains "suggests the configured listener" 'AWS_LWA_LAMBDA_RUNTIME_API_PROXY=127.0.0.1:9012' "$output"
output="$(env -i PATH="$PATH" DASH0_DISABLE_TELEMETRY_TRACES=true bash "$layer/entrypoint" 2>&1)"
assert_eq "logs-only mode needs no proxy or wrapper" '' "$(grep -F '[DASH0]' <<< "$output")"

for runtime in node python java manual; do
  output="$(run_wrapper "$runtime")"
  assert_contains "$runtime starts the original adapter script" '_HANDLER=start.sh' "$output"
  assert_contains "$runtime keeps the Dash0 setup" 'AWS_LAMBDA_RUNTIME_API=127.0.0.1:9009' "$output"
  assert_eq "$runtime uses the handler traceparent" 'OTEL_PROPAGATORS=tracecontext,baggage' "$(grep '^OTEL_PROPAGATORS=' <<< "$output")"
  case "$runtime" in
    node) assert_contains "preloads the Node distro" "--import \"$layer/init.mjs\"" "$output" ;;
    python) assert_contains "preloads the Python distro" "PYTHONPATH=$layer/python/dash0_opentelemetry/web_adapter:" "$output" ;;
    java) assert_contains "preloads the Java agent" "-javaagent:$layer/java/lib/dash0-opentelemetry.jar" "$output" ;;
  esac
  output="$(run_wrapper "$runtime" DASH0_DISABLE_AUTO_INSTRUMENTATION=true)"
  assert_contains "$runtime still launches with instrumentation off" '_HANDLER=start.sh' "$output"
  assert_eq "$runtime honors the opt-out" '' "$(grep -E '^(NODE_OPTIONS|PYTHONPATH|JAVA_TOOL_OPTIONS)=' <<< "$output")"
done

echo
echo "$((tests - failures))/$tests passed"
[[ $failures -eq 0 ]]
