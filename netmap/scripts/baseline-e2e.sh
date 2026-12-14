#!/usr/bin/env bash
# End-to-end check of the baseline alerts on the host binary (spec §6;
# plan Task 9 Step 2). No nginx: the API is asked on the server's own port.
#
#   1. evegen writes 96 h of traffic ending 6 h ago (the behaviour-change
#      profile with the change after the end: plain traffic plus its regular
#      printer); the server back-fills it (NETMAP_BACKFILL=true): back-fill
#      only learns, and global learning (72 h) completes.
#   2. evegen writes the last 6 h with `--behaviour-change-after 0`; it is
#      appended to eve.json while the server tails it.
#   3. The API must show every one of the 9 alert kinds at least once. Then,
#      once every hour of the 6 h window that can close (event time: hour
#      end + 10-minute grace before the newest event) has been evaluated
#      and the next fold has run (alerts are folded every 30 s, ruling R16),
#      there must be fewer than 30 alerts in all (no flood).
#
# The data is fixed by `--seed 42` and the HOSTS / FLOWS_PER_DAY values: the
# 9/9 result and the spike margin (about 1 300 flows against a threshold of
# about 500) were checked for these defaults only. Another seed or size
# changes which Zipf hosts are ranks 2-10 and their volumes, so a spike or a
# silence may then fall under its floor; only the timeline moves with the
# clock (it always ends now).
#
# Usage (from netmap/):  scripts/baseline-e2e.sh
#   SKIP_BUILD=1   use the existing target/release binaries
#   PORT=18093     server port (127.0.0.1)
#   KEEP=1         keep the scratch dir (/var/tmp/netmap-baseline-e2e.*)
#   TIMEOUT=900    seconds to wait for the alerts
#   HOSTS=30       internal hosts (evegen --hosts, at least 30)
#   FLOWS_PER_DAY=50000  evegen --flows-per-day
# NETMAP_* variables of the caller are ignored: the server gets only the
# ones set below.
# Builds run with nice -n 19 and CARGO_BUILD_JOBS=2 and stop when less than
# 3 GB of memory is available.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PORT=${PORT:-18093}
TIMEOUT=${TIMEOUT:-900}
FLOWS=${FLOWS_PER_DAY:-50000}
HOSTS=${HOSTS:-30}
BIN=$ROOT/target/release/netmap
EVEGEN=$ROOT/target/release/evegen
API=http://127.0.0.1:$PORT/netmap/api

say() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
fail() { say "FAIL: $*"; exit 1; }

if [[ -z ${SKIP_BUILD:-} ]]; then
  avail=$(free -g | awk '/^Mem:/ {print $7}')
  ((avail >= 3)) || fail "only ${avail} GB available, not building"
  say "building netmap and evegen (release)"
  (cd "$ROOT" && CARGO_BUILD_JOBS=2 NUM_JOBS=2 nice -n 19 \
    cargo build --release --locked -p netmap-server --bin netmap -p evegen --bin evegen)
fi
[[ -x $BIN && -x $EVEGEN ]] || fail "missing $BIN or $EVEGEN"
command -v python3 >/dev/null || fail "python3 is required"
# Exact check: anything accepting TCP connections on 127.0.0.1:$PORT.
if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then fail "port $PORT is in use"; fi
# The server must see only the variables set below.
while IFS= read -r v; do unset "$v"; done < <(compgen -e | grep '^NETMAP_' || true)

WORK=$(mktemp -d /var/tmp/netmap-baseline-e2e.XXXXXX)
SERVER=
cleanup() {
  if [[ -n $SERVER ]] && kill -0 "$SERVER" 2>/dev/null; then
    kill "$SERVER" 2>/dev/null || true
    # Bounded wait for a clean shutdown, then SIGKILL.
    for _ in $(seq 1 30); do kill -0 "$SERVER" 2>/dev/null || break; sleep 1; done
    if kill -0 "$SERVER" 2>/dev/null; then say "server still running after 30 s, killing it"; kill -9 "$SERVER" 2>/dev/null || true; fi
    wait "$SERVER" 2>/dev/null || true
  fi
  if [[ -z ${KEEP:-} ]]; then rm -rf "$WORK"; else say "kept $WORK"; fi
}
trap cleanup EXIT

now=$(date -u +%s)
t_change=$((now - 6 * 3600))
t_start=$((t_change - 96 * 3600))
iso() { date -u -d "@$1" +%Y-%m-%dT%H:%M:%SZ; }
gen() { "$EVEGEN" --hosts "$HOSTS" --flows-per-day "$FLOWS" --seed 42 "$@"; }

say "generating 96 h from $(iso $t_start), change at $(iso $t_change)"
gen --start "$(iso $t_start)" --hours 96 --behaviour-change-after 96 --out "$WORK/eve.json"
gen --start "$(iso $t_change)" --hours 6 --behaviour-change-after 0 --out "$WORK/after.json"

say "starting the server on 127.0.0.1:$PORT (data $WORK/data)"
mkdir -p "$WORK/data"
NETMAP_EVE_PATH=$WORK/eve.json NETMAP_DATA_DIR=$WORK/data NETMAP_LISTEN=127.0.0.1:$PORT \
  NETMAP_BACKFILL=true NETMAP_HOMENET=10.0.0.0/8 NETMAP_LIVE_SENSOR=suricata NETMAP_LOG_FORMAT=json \
  "$BIN" >"$WORK/server.log" 2>&1 &
SERVER=$!

get() { curl -sf --max-time 10 "$API$1"; }
# py <expression>: evaluates a Python expression over the JSON on stdin (`d`);
# prints it, exits 1 when it is false.
py() { python3 -c 'import json,sys; d=json.load(sys.stdin); v=eval(sys.argv[1]); print(v if not isinstance(v,(dict,list)) else json.dumps(v)); sys.exit(0 if v not in (False,None) else 1)' "$1"; }
KINDS="new_host new_service new_dst_port new_protocol first_internet_out first_internet_in port_scan volume_spike volume_silence"
# wait_for <seconds> <description> <shell test>
wait_for() {
  local deadline=$((SECONDS + $1))
  until eval "$3"; do
    kill -0 "$SERVER" 2>/dev/null || { tail -20 "$WORK/server.log"; fail "server exited"; }
    ((SECONDS < deadline)) || { tail -20 "$WORK/server.log"; fail "timeout: $2"; }
    sleep 5
  done
  say "ok: $2"
}
caught_up_to() { # caught up and the newest event at most $1 seconds old
  get /health 2>/dev/null | py "d['caught_up'] and (d.get('last_event_age_secs') or 1e9) <= $1" >/dev/null 2>&1
}
summary() { get /alerts/summary; }

wait_for 600 "back-fill caught up" "caught_up_to $((7 * 3600))"
wait_for 120 "global learning complete" \
  "summary 2>/dev/null | py \"d['learning']['learned_hours'] >= d['learning']['min_hours'] and d['learning']['seeding'] is None\" >/dev/null 2>&1"
summary | py "{'learning': d['learning'], 'by_kind': d['by_kind']}"
before=$(summary | py "sum(d['by_kind'].values())" || true)
say "alerts after the back-fill: ${before:-?}"
[[ ${before:-} == 0 ]] || fail "the back-fill raised ${before:-an unknown number of} alerts (it must only learn)"

say "appending the last 6 h ($(wc -l <"$WORK/after.json") lines)"
cat "$WORK/after.json" >>"$WORK/eve.json"
wait_for 300 "live tail caught up" "caught_up_to \$(( \$(date -u +%s) - now + 600 ))"

missing_kinds() { py "' '.join(k for k in '$KINDS'.split() if d['by_kind'].get(k, 0) < 1)"; }
all_kinds() { [[ -z $(summary 2>/dev/null | missing_kinds 2>/dev/null) ]] && summary >/dev/null 2>&1; }
deadline=$((SECONDS + TIMEOUT))
until all_kinds || ((SECONDS >= deadline)); do
  kill -0 "$SERVER" 2>/dev/null || { tail -20 "$WORK/server.log"; fail "server exited"; }
  sleep 10
done
say "waited $((TIMEOUT - (deadline - SECONDS))) s for the alerts"

# Settle: every hour of the window whose end + 10-minute grace is before the
# newest event (`now`, less a 2-minute margin) must be evaluated (server log,
# "volume hour evaluated"), then one more fold (30 s) must have run.
evaluated() {
  python3 - "$WORK/server.log" "$t_change" "$now" <<'PY'
import json, sys
from datetime import datetime, timezone
log, t0, t1 = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
done = set()
for line in open(log, errors="replace"):
    try:
        e = json.loads(line)
    except ValueError:
        continue
    f = e.get("fields", {})
    if f.get("message") == "volume hour evaluated":
        done.add(f.get("hour"))
want = [h for h in range(t0 - t0 % 3600, t1, 3600) if h + 3600 + 600 <= t1 - 120]
fmt = lambda h: datetime.fromtimestamp(h, timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")
missing = [fmt(h) for h in want if fmt(h) not in done]
print(f"{len(want) - len(missing)}/{len(want)} hours evaluated" + (f", missing {missing}" if missing else ""))
sys.exit(1 if missing else 0)
PY
}
wait_for 600 "every closed hour of the window evaluated" "evaluated >/dev/null"
evaluated
sleep 35

say "alerts:"
get '/alerts?limit=500' | py "'\\n'.join('  %(kind)s\\t%(host)s\\t%(key)s\\tcount=%(count)s\\t%(first_ts)s\\t%(expected)s' % a for a in d['items'])"
s=$(summary)
echo "$s" | py "d['by_kind']"
total=$(echo "$s" | py "sum(d['by_kind'].values())" || true)
total=${total:-0}
missing=$(echo "$s" | missing_kinds || true)
[[ -z $missing ]] || fail "kinds without an alert: $missing"
((total > 0 && total < 30)) || fail "$total alerts (anti-goal: fewer than 30)"
say "PASS: 9/9 kinds, $total alerts"
