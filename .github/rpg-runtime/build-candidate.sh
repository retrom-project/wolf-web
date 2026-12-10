#!/usr/bin/env bash
set -euo pipefail
wolf_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
exec python3 -B "$wolf_root/scripts/build_retrom_candidate.py" "${1:?absolute empty output directory required}"
