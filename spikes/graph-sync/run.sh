#!/usr/bin/env bash
# Re-creates RUN-20261207-jkwcad for EXP-20261207-jkq0yd: Microsoft Graph's calendarView
# delta, a garbled delta token, If-Match, immutable ids and refresh-token rotation, on a
# throwaway calendar of the owner's Microsoft account. From the repo root:
#   nix develop .#calendar-spike -c spikes/graph-sync/run.sh
# Needs nitya-consent's Microsoft token JSON, as agenix decrypts it into $NITYA_SECRETS
# (default ~/.config/nitya). Nothing secret is printed or written.
set -euo pipefail
secrets=${NITYA_SECRETS:-$HOME/.config/nitya}
out="${YAJNA_RUN_DIR:-$(dirname "$0")/out}"
mkdir -p "$out"
python3 -I "$(dirname "$0")/probe.py" "$secrets/msft_personal_token.json" "$out"
