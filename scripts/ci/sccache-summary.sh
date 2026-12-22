#!/usr/bin/env bash
# Append this job's sccache hit rate to the GitHub job summary.
#
# Runs as the last step of Rust jobs (`if: always()`). It never fails the job:
# cache statistics are informational, not a gate.
set -uo pipefail

[ -n "${GITHUB_STEP_SUMMARY:-}" ] || exit 0
command -v sccache >/dev/null 2>&1 || exit 0

stats=$(sccache --show-stats --stats-format json 2>/dev/null) || exit 0
hits=$(jq -r '[.stats.cache_hits.counts // {} | .[]] | add // 0' <<<"$stats" 2>/dev/null) || exit 0
misses=$(jq -r '[.stats.cache_misses.counts // {} | .[]] | add // 0' <<<"$stats" 2>/dev/null) || exit 0

total=$((hits + misses))
if [ "$total" -gt 0 ]; then
  rate=$(awk -v h="$hits" -v t="$total" 'BEGIN { printf "%.1f%%", h * 100 / t }')
else
  rate="n/a"
fi

{
  echo "### sccache (${SCCACHE_GHA_VERSION:-default})"
  echo ""
  echo "| Compile requests | Cache hits | Cache misses | Hit rate |"
  echo "|---|---|---|---|"
  echo "| ${total} | ${hits} | ${misses} | ${rate} |"
  echo ""
} >> "$GITHUB_STEP_SUMMARY"
