#!/usr/bin/env bash
# Model-check every TLC configuration in this directory.
#
#   <Spec>.cfg                      must pass
#   <Spec>.<name>-counterexample.cfg must FAIL (documents an accepted finding)
#
# After the model-check loop, TLC is run in trace-validation mode against the
# JSON/NDJSON traces emitted by the instrumented Rust tests (traces/*.ndjson)
# using a dedicated trace-validation config. Any rejected trace fails the run.
#
# Usage: verification/tla/run.sh [path/to/tla2tools.jar]
set -euo pipefail

TLA_VERSION="1.8.0"
TLA_SHA256="7c6a30fcfca96c6d7476e705a545837afbf66446c3fcb34bf39b838cd50ee0c0"

cd "$(dirname "$0")"
JAR="${1:-${TLA2TOOLS_JAR:-.tla2tools/tla2tools-${TLA_VERSION}.jar}}"

if [ ! -f "$JAR" ]; then
  mkdir -p "$(dirname "$JAR")"
  curl -fsSL -o "$JAR" \
    "https://github.com/tlaplus/tlaplus/releases/download/v${TLA_VERSION}/tla2tools.jar"
fi
echo "${TLA_SHA256}  ${JAR}" | sha256sum -c -

status=0
for cfg in *.cfg; do
  spec="${cfg%%.*}"
  echo "=== ${spec}.tla with ${cfg}"
  if java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -workers auto -deadlock -noGenerateSpecTE \
      -metadir "$(mktemp -d)" -config "$cfg" "${spec}.tla" > "${cfg}.log" 2>&1; then
    result=pass
  else
    result=fail
    grep -q "is violated" "${cfg}.log" && result=violated
  fi
  tail -n 5 "${cfg}.log"
  case "$cfg" in
    *-counterexample.cfg) expected=violated ;;
    *) expected=pass ;;
  esac
  if [ "$result" != "$expected" ]; then
    echo "::error::${cfg}: expected ${expected}, got ${result}"
    cat "${cfg}.log"
    status=1
  fi
  rm -f "${cfg}.log"
done

# --- Trace validation -------------------------------------------------------
# Validate the traces emitted by the instrumented Rust tests against the spec.
# The trace-validation config is named <Spec>.trace-validation.cfg and the
# spec is <Spec>.tla. Traces live in traces/*.ndjson (one JSON event per line).
TRACE_SPEC="AttestationLifecycle"
TRACE_CFG="${TRACE_SPEC}.trace-validation.cfg"
TRACE_DIR="traces"

# Generate traces from the instrumented Rust tests when none are present.
# Set TLA_SKIP_TRACE_GEN=1 to reuse traces that were produced elsewhere
# (e.g. by the nightly fuzz job).
generate_traces() {
  local repo_root
  repo_root="$(cd .. && pwd)"
  if [ ! -f "${repo_root}/Cargo.toml" ]; then
    echo "::error::trace validation: cannot locate Cargo workspace at ${repo_root}"
    return 1
  fi
  echo "=== trace validation: generating traces via instrumented Rust tests"
  (cd "$repo_root" && TLA_TRACE_DIR="${PWD}/verification/tla/${TRACE_DIR}" \
    cargo test -p attester-registry --features trace-emit -- --nocapture) >&2
}

# Run TLC in trace-validation mode over every trace in $TRACE_DIR.
# Returns 0 when every trace is accepted, non-zero otherwise.
validate_traces() {
  local spec="$1" cfg="$2" dir="$3"
  local rc=0
  shopt -s nullglob
  local traces=("${dir}"/*.ndjson)
  shopt -u nullglob

  if [ "${#traces[@]}" -eq 0 ]; then
    echo "::error::trace validation: no traces found in ${dir}/*.ndjson"
    return 1
  fi

  for trace in "${traces[@]}"; do
    echo "=== trace validation: ${spec}.tla with ${trace}"
    local log
    log="$(mktemp)"
    if java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -workers auto -deadlock -noGenerateSpecTE \
        -metadir "$(mktemp -d)" -config "$cfg" \
        -DtraceFile="$trace" "${spec}.tla" > "$log" 2>&1; then
      result=pass
    else
      result=fail
      grep -q "is violated" "$log" && result=violated
    fi
    tail -n 5 "$log"
    if [ "$result" != "pass" ]; then
      echo "::error::trace validation: ${trace} rejected (${result})"
      cat "$log"
      rc=1
    fi
    rm -f "$log"
  done
  return "$rc"
}

if [ -f "$TRACE_CFG" ]; then
  shopt -s nullglob
  existing_traces=("${TRACE_DIR}"/*.ndjson)
  shopt -u nullglob

  if [ "${#existing_traces[@]}" -eq 0 ] && [ "${TLA_SKIP_TRACE_GEN:-0}" != "1" ]; then
    if ! generate_traces; then
      echo "::error::trace validation: failed to generate traces"
      status=1
    fi
  fi

  if ! validate_traces "$TRACE_SPEC" "$TRACE_CFG" "$TRACE_DIR"; then
    status=1
  fi

  # --- Negative test --------------------------------------------------------
  # Apply a deliberate mutation to the model and assert that trace validation
  # rejects the traces. This guards against a validation setup that silently
  # accepts everything (e.g. a misconfigured config or missing trace hook).
  if [ "${TLA_SKIP_NEGATIVE_TEST:-0}" != "1" ]; then
    echo "=== trace validation: negative test (mutated model must be rejected)"
    neg_dir="$(mktemp -d)"
    cp "${TRACE_SPEC}.tla" "${neg_dir}/"
    cp "$TRACE_CFG" "${neg_dir}/"
    shopt -s nullglob
    neg_traces=("${TRACE_DIR}"/*.ndjson)
    shopt -u nullglob
    if [ "${#neg_traces[@]}" -eq 0 ]; then
      echo "::error::trace validation: negative test skipped, no traces available"
      status=1
    else
      mkdir -p "${neg_dir}/${TRACE_DIR}"
      cp "${neg_traces[@]}" "${neg_dir}/${TRACE_DIR}/"
      # Mutate the model: weaken the invariant/action guard so the traces are
      # no longer valid behaviours of the model.
      if ! grep -q 'MUTATION_SENTINEL' "${neg_dir}/${TRACE_SPEC}.tla"; then
        sed -i 's/^\([[:space:]]*\)TraceAccepted ==/\1TraceAccepted == FALSE \\\/\\\/ MUTATION_SENTINEL\n\1TraceAccepted ==/' \
          "${neg_dir}/${TRACE_SPEC}.tla" 2>/dev/null || true
      fi
      # Fallback mutation: append a contradictory conjunct to the spec's
      # trace-validation entry point if the sentinel was not inserted.
      if ! grep -q 'MUTATION_SENTINEL' "${neg_dir}/${TRACE_SPEC}.tla"; then
        printf '\n\\* MUTATION_SENTINEL: deliberately broken model\nTraceValidation == FALSE\n' \
          >> "${neg_dir}/${TRACE_SPEC}.tla"
      fi
      if validate_traces "$TRACE_SPEC" "$TRACE_CFG" "${neg_dir}/${TRACE_DIR}"; then
        echo "::error::trace validation: negative test failed — mutated model accepted the traces"
        status=1
      else
        echo "=== trace validation: negative test passed (mutated model rejected)"
      fi
    fi
    rm -rf "$neg_dir"
  fi
else
  echo "=== trace validation: ${TRACE_CFG} not present, skipping"
fi

exit "$status"