#!/usr/bin/env bash
# Use all the same global arguments as the subsequent 'docker compose up'.
set -euo pipefail
exec python3 "$(dirname "$0")/preflight.py" "$@"
