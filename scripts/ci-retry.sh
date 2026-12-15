#!/usr/bin/env bash
set -euo pipefail

# Retry a command on non-zero exit with a fixed delay.
# Usage: ci-retry.sh <command> [args...]
# Env overrides:
#   CI_RETRY_MAX   - maximum number of retries after the initial attempt (default: 3)
#   CI_RETRY_DELAY - seconds to wait before each retry (default: 5)
#   CI_RETRY_LABEL - short display label used in log annotations (default: <command>)

max_retries="${CI_RETRY_MAX:-3}"
delay_secs="${CI_RETRY_DELAY:-5}"

if [ "$#" -eq 0 ]; then
  echo "Usage: $0 <command> [args...]" >&2
  exit 2
fi

cmd_label="${CI_RETRY_LABEL:-$1}"
retry=0

while true; do
  if "$@"; then
    exit 0
  else
    status=$?
  fi

  if [ "$retry" -ge "$max_retries" ]; then
    echo "::error::Command '${cmd_label}' failed after $((retry + 1)) attempts (exit ${status})" >&2
    exit "$status"
  fi

  retry=$((retry + 1))
  echo "::warning::Command '${cmd_label}' failed (exit ${status}); retrying in ${delay_secs}s (retry ${retry}/${max_retries})" >&2
  sleep "$delay_secs"
done
