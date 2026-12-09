#!/usr/bin/env bash
# Managing the dexdo seller (gRPC gateway + chain operations).
# Runs ON THE SERVER (deploy.sh puts it there).
#
#   ./server.sh install     - directories, permissions, models.json from .env
#   ./server.sh doctor      - chain version, generation pins, market freshness
#   ./server.sh notes       - mint the missing notes (SPENDS MONEY)
#   ./server.sh provision   - create OFFER_COUNT markets, one TokenContract each (SPENDS MONEY)
#   ./server.sh bringup     - doctor + notes + provision, all idempotent
#   ./server.sh supervise   - install the supervisord config (needs root)
#   ./server.sh start       - start the seller and wait for the offer to rest
#   ./server.sh stop|restart|status|logs
#   ./server.sh run [--auto-replenish] [--auto-topup] - foreground; optional sequential AON renewal
#   ./server.sh endpoint    - what the buyer sees in the handover
#   ./server.sh fingerprint - SHA-256 fingerprint of the gateway certificate
#
# Why the gateway is needed at all, and why it sits here rather than in front of
# the model from outside: the buyer does NOT talk to sglang. It opens a gRPC
# stream to this process, signs a challenge with its note key, and only after
# the signature checks out does the gateway start forwarding tokens. The same
# process counts what was delivered and knows about debt the chain has not seen
# yet. Meanwhile the model listens on 127.0.0.1 and does not face outward at
# all.
set -euo pipefail

cd "$(dirname "$0")"
ROOT="$PWD"
# Supervisord and its state run as root. Elevate before reading .env or keys,
# so every entry point uses the same permissions as the managed seller.
if [[ "$(id -u)" != 0 ]]; then
  command -v sudo >/dev/null 2>&1 || {
    echo "sudo is required to manage this root-owned seller deployment" >&2
    exit 1
  }
  exec sudo -- "$BASH" "$ROOT/$(basename "$0")" "$@"
fi
BIN="$ROOT/bin/dexdo"
STATE="$ROOT/state"
SECRETS="$ROOT/secrets"
LOG="$ROOT/logs/seller.log"
PIDFILE="$ROOT/seller.pid"

[[ -f .env ]] || { echo "no $ROOT/.env - push it with the deploy" >&2; exit 1; }
# shellcheck disable=SC1091
set -a; . ./.env; set +a

MODEL_KEY="${MODEL_KEY:-model}"
NETWORK="${NETWORK:-shellnet}"
CONTRACTS_FILE="$ROOT/manifest/$NETWORK.manifest.json"
POOL="$STATE/pn_pool.json"
MARKET="$STATE/market.json"
# Offer i of OFFER_COUNT has a manifest of its own: the first is $MARKET, the one the seller is
# started with; the rest are market-2.json ... market-N.json. Every provision also records its deal
# in state/deals, and the seller loads all its recorded deals from there, so only the first file is
# ever passed to it.
market_file() { if (( $1 == 1 )); then echo "$MARKET"; else echo "$STATE/market-$1.json"; fi; }
MODELS="$STATE/models.json"
POLICY="$STATE/policy.json"

export DEXDO_PN_POOL="$POOL"
# The only way to tell the client which network it is on. There is no
# --contracts flag any more; without this variable every command refuses to run
# and says why.
export DEXDO_MANIFEST="$CONTRACTS_FILE"

# Shared flags. Every client invocation reaches the chain by an explicitly named
# route: neither address, nor manifest, nor network is guessed from defaults.
common=(--data-dir "$STATE" --non-interactive)
# Only `seller` and `monitor` accept --endpoint. It was dropped from
# doctor/provision/note/orders along with --network: the manifest names both the
# network and the endpoint.
endpoint_flag=()
[[ -n "${CHAIN_ENDPOINT:-}" ]] && endpoint_flag=(--endpoint "$CHAIN_ENDPOINT")
market_flag=()
[[ -f "$MARKET" ]] && market_flag=(--market "$MARKET")

dexdo() { "$BIN" "$@"; }

need_bin() {
  [[ -x "$BIN" ]] || { echo "no $BIN - run ./deploy.sh first" >&2; exit 1; }
}

# What has to be present ON THE SERVER. This used to be checked nowhere, and a
# missing python3 surfaced halfway through install as an opaque shell error.
# Split into two lists: without the first nothing works, without the second only
# individual commands degrade.
check_tools() {
  local missing=()
  for t in python3 sed awk grep; do command -v "$t" >/dev/null 2>&1 || missing+=("$t"); done
  if (( ${#missing[@]} )); then
    echo "!! missing required tools on the server: ${missing[*]}" >&2
    echo "   python3 is needed to build models.json and to parse state." >&2
    exit 1
  fi
  local soft=()
  command -v ss       >/dev/null 2>&1 || soft+=("ss (iproute2) - status will not see the gateway port")
  command -v openssl  >/dev/null 2>&1 || soft+=("openssl - the fingerprint command will not work")
  command -v curl     >/dev/null 2>&1 || soft+=("curl - the public address cannot be discovered automatically")
  for m in "${soft[@]}"; do echo "   ! missing $m" >&2; done
}

# --- The address the buyer will see -----------------------------------------
# It must be reachable FROM OUTSIDE. The client rejects bind-all, loopback,
# RFC1918, link-local and CGNAT before the offer is even posted - otherwise the
# offer would rest on the book with nobody able to connect to it.
# Address and port are derived SEPARATELY, because they break separately: on a
# bare VPS you have a public address but no port translation; on container
# hosting it is the other way round - the external port differs, and only the
# environment knows it.
#
# A private address here is not merely useless, it is poisonous. So we check it
# ourselves and say so before any gas gets spent.
is_private_host() {
  case "$1" in
    0.0.0.0|::|::1|localhost) return 0 ;;
    127.*|10.*|192.168.*|169.254.*) return 0 ;;
    172.1[6-9].*|172.2[0-9].*|172.3[0-1].*) return 0 ;;
    100.6[4-9].*|100.[7-9][0-9].*|100.1[0-1][0-9].*|100.12[0-7].*) return 0 ;;
    *) return 1 ;;
  esac
}

# The host's public address. Providers put it in the environment under their own
# names; ADVERTISE_HOST overrides everything. The last resort is to ask the
# outside world, and since that is a network call it can be switched off with
# ADVERTISE_DISCOVER=0.
advertise_host() {
  if [[ -n "${ADVERTISE_HOST:-}" ]];   then echo "$ADVERTISE_HOST";   return 0; fi
  if [[ -n "${PUBLIC_IPADDR:-}" ]];    then echo "$PUBLIC_IPADDR";    return 0; fi  # vast.ai
  if [[ -n "${RUNPOD_PUBLIC_IP:-}" ]]; then echo "$RUNPOD_PUBLIC_IP"; return 0; fi  # RunPod
  [[ "${ADVERTISE_DISCOVER:-1}" == 1 ]] || return 1
  local ip
  ip="$(curl -fsS --max-time 5 https://api.ipify.org 2>/dev/null || true)"
  [[ "$ip" =~ ^[0-9.]+$ ]] && { echo "$ip"; return 0; }
  return 1
}

# External port for internal $1. With no translation, the port is the same.
advertise_port() {
  local internal="$1" var
  if [[ -n "${ADVERTISE_PORT:-}" ]]; then echo "$ADVERTISE_PORT"; return 0; fi
  for prefix in VAST_TCP_PORT_ RUNPOD_TCP_PORT_; do
    var="${prefix}${internal}"
    [[ -n "${!var:-}" ]] && { echo "${!var}"; return 0; }
  done
  echo "$internal"
}

resolve_advertise() {
  if [[ -n "${GATEWAY_ADVERTISE:-}" ]]; then echo "$GATEWAY_ADVERTISE"; return 0; fi
  local internal="${GATEWAY_LISTEN##*:}" host port
  if ! host="$(advertise_host)"; then
    echo "could not determine the public address of this host." >&2
    echo "Set one of these two in .env:" >&2
    echo "  ADVERTISE_HOST=<address>       - the port comes from translation, or stays $internal" >&2
    echo "  GATEWAY_ADVERTISE=<address:port> - set it whole" >&2
    return 1
  fi
  port="$(advertise_port "$internal")"
  if is_private_host "$host"; then
    if [[ "${ALLOW_PRIVATE_ADVERTISE:-0}" == 1 ]]; then
      echo "!! address $host is private; continuing because ALLOW_PRIVATE_ADVERTISE=1" >&2
    else
      echo "address $host is private, no buyer will reach it." >&2
      echo "The client rejects such an offer before posting, so we do not post it." >&2
      echo "Set GATEWAY_ADVERTISE=<external address>:<external port> in .env." >&2
      echo "If the network is closed and this is intended - ALLOW_PRIVATE_ADVERTISE=1." >&2
      return 1
    fi
  fi
  echo "${host}:${port}"
}

# --- The seller's note ------------------------------------------------------
# Provisioning and single-note maintenance use the market's note, falling back to
# the first pool entry before a market exists. Seller launch reads its deal records.
seller_note() {
  # Fail silently when there is no state yet: that is a NORMAL beginning (no
  # pool before `notes`, no manifest before `provision`), and a Python traceback
  # in the log there is noise, not an error report. The caller decides.
  local src
  if   [[ -f "$MARKET" ]]; then src="$MARKET"
  elif [[ -f "$POOL"   ]]; then src="$POOL"
  else return 1
  fi
  python3 - "$src" <<'PYNOTE'
import json, sys
d = json.load(open(sys.argv[1]))
note = d.get("seller_note") or (d.get("notes") or [{}])[0].get("address")
if not note:
    sys.exit(1)
print(note)
PYNOTE
}

pool_size() {
  [[ -f "$POOL" ]] || { echo 0; return; }
  python3 -c "import json;print(len(json.load(open('$POOL')).get('notes',[])))" 2>/dev/null || echo 0
}

# --- Subscription term volume -----------------------------------------------
# The client validates it at the moment the offer is POSTED - that is, after
# provision has already deployed the TokenContract and spent the note's gas. So
# we check it here, before any money moves. Protocol rules: non-zero, a multiple
# of four weeks, and no larger than SUBSCRIPTION_MAX_TICKS = 40320 (10080 ticks
# per week physically).
check_subscription_volume() {
  [[ "${SUBSCRIPTION:-0}" == 1 ]] || return 0
  local ticks="$1" weekly
  [[ "$ticks" =~ ^[0-9]+$ ]] || { echo "MAX_TICKS=$ticks is not a number" >&2; return 1; }
  if (( ticks == 0 || ticks % 4 != 0 || ticks > 40320 )); then
    echo "MAX_TICKS=$ticks does not fit a four-week term:" >&2
    echo "  it must be non-zero, a multiple of 4, and at most 40320." >&2
    return 1
  fi
  weekly=$(( ticks / 4 ))
  # A rule of this runbook, NOT of the protocol: the weekly quota is the ceiling
  # on what a buyer may draw in a week, and open() freezes one tick for the
  # probe. With a quota of one tick the probe eats the entire first week and
  # there is nothing left to deliver in it. The same trap as --max-ticks 1 on an
  # ordinary deal.
  if (( weekly < 2 )); then
    echo "MAX_TICKS=$ticks gives a weekly quota of $weekly - that is too little." >&2
    echo "  The probe takes one tick, so there is nothing left to deliver" >&2
    echo "  in the first week. Minimum is 8 (2 ticks per week)." >&2
    return 1
  fi
  echo "==> subscription: 4-week term, $ticks ticks total, quota $weekly ticks per week"
}

# --- Launch arguments -------------------------------------------------------
# Assembled in one place: used by both `run` (foreground, supervisord) and
# `start` (background, nohup). Letting those two lists drift apart would mean
# that what is sold under supervision differs from what is sold on a manual
# start.
build_args() {
  local advertise
  advertise="$(resolve_advertise)"
  ARGS=(
    seller
    --data-dir "$STATE"
    --non-interactive
   
    --models "$MODELS"
    --policy "$POLICY"
    --model "$MODEL_KEY"
    --market "$MARKET"
    --gateway-listen "$GATEWAY_LISTEN"
    --gateway-advertise "$advertise"
  )
  ARGS+=(--max-concurrent-requests-per-deal "$MAX_CONCURRENT_REQUESTS_PER_DEAL")
  [[ -n "${CHAIN_ENDPOINT:-}" ]] && ARGS+=(--endpoint "$CHAIN_ENDPOINT")
  [[ "${ALLOW_PRIVATE_ADVERTISE:-0}" == 1 ]] && ARGS+=(--allow-private-advertise)
  # A subscription is a form of OFFER, not a separate command: the same seller,
  # one flag. The term volume comes from the manifest (--max-ticks at provision
  # time), so it is not repeated here - and it is validated in provision, before
  # money is spent.
  [[ "${SUBSCRIPTION:-0}" == 1 ]] && ARGS+=(--subscription)
  # --price-per-tick and --nonce are NOT passed: with --market they come from
  # the manifest, and the client refuses if both are given. The price lives in
  # exactly one place.
  return 0
}

# The provider key lands here, not in the supervisord config: that one sits in
# /etc/supervisor/conf.d and is world-readable.
load_secrets() {
  if [[ -f "$SECRETS/upstream.env" ]]; then
    # shellcheck disable=SC1091
    set -a; . "$SECRETS/upstream.env"; set +a
  fi
}

# Explicit opt-in only. Supervisord reads AUTO_REPLENISH from .env on `run`;
# a flag passed to supervisorctl cannot change its configured child command.
auto_replenish_option() {
  [[ "${AUTO_REPLENISH:-0}" == 0 || "${AUTO_REPLENISH:-0}" == 1 ]] || {
    echo "AUTO_REPLENISH must be 0 or 1" >&2; return 2;
  }
  AUTO_REPLENISH_REQUESTED="${AUTO_REPLENISH:-0}"
  [[ "${AUTO_TOPUP:-0}" == 0 || "${AUTO_TOPUP:-0}" == 1 ]] || {
    echo "AUTO_TOPUP must be 0 or 1" >&2; return 2;
  }
  AUTO_TOPUP_REQUESTED="${AUTO_TOPUP:-0}"
  for option in "$@"; do
    case "$option" in
      --auto-replenish) AUTO_REPLENISH_REQUESTED=1 ;;
      --auto-topup) AUTO_TOPUP_REQUESTED=1 ;;
      *) echo "supported options: --auto-replenish --auto-topup" >&2; return 2 ;;
    esac
  done
  if [[ -n "${PROFIT_NOTE_ADDR:-}" && "$AUTO_REPLENISH_REQUESTED" != 1 ]]; then
    echo "PROFIT_NOTE_ADDR requires AUTO_REPLENISH=1 or run/start --auto-replenish" >&2; return 2
  fi
}

# Cover exact recorded deals even when the gateway is already gone.
cancel_orders() {
  local targets note model_hash contracts rows ids id failed=0
  targets=$(python3 - "$STATE" "$MARKET" "$NETWORK" <<'PY'
import json
from pathlib import Path
import re
import sys

state, market_path, network = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
targets = {}

def add(market):
    note, model_hash, tc = (market[k].lower() for k in ("seller_note", "model_hash", "token_contract"))
    if re.fullmatch(r"0:[0-9a-f]{64}", note):
        note = "0" * 63 + "4::" + note[2:]
    if re.fullmatch(r"0:[0-9a-f]{64}", tc):
        tc = tc[2:] + "::" + tc[2:]
    if (not re.fullmatch(r"[0-9a-f]{64}::[0-9a-f]{64}", note)
            or not re.fullmatch(r"0x[0-9a-f]{64}", model_hash)
            or not re.fullmatch(r"([0-9a-f]{64})::\1", tc)):
        raise ValueError("invalid note, model hash or TokenContract in seller market")
    targets.setdefault((note, model_hash), set()).add(tc)

if market_path.is_file():
    market = json.loads(market_path.read_text())
    if market["network"] == network:
        add(market)
for path in (state / "deals").glob("deal-*.json"):
    handle = json.loads(path.read_text())
    if handle.get("role") == "seller" and handle.get("network") == network:
        add(handle["market"])
for (note, model_hash), contracts in sorted(targets.items()):
    print(note, model_hash, *sorted(contracts))
PY
  ) || { echo "could not enumerate seller books; cancellation unconfirmed" >&2; return 1; }
  while read -r note model_hash contracts; do
    [[ -n "$note" ]] || continue
    if ! rows=$(dexdo orders --data-dir "$STATE" --non-interactive --note-addr "$note" \
                 --model-hash "$model_hash" list); then
      echo "could not read seller orders for $note in $model_hash; cancellation unconfirmed" >&2
      failed=1
      continue
    fi
    ids=$(awk -v contracts="$contracts" '
      BEGIN {
        count = split(contracts, known, " ")
        for (i = 1; i <= count; i++) owned[known[i]] = 1
      }
      $1 ~ /^order_id=[0-9]+$/ && $2 == "side=sell" && $NF == "expired=no" {
        for (i = 3; i < NF; i++) if ($i ~ /^token_contract=/) {
          tc = tolower(substr($i, 16))
          if (tc ~ /^0:/ && length(tc) == 66) tc = substr(tc, 3) "::" substr(tc, 3)
          if (tc in owned) print substr($1, 10)
        }
      }' <<< "$rows")
    for id in $ids; do
      echo "==> cancelling SELL $id for $note"
      if ! dexdo orders --data-dir "$STATE" --non-interactive --note-addr "$note" \
          --model-hash "$model_hash" cancel "$id"; then
        echo "could not confirm cancellation of SELL $id for $note in $model_hash" >&2
        failed=1
      fi
    done
  done <<< "$targets"
  return "$failed"
}

# --- What is actually resting on the book ------------------------------------
# `dexdo monitor` prints `offers in book: 0` on a real chain no matter what is
# resting there: its real-chain path builds the snapshot with `offers:
# Vec::new()` (dexdo-cli, crates/dexdo/src/cli/monitor.rs:85), so that number is
# a literal, not a reading. Only the mock backend ever fills it.
#
# The log is no better. The seller re-posts by itself every time a SELL reaches
# its mandatory TTL - an hour at most - but announces only the FIRST post:
# `seller_offer_outcome RESTED` is the fresh-post-only marker, held in place by
# a test (crates/dexdo/src/cli/seller.rs:5582). So an hour after start the log's
# last word about the offer is already stale.
#
# Two silent indicators, both read on 2026-10-01 as "we are off the market"
# while an ask was live with 38 minutes left on it. Hence: ask the book.
book_orders() {
  [[ -f "$MARKET" ]] || { echo "book:    no market yet"; return 0; }
  local note; note="$(seller_note 2>/dev/null || true)"
  [[ -n "$note" ]] || { echo "book:    no seller note yet"; return 0; }
  local rows
  rows=$(dexdo orders --data-dir "$STATE" --non-interactive --note-addr "$note" \
           --market "$MARKET" list 2>/dev/null | grep '^order_id=' || true)
  [[ -n "$rows" ]] || { echo "book:    could not read the book (or this note has no rows)"; return 0; }
  local live expired
  live=$(grep -c 'expired=no' <<<"$rows" || true)
  expired=$(grep -c 'expired=yes' <<<"$rows" || true)
  echo "book:    $live live, $expired expired - own rows, read from the book"
  # The live rows in full. The owner and the TokenContract are 64 hex characters
  # each and push the line past any terminal; the owner is the note printed
  # above, and eight characters identify the TC well enough to compare.
  grep 'expired=no' <<<"$rows" \
    | sed 's/ owner=[^ ]*//; s/token_contract=\(.\{8\}\)[0-9a-f:]*/tc=\1../' \
    | sed 's/^/  * /'
  # On-chain expiry is lazy, so a seller that re-lists leaves the dead row
  # behind. It costs nothing - the matcher drops an expired maker inline - but it
  # clutters every depth view, and `expire` is permissionless and idempotent.
  if (( expired > 0 )); then
    echo "  dead rows are not swept automatically:"
    echo "    dexdo orders --data-dir $STATE --note-addr $note --market $MARKET expire <id>"
  fi
  return 0
}

running() { [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; }

# 0 = something is listening on the gateway port. A fact from the kernel, not a
# line in a log.
probe_gateway() {
  local port="${GATEWAY_LISTEN##*:}"
  ss -tln 2>/dev/null | grep -q ":${port}[[:space:]]"
}

SUPERVISOR_PROGRAM="${SUPERVISOR_PROGRAM:-dexdo-seller}"
# supervisord's config directory and extension depend on the distribution:
# Debian/Ubuntu use /etc/supervisor/conf.d/*.conf, the RHEL family uses
# /etc/supervisord.d/*.ini. A hardcoded path only ever worked on our own image.
# SUPERVISOR_CONF_DIR from .env overrides the search for non-standard layouts.
supervisor_conf_path() {
  local dir="${SUPERVISOR_CONF_DIR:-}"
  if [[ -z "$dir" ]]; then
    for d in /etc/supervisor/conf.d /etc/supervisord.d /etc/supervisor.d; do
      [[ -d "$d" ]] && { dir="$d"; break; }
    done
  fi
  [[ -n "$dir" ]] || return 1
  local ext=conf
  [[ "$dir" == /etc/supervisord.d ]] && ext=ini
  echo "$dir/${SUPERVISOR_PROGRAM}.${ext}"
}
SUPERVISOR_CONF="$(supervisor_conf_path || true)"
supervised() { [[ -n "$SUPERVISOR_CONF" && -f "$SUPERVISOR_CONF" ]] && command -v supervisorctl >/dev/null 2>&1; }
sup() { supervisorctl "$@"; }
sup_alive() { sup status "$SUPERVISOR_PROGRAM" 2>/dev/null | grep -qE 'RUNNING|STARTING'; }

# Readiness is checked against a FACT in the log, not an exit code: the process
# is long-lived. It can be ready with a resting offer or a funded buyer route.
wait_ready() {  # $1 - liveness check; $2 - log byte offset captured before launch
  # Look ONLY at lines appended after the start. The log is not truncated between
  # runs, and `grep seller_ready` over the whole file finds yesterday's offer:
  # twice in a row it reported success with an order_id from a previous run while
  # a completely different one was live. A green status that lies is worse than a
  # red one.
  # BYTES, not lines. The line arithmetic here was wrong once already and
  # reported a failed bring-up on a genuinely RESTED offer, because the
  # seller_ready line fell outside the counted window. A byte offset cannot
  # drift that way.
  local from="$2" ready='^(seller_ready|seller_funded_ready) '
  echo "==> waiting for a resting offer or a funded deal, log: $LOG"
  # This takes MINUTES and it is not stuck: supervisord holds the program in
  # STARTING for its whole startsecs (60) before the seller's own work even
  # shows up, and the chain read, the self-probe and the posting add tens of
  # seconds. Silence for that long reads as a hang, so say what is happening.
  local deadline=$(( SECONDS + ${WAIT_TIMEOUT:-300} )) t0=$SECONDS last=""
  until tail -c "+$((from + 1))" "$LOG" 2>/dev/null | grep -E "$ready" >/dev/null; do
    "$1" || { echo "!! the process died, tail of the log:" >&2; tail -40 "$LOG" >&2; return 1; }
    (( SECONDS > deadline )) && { echo "!! did not report readiness within ${WAIT_TIMEOUT:-300}s" >&2; tail -40 "$LOG" >&2; return 1; }
    # The seller's own last line, when it changes: progress, not a spinner.
    local now
    now=$(tail -c "+$((from + 1))" "$LOG" 2>/dev/null | grep -vE '^\s*$' | tail -1 | cut -c1-100)
    if [[ -n "$now" && "$now" != "$last" ]]; then
      printf '    %4ds  %s\n' "$(( SECONDS - t0 ))" "$now"
      last="$now"
    fi
    sleep 3
  done
  "$1" || { echo "!! the process died after reporting readiness" >&2; return 1; }
  tail -c "+$((from + 1))" "$LOG" | grep -E "$ready" | sed -n '1s/^/    /p'
}

case "${1:-}" in

install)
  need_bin
  check_tools
  mkdir -p "$STATE" "$SECRETS" "$ROOT/logs" "$ROOT/bin" "$ROOT/contracts"
  # The note pool stores owner_secret_key_hex in plaintext - that is the key to
  # the money.
  chmod 700 "$STATE" "$SECRETS"
  [[ -f "$CONTRACTS_FILE" ]] || { echo "no $CONTRACTS_FILE - push it with the deploy" >&2; exit 1; }

  # models.json and policy.json are TEMPLATES, and since 29.09.2026 Ansible
  # renders both straight into state/ (roles/seller_gateway/templates/). The
  # sources no longer ship to the box, so this step is skipped when they are
  # absent - but only if the rendered file is already there. A box with
  # neither would otherwise start a seller with no model definition.
  [[ -f "$ROOT/models.json.tmpl" || -f "$MODELS" ]] || {
    echo "no $MODELS, and no models.json.tmpl to build it from." >&2
    echo "The gateway is deployed by Ansible: cd ansible && ansible-playbook seller.yml" >&2
    exit 1; }
  [[ -f "$ROOT/policy.json" || -f "$POLICY" ]] || {
    echo "no $POLICY, and no policy.json to copy into it." >&2
    echo "The gateway is deployed by Ansible: cd ansible && ansible-playbook seller.yml" >&2
    exit 1; }

  if [[ -f "$ROOT/models.json.tmpl" ]]; then
  echo "==> building models.json from .env"
  python3 - "$ROOT/models.json.tmpl" "$MODELS" <<'PY'
import json, os, sys
tmpl, out = sys.argv[1], sys.argv[2]
keys = ["MODEL_KEY","FRAME_MODEL","UPSTREAM_BASE_URL","SERVED_MODEL","API_KEY_ENV",
        "TOKENIZER_FAMILY","PRICE_PER_TICK",
        "FINGERPRINT_PROMPT","FINGERPRINT_EXPECT"]
env = {k: os.environ.get(k, "") for k in keys}
env["MODEL_KEY"] = env["MODEL_KEY"] or "model"
missing = [k for k, v in env.items() if not v]
if missing:
    sys.exit("not set in .env: " + ", ".join(missing))
text = open(tmpl).read()
for k, v in env.items():
    # Via json.dumps: a quote inside the fingerprint prompt must not break the
    # file.
    text = text.replace("@%s@" % k, json.dumps(v)[1:-1] if k not in
                        ("PRICE_PER_TICK",) else v)
json.loads(text)  # fail here, not in the client with an opaque parse error
open(out, "w").write(text)
PY
  fi
  [[ -f "$MODELS" ]] && chmod 600 "$MODELS"
  [[ -f "$ROOT/policy.json" ]] && cp -f "$ROOT/policy.json" "$POLICY"
  [[ -f "$POLICY" ]] && chmod 600 "$POLICY"
  # The provider key: only the VALUE and only here. models.json got the name.
  if [[ -n "${UPSTREAM_API_KEY:-}" ]]; then
    umask 077
    # Keep metrics credentials when refreshing the provider key. Read in a
    # subshell so existing provider variables cannot replace the new key.
    metrics_headers="$(
      [[ ! -f "$SECRETS/upstream.env" ]] || . "$SECRETS/upstream.env"
      printf '%s' "${OTEL_EXPORTER_OTLP_METRICS_HEADERS:-}"
    )"
    {
      printf '%s=%q\n' "$API_KEY_ENV" "$UPSTREAM_API_KEY"
      printf 'OTEL_EXPORTER_OTLP_METRICS_HEADERS=%q\n' "$metrics_headers"
    } > "$SECRETS/upstream.env"
    chmod 600 "$SECRETS/upstream.env"
  fi
  [[ -f "$SECRETS/multisig.key" ]] && chmod 600 "$SECRETS/multisig.key"
  [[ -f "$POOL" ]] && chmod 600 "$POOL"
  echo "==> $("$BIN" --version)"
  echo "==> done: state=$STATE (0700), models.json built"
  ;;

doctor)
  need_bin
  dexdo doctor --data-dir "$STATE" --non-interactive \
    "${market_flag[@]}"
  ;;

notes)
  need_bin
  want="${NOTE_COUNT:-1}"; have="$(pool_size)"
  if (( have >= want )); then
    echo "==> pool holds $have notes, $want needed - nothing to mint"
    exit 0
  fi
  : "${MULTISIG_ADDRESS:?MULTISIG_ADDRESS is not set in .env}"
  [[ -f "$SECRETS/multisig.key" ]] || { echo "no $SECRETS/multisig.key - set MULTISIG_KEY in .env and deploy again" >&2; exit 1; }
  # Minting SPENDS money and is irreversible, so this is a separate step that
  # computes the shortfall rather than "doing it NOTE_COUNT times".
  for _ in $(seq $(( want - have ))); do
    echo "==> minting a ${NOTE_NOMINAL:-N100} note (wallet $MULTISIG_ADDRESS)"
    dexdo note deploy --data-dir "$STATE" --non-interactive \
      --multisig-address "$MULTISIG_ADDRESS" \
      --multisig-private-key "$SECRETS/multisig.key" \
      --nominal "${NOTE_NOMINAL:-N100}" \
      --pool "$POOL"
  done
  chmod 600 "$POOL"
  echo "==> pool holds $(pool_size) notes"
  ;;

provision)
  need_bin
  extra=()
  want="${OFFER_COUNT:-1}"
  [[ "$want" =~ ^[1-9][0-9]*$ ]] || { echo "OFFER_COUNT=$want is not a positive integer" >&2; exit 1; }
  have=0
  if [[ "${2:-}" == "--replace-market" ]]; then
    [[ -f "$MARKET" ]] || { echo "no previous market to replace" >&2; exit 1; }
    (( want == 1 )) || { echo "reprovision replaces one market; OFFER_COUNT=$want is not supported there" >&2; exit 1; }
    extra+=(--replace-market "$MARKET")
  else
    # Counted, not assumed: a run that stopped halfway resumes at the first missing offer and never
    # provisions one twice. The same way `notes` mints the shortfall rather than NOTE_COUNT notes.
    while (( have < want )) && [[ -f "$(market_file $((have + 1)))" ]]; do have=$((have + 1)); done
    if (( have >= want )); then
      echo "==> $MARKET already exists, the market is created:"
      sed 's/^/    /' "$MARKET"
      (( want > 1 )) && echo "    and market-2.json ... market-$want.json: $want offers in all"
      echo "    (to replace unsold offers - ./server.sh reprovision --yes)"
      exit 0
    fi
    # A manifest past the gap would be overwritten by the offer that fills the gap.
    for i in $(seq $((have + 1)) "$want"); do
      [[ ! -f "$(market_file "$i")" ]] || {
        echo "$(market_file "$i") exists but offer $((have + 1)) does not; refusing to overwrite it" >&2; exit 1; }
    done
  fi
  [[ -f "$POOL" ]] || { echo "no note pool - run ./server.sh notes first" >&2; exit 1; }
  note="$(seller_note || true)"
  [[ -n "$note" ]] || { echo "the pool holds no notes at all - ./server.sh notes" >&2; exit 1; }
  [[ "${ALLOW_UNVERIFIED_MODEL:-0}" == 1 ]] && extra+=(--allow-unverified-model)
  # Taken whole or not at all: the choice is written into each deal's own manifest, so the seller
  # needs no flag for it.
  [[ "${ALL_OR_NONE:-0}" == 1 ]] && extra+=(--all-or-none)
  : "${PRICE_PER_TICK:?PRICE_PER_TICK must be set explicitly for provision}"
  check_subscription_volume "${MAX_TICKS:-4}"
  # Every offer is its own TokenContract, derived from (sellerPubkey, nonce): one fixed nonce can
  # make one of them, so several need the client to pick a fresh one each time.
  if (( want > 1 )) && [[ "${NONCE:-1}" != auto ]]; then
    echo "OFFER_COUNT=$want needs NONCE=auto: each offer needs a fresh nonce, NONCE=${NONCE:-1} is one" >&2
    exit 1
  fi
  for i in $(seq $((have + 1)) "$want"); do
    out="$(market_file "$i")"
    # The client checks the note against every offer still to come, this one included, before it
    # deploys anything: a note that cannot carry them all stops the run here, not halfway.
    funds=()
    (( want - i + 1 > 1 )) && funds=(--require-funds-for $((want - i + 1)))
    echo "==> creating market $i of $want: $FRAME_MODEL, nonce ${NONCE:-1}, price ${PRICE_PER_TICK} SHELL/tick, ${MAX_TICKS:-4} ticks"
    dexdo provision --data-dir "$STATE" --non-interactive \
      --note-addr "$note" \
      --frame-model "$FRAME_MODEL" \
      --nonce "${NONCE:-1}" \
      --price-per-tick "$PRICE_PER_TICK" \
      --max-ticks "${MAX_TICKS:-4}" \
      --policy "$POLICY" \
      --output "$out" "${funds[@]}" "${extra[@]}"
    sed 's/^/    /' "$out"
  done
  ;;

reprovision)
  # Keep the old manifest usable if cancellation, a buyer match, or provisioning fails. The CLI
  # holds the seller pool lock, retires unsold capacity, and preserves paid recovery before deploy.
  [[ "${2:-}" == "--yes" ]] || { echo "this replaces the old unsold offers; stop the seller first. Repeat: $0 reprovision --yes" >&2; exit 2; }
  [[ -f "$MARKET" ]] || { echo "no previous market - run $0 provision" >&2; exit 1; }
  cp "$MARKET" "$MARKET.$(date +%Y%m%d-%H%M%S).bak"
  "$0" provision --replace-market
  ;;

bringup)
  "$0" doctor
  "$0" notes
  "$0" provision
  ;;

supervise)
  # SUPERSEDED 29.09.2026: the program config is a template with two
  # substitutions, and Ansible renders it straight into supervisord's config
  # directory (roles/seller_gateway, task "Install the supervisord program
  # config"). The template no longer ships to the box, so this verb has
  # nothing to read - it says so instead of failing on a missing file.
  [[ -f "$ROOT/dexdo-seller.supervisor.conf" ]] || {
    echo "supervise: the template is not here - supervisord is configured by Ansible." >&2
    echo "  cd ansible && ansible-playbook seller.yml --limit <host>" >&2
    exit 2
  }
  # Install the supervisord config. Done HERE rather than in deploy.sh: the
  # directory depends on the distribution and is only visible from the server.
  command -v supervisorctl >/dev/null 2>&1 || { echo "supervisorctl not found" >&2; exit 1; }
  conf="$(supervisor_conf_path)" || {
    echo "could not find the supervisord config directory." >&2
    echo "Looked in: /etc/supervisor/conf.d, /etc/supervisord.d, /etc/supervisor.d." >&2
    echo "Set SUPERVISOR_CONF_DIR=<directory> in .env." >&2
    exit 1
  }
  [[ -w "$(dirname "$conf")" ]] || { echo "no write permission on $(dirname "$conf") - root is required" >&2; exit 1; }
  echo "==> configuring supervisord: $conf (program $SUPERVISOR_PROGRAM)"
  sed -e "s|@DEPLOY_DIR@|$ROOT|g" -e "s|@PROGRAM@|$SUPERVISOR_PROGRAM|g" \
      "$ROOT/dexdo-seller.supervisor.conf" > "$conf"
  supervisorctl reread >/dev/null && supervisorctl update >/dev/null
  ;;

run)
  # Foreground: supervisord owns the process. No setsid, no pidfile.
  need_bin
  auto_replenish_option "${@:2}"
  load_secrets
  build_args
  echo "==> seller: $FRAME_MODEL, gateway $GATEWAY_LISTEN -> $(resolve_advertise)"
  command=("$BIN" "${ARGS[@]}")
  if [[ "$AUTO_REPLENISH_REQUESTED" == 1 ]]; then
    command=(python3 "$ROOT/auto-replenish.py" "$ROOT" "${ARGS[@]}")
  fi
  if [[ "$AUTO_TOPUP_REQUESTED" == 1 ]]; then
    exec python3 "$ROOT/auto-topup.py" "$ROOT" --seller-command "${command[@]}"
  fi
  exec "${command[@]}"
  ;;

start)
  need_bin
  auto_replenish_option "${@:2}"
  if supervised; then
    if [[ "$AUTO_REPLENISH_REQUESTED" == 1 && "${AUTO_REPLENISH:-0}" != 1 ]]; then
      echo "managed start: set AUTO_REPLENISH=1 in .env (seller_gateway_auto_replenish: 1 in Ansible), then start" >&2
      exit 2
    fi
    if [[ "$AUTO_TOPUP_REQUESTED" == 1 && "${AUTO_TOPUP:-0}" != 1 ]]; then
      echo "managed start: set AUTO_TOPUP=1 in .env (seller_gateway_auto_topup: 1 in Ansible), then start" >&2
      exit 2
    fi
    if sup_alive && probe_gateway; then echo "already running and the gateway answers"; exit 0; fi
    echo "==> supervisord: starting $SUPERVISOR_PROGRAM"
    from=0
    [[ -f "$LOG" ]] && from=$(stat -c%s "$LOG")
    sup start "$SUPERVISOR_PROGRAM" || true
    wait_ready sup_alive "$from" || exit 1
    exit 0
  fi
  if running; then echo "already running, pid $(cat "$PIDFILE")"; exit 0; fi
  load_secrets
  build_args
  mkdir -p "$(dirname "$LOG")"
  [[ -f "$LOG" && $(stat -c%s "$LOG") -gt 104857600 ]] && mv "$LOG" "$LOG.1"
  from=0
  [[ -f "$LOG" ]] && from=$(stat -c%s "$LOG")
  echo "==> seller: $FRAME_MODEL, gateway $GATEWAY_LISTEN -> $(resolve_advertise)"
  if [[ "$AUTO_REPLENISH_REQUESTED" == 1 || "$AUTO_TOPUP_REQUESTED" == 1 ]]; then
    options=()
    [[ "$AUTO_REPLENISH_REQUESTED" == 1 ]] && options+=(--auto-replenish)
    [[ "$AUTO_TOPUP_REQUESTED" == 1 ]] && options+=(--auto-topup)
    setsid nohup "$BASH" "$ROOT/server.sh" run "${options[@]}" >>"$LOG" 2>&1 &
  else
    setsid nohup "$BIN" "${ARGS[@]}" >>"$LOG" 2>&1 &
  fi
  echo $! > "$PIDFILE"
  wait_ready running "$from" || { running || rm -f "$PIDFILE"; exit 1; }
  ;;

stop)
  # SIGINT, not KILL: the seller needs to pull its offer off the book. An offer
  # left resting after the process dies is a match nobody can serve.
  # Order matters: cancel the offer first, while the seller is still alive and
  # able to serve a sudden match, and only then bring the process down.
  cancel_result=0
  cancel_orders || cancel_result=$?
  if supervised; then
    echo "==> supervisord: stopping $SUPERVISOR_PROGRAM"
    sup stop "$SUPERVISOR_PROGRAM"; exit "$cancel_result"
  fi
  if ! running; then echo "not running"; rm -f "$PIDFILE"; exit "$cancel_result"; fi
  pid="$(cat "$PIDFILE")"
  echo "==> stopping pid $pid (SIGINT, giving it time to cancel the offer)"
  kill -INT "$pid" 2>/dev/null || true
  for _ in $(seq 60); do running || break; sleep 1; done
  if running; then
    echo "    did not exit within 60s, sending TERM"
    kill -TERM -- "-$pid" 2>/dev/null || true
  fi
  rm -f "$PIDFILE"
  echo "==> stopped"
  exit "$cancel_result"
  ;;

restart)
  [[ $# == 1 ]] || { echo "restart accepts no flags; set AUTO_REPLENISH in .env before restarting" >&2; exit 2; }
  "$0" stop; "$0" start
  ;;

status)
  if supervised; then echo "supervisord: $(sup status "$SUPERVISOR_PROGRAM")"
  elif running;   then echo "process: alive (pid $(cat "$PIDFILE"))"
  else                 echo "process: not running"; fi
  if [[ -f "$MARKET" ]]; then
    echo "market:  $(python3 -c "import json;m=json.load(open('$MARKET'));print(m['frame_model'],m['token_contract'])")"
  else
    echo "market:  not created"
  fi
  echo "pool:    $(pool_size) notes"
  # The last one, not the first: we care about the current run, not the oldest.
  last_ready="$(grep -E '^(seller_ready|seller_funded_ready) ' "$LOG" 2>/dev/null | tail -1 || true)"
  # Named for what it is: the FIRST post of this run, not the current offer.
  # After the first TTL it no longer describes anything that is on the book.
  [[ -n "$last_ready" ]] && echo "first:   $last_ready" || echo "first:   not announced in the log"
  need_bin
  book_orders
  note="$(seller_note 2>/dev/null || true)"
  # `offers in book:` is dropped: on a real chain it is a hardcoded zero, and
  # book_orders above has just printed the truth. Everything else monitor prints
  # - the note tree, exposure, deals, per-model accounting - it reads for real.
  [[ -n "$note" ]] && dexdo monitor --data-dir "$STATE" --non-interactive \
    "${endpoint_flag[@]}" "${market_flag[@]}" \
    --note-addr "$note" 2>/dev/null | grep -v '^offers in book:' || true
  ;;

cancel) cancel_orders ;;

logs) tail -n "${2:-100}" -f "$LOG" ;;

endpoint)
  # Through a variable rather than substituting straight into echo: there a
  # failing resolve_advertise would print "https://" and still return zero.
  adv="$(resolve_advertise)"
  echo "https://$adv"
  ;;

fingerprint)
  # The fingerprint is SHA-256 over the certificate DER. It travels in the
  # handover next to the address, and the buyer pins on exactly that: there is
  # no PKI here at all. The certificate survives restarts, so the fingerprint
  # does not change either.
  # `|| true`: under pipefail a failing find (the directory does not exist yet)
  # would abort the script silently, before the clear message below.
  pem="$(find "$STATE/deals/seller-pool" -name gateway.pem 2>/dev/null | head -1 || true)"
  [[ -n "$pem" ]] || { echo "the certificate does not exist yet - the seller has never run" >&2; exit 1; }
  openssl x509 -in "$pem" -outform DER | sha256sum | awk '{print $1}'
  ;;

*) echo "usage: $0 {install|doctor|notes|provision|reprovision|bringup|supervise|start|stop|restart|status|cancel|logs|run|endpoint|fingerprint}" >&2; exit 2 ;;
esac
