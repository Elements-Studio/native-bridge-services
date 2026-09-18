#!/bin/sh
# Lower an Ethereum -> Starcoin bridge route limit (USDT -> StarUSDT).
#
#   ./set-usdt-in-limit.sh --admin-key K --signer-key S               # rehearse (default)
#   ./set-usdt-in-limit.sh --admin-key K --signer-key S --execute     # broadcast
#
# Every key is an argument. The script holds none, reads none from a keys directory,
# assumes no path, and bakes in no address or signature -- the bridge account is
# derived from the admin key you pass, so nothing here pins it to one deployment.
#
#   --admin-key   the @Bridge account key. Signs and pays for the Starcoin transaction.
#                 Bridge.move:482 asserts Signer::address_of(bridge_admin) == @Bridge,
#                 so only this key can submit the update. Any key type.
#   --signer-key  a committee key with >= 5001 voting power (Message.move:655). Signs the
#                 governance message offline -- no network, no gas. Must be secp256k1;
#                 the committee verifies by recovering an EVM address from the signature.
#   --eth-key     optional. bridge-cli insists on a secp256k1 key for its EVM provider even
#                 though nothing on this path is sent to Ethereum. Pass one to use it,
#                 otherwise a throwaway is generated and deleted with the temp dir.
#
# Pure POSIX sh. Everything it runs, in full:
#   - sh, and the coreutils basename cat chmod dirname grep mktemp sed tr
#   - the starcoin-bridge-cli binary
#   - two network endpoints: STC_RPC and ETH_RPC (see below)
# No python, no jq, no curl, no awk, no bc.
#
# ETH_RPC is required even though nothing is ever sent to Ethereum. The CLI's
# BridgeCliConfig::load() unconditionally resolves committee() and limiter() on
# ETH_BRIDGE_PROXY (bridge-cli/src/lib.rs:496-520), so that endpoint must answer
# before the transaction is even built. ETH_RPC and ETH_BRIDGE_PROXY must name the
# same chain, or the load fails with an ethers error that says nothing about limits.
#
# The state read is the CLI's own `view-starcoin-bridge`, which needs no key and no
# config, so preflight happens before any key is handed to the config-building path.
set -eu

# The nonce is read from the chain, never configured: Move requires seq_num to be
# exactly the next value, so a hand-supplied one can only ever be stale. The rest are
# the deployment's, all overridable, none of them secret. Limits are 8-decimal USD --
# Limiter.move:20 USD_VALUE_MULTIPLIER = 100000000. The "4 DP" comments in
# bridge/src/types.rs:299 and Limiter.move:37 are stale; do not size these from them.
UPDATE_BRIDGE_LIMIT=3                      # MessageTypes.move; not a deployment value
SENDING_CHAIN=${SENDING_CHAIN:-10}         # Ethereum
RECEIVING_CHAIN=${RECEIVING_CHAIN:-0}      # Starcoin
ROUTE="$SENDING_CHAIN->$RECEIVING_CHAIN"
NEW_LIMIT=${NEW_LIMIT:-100000000000}       # $1,000 at 8 DP
OLD_LIMIT=${OLD_LIMIT:-500000000000000}    # $5,000,000 at 8 DP

STC_RPC=${STC_RPC:-http://main.seed.starcoin.org:9850}
# Unavoidable: BridgeCliConfig::load() resolves committee()/limiter() on the ETH proxy
# over the wire (bridge-cli/src/lib.rs:496-520), on every command, Starcoin-only or not.
# Nothing on this path signs or sends to Ethereum, so a public endpoint is enough --
# do not point it at the project's funded Alchemy key. These two values are a matched
# pair: a mainnet URL with a Sepolia proxy (or the reverse) fails inside load().
ETH_RPC=${ETH_RPC:-https://ethereum-rpc.publicnode.com}
ETH_BRIDGE_PROXY=${ETH_BRIDGE_PROXY:-0x4f6dCd85eDc3C3C323AAb9eFDaC176A563cb85d2}

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

die() { echo "ABORT: $*" >&2; exit 1; }
step() { echo "==> $*"; }

# 8-DP USD, rendered with pure shell string ops (no awk, no bc).
# Stripping the last 8 chars leaves whole dollars; the first 2 of the remainder are
# the cents. The left-pad matters: `${v%????????}` silently no-ops on a value shorter
# than 8 digits, which would turn $0.01 into $1000000.00. Padding to 9 guarantees the
# strip always lands and always leaves at least one digit.
usd() {
  _v=$1
  while [ ${#_v} -lt 9 ]; do _v=0$_v; done
  _whole=${_v%????????}
  _frac=${_v#"$_whole"}
  printf '$%s.%s' "$_whole" "${_frac%??????}"
}

# Resolve a key path to absolute: it goes into a config the CLI reads later, from a
# temp dir, so a relative path would resolve against the wrong directory.
abspath() { printf '%s/%s' "$(CDPATH= cd -- "$(dirname -- "$1")" && pwd)" "$(basename -- "$1")"; }

usage() {
  cat <<'USAGE'
usage: set-usdt-in-limit.sh --admin-key <path> --signer-key <path> [options]

  Lowers the Ethereum -> Starcoin route limit from $5,000,000 to $1,000.
  All keys are arguments; the script stores none and assumes no key location.

  --admin-key <path>   the @Bridge account key. It must control the bridge account
                       or the chain will reject the transaction. Its address is read
                       from the key, never configured.
  --signer-key <path>  a committee key holding >= 5001 voting power. Signs the
                       governance message offline. Must be secp256k1 -- the
                       committee recovers an EVM address from the signature.
  --eth-key <path>     optional secp256k1 key for bridge-cli's EVM provider. Omit it
                       and a throwaway is generated. Nothing reaches Ethereum either
                       way, so this key never signs or pays for anything.
  --execute            broadcast. Without it the script runs every check, signs,
                       prints the plan and the signature, and stops before sending.

  env (mainnet defaults shown):
    BRIDGE_CLI       path to starcoin-bridge-cli if it is not on PATH
    STC_RPC          http://main.seed.starcoin.org:9850
    SENDING_CHAIN    10        RECEIVING_CHAIN  0
    NEW_LIMIT        100000000000    OLD_LIMIT  500000000000000
                     limits are 8-decimal USD: $1,000 => 100000000000

  requires these two to reach each other, and to be on the SAME chain. Nothing is
  ever signed or sent to Ethereum -- the CLI merely reads committee()/limiter() off
  the ETH proxy before it builds the Starcoin transaction. A mainnet URL paired with
  a Sepolia proxy fails inside the CLI, before the limit is even looked at.
    ETH_RPC           https://ethereum-rpc.publicnode.com
    ETH_BRIDGE_PROXY  0x4f6dCd85eDc3C3C323AAb9eFDaC176A563cb85d2

  examples:

    mainnet -- rehearse first, then broadcast. Without --execute nothing is sent,
    and the signature is still printed so it can be checked against a second run.
        ./set-usdt-in-limit.sh \
          --admin-key ~/keys/starcoin_client.key \
          --signer-key ~/keys/member1.key

        ./set-usdt-in-limit.sh \
          --admin-key ~/keys/starcoin_client.key \
          --signer-key ~/keys/member1.key \
          --execute

    halley testnet -- same Move code path, route 11->1 instead of 10->0. The
    deployment ships its own bridge-cli-config.yaml; take the two ETH values from
    it, and its starcoin-bridge-proxy-address is the address --admin-key resolves to.
        ETH_RPC=https://ethereum-sepolia-rpc.publicnode.com \
        ETH_BRIDGE_PROXY=0xCB8286D34Af287DDA3491965a8586770dADE03c6 \
        STC_RPC=http://halley1.seed.starcoin.org:9850 \
        SENDING_CHAIN=11 RECEIVING_CHAIN=1 \
        OLD_LIMIT=15000000000000 NEW_LIMIT=100000000000 \
        ./set-usdt-in-limit.sh \
          --admin-key ~/keys/starcoin_client.key \
          --signer-key ~/keys/committee1.key \
          --execute

    passing --eth-key is optional in all of the above; omit it and a throwaway is
    generated, since no key of that kind ever signs anything here.
USAGE
}

# --- arguments ---------------------------------------------------------------

KEY=""
SIGNER=""
ETH_KEY=""
EXECUTE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --admin-key)  [ $# -ge 2 ] || die "--admin-key needs a value";  KEY=$2;     shift 2 ;;
    --signer-key) [ $# -ge 2 ] || die "--signer-key needs a value"; SIGNER=$2;  shift 2 ;;
    --eth-key)    [ $# -ge 2 ] || die "--eth-key needs a value";    ETH_KEY=$2; shift 2 ;;
    --execute)    EXECUTE=1; shift ;;
    -h|--help)    usage; exit 0 ;;
    *) die "unknown argument: $1
$(usage)" ;;
  esac
done
[ -n "$KEY" ] || die "no --admin-key given
$(usage)"
[ -n "$SIGNER" ] || die "no --signer-key given
$(usage)"
for f in "$KEY" "$SIGNER" ${ETH_KEY:+"$ETH_KEY"}; do
  [ -f "$f" ] || die "no such key file: $f"
done
KEY=$(abspath "$KEY")
SIGNER=$(abspath "$SIGNER")
[ -z "$ETH_KEY" ] || ETH_KEY=$(abspath "$ETH_KEY")

# --- locate the CLI: $BRIDGE_CLI, then PATH, then the usual build dirs --------

CLI=${BRIDGE_CLI:-}
if [ -z "$CLI" ]; then
  CLI=$(command -v starcoin-bridge-cli 2>/dev/null || true)
fi
if [ -z "$CLI" ]; then
  for cand in \
    "$HERE/starcoin-bridge-cli" \
    "$HERE/../target/release/starcoin-bridge-cli" \
    "$HERE/../target/debug/starcoin-bridge-cli"
  do
    if [ -x "$cand" ]; then CLI=$cand; break; fi
  done
fi
[ -n "$CLI" ] || die "cannot find starcoin-bridge-cli.
    Point at it explicitly:
        BRIDGE_CLI=/path/to/starcoin-bridge-cli $0 --admin-key $KEY --signer-key $SIGNER"

echo "    cli  $CLI"
echo "    rpc  $STC_RPC"

# --- everything from here touches key material --------------------------------

umask 077
WORK=$(mktemp -d)   # mktemp -d already yields 0700; umask covers what it creates inside
trap 'rm -rf "$WORK"' EXIT INT TERM

step "checking the admin key"
EXAMINE=$("$CLI" examine-key "$KEY") || die "examine-key failed on $KEY"
BRIDGE_ADMIN=$(printf '%s\n' "$EXAMINE" | sed -n 's/^Starcoin address: //p')
echo "    $KEY"
echo "    type    $(printf '%s\n' "$EXAMINE" | sed -n 's/^Key type: //p')"
echo "    address ${BRIDGE_ADMIN:-?}"
[ -n "$BRIDGE_ADMIN" ] || die "could not read a Starcoin address out of $KEY"
# Derived from the key, not configured. A key that does not control the bridge still
# yields an address here -- the route assertion below is what rejects it, because
# view-starcoin-bridge reads that address as the bridge account and finds no such route.

step "checking the signer key"
SIGN_EXAMINE=$("$CLI" examine-key "$SIGNER") || die "examine-key failed on $SIGNER"
SIGN_TYPE=$(printf '%s\n' "$SIGN_EXAMINE" | sed -n 's/^Key type: //p')
echo "    $SIGNER"
echo "    type    ${SIGN_TYPE:-?}"
[ "$SIGN_TYPE" = "Secp256k1" ] || die \
  "the signer key is ${SIGN_TYPE:-not a key}, but a committee signature must be secp256k1.
    Committee::verify_signatures recovers an EVM address from the signature, so any
    other key type can never verify."
# Voting power is deliberately not checked here. It is a property of the on-chain
# committee membership, not of the key file, and the chain is the only authority on it:
# a signer holding too little is rejected at execution. A wrong key is a failed
# transaction, never a wrong limit.

if [ -n "$ETH_KEY" ]; then
  step "checking the EVM provider key"
  ETH_TYPE=$("$CLI" examine-key "$ETH_KEY" | sed -n 's/^Key type: //p')
  echo "    $ETH_KEY"
  echo "    type    ${ETH_TYPE:-?}"
  [ "$ETH_TYPE" = "Secp256k1" ] || die \
    "--eth-key must be secp256k1; bridge-cli builds an ethers provider from it."
else
  # Nothing on this path is ever sent to Ethereum, so this key holds nothing and signs
  # nothing -- generating one keeps the operator from having to protect a third key.
  step "generating a throwaway EVM provider key"
  ETH_KEY=$WORK/evm-signer.key
  "$CLI" create-bridge-client-key "$ETH_KEY" --use-ecdsa \
    || die "could not generate a throwaway secp256k1 key"
  chmod 600 "$ETH_KEY"
  echo "    $ETH_KEY (discarded with the temp dir)"
fi

# --- live state, read once and asserted on ------------------------------------
#
# view-starcoin-bridge prints pretty JSON and needs no key and no config. Flatten it
# and match fixed substrings. If the CLI ever reorders its fields these matches stop
# firing and we abort -- the failure direction is safe, never permissive.

RAW=""
STATE=""

read_state() {
  RAW=$("$CLI" view-starcoin-bridge \
          --starcoin-bridge-rpc-url "$STC_RPC" \
          --starcoin-bridge-proxy-address "$BRIDGE_ADMIN" 2>&1) || return 1
  STATE=$(printf '%s' "$RAW" | tr -d ' \n\t')
  case "$STATE" in
    *'"inner"'*) return 0 ;;
    *) return 1 ;;
  esac
}

need_state() {
  read_state || die "view-starcoin-bridge failed for $BRIDGE_ADMIN:
$(printf '%s' "$RAW" | sed -n '1,15p')"
}

assert_route() {
  want=$1
  step "route $ROUTE limit should be $want ($(usd "$want"))"
  need_state
  if ! printf '%s' "$STATE" | grep -qF \
       "\"source\":$SENDING_CHAIN,\"destination\":$RECEIVING_CHAIN,\"limit\":$want"; then
    # Scope to transfer_limit before splitting. transfer_records carries the same
    # source/destination pair but a total_amount instead of a limit, and an unscoped
    # split straddles the array boundary and reports a neighbouring route's limit.
    live=$(printf '%s' "$STATE" \
             | sed -n 's/.*"transfer_limit":\[\(.*\)\],"transfer_records".*/\1/p' \
             | sed 's/},{/}\n{/g' \
             | grep -F "\"source\":$SENDING_CHAIN,\"destination\":$RECEIVING_CHAIN," \
             | sed -n 's/.*"limit":\([0-9]*\).*/\1/p')
    die "route $ROUTE is ${live:-<absent>}, expected $want ($(usd "$want")).
    Either it was already changed, or the admin key does not control the bridge
    account (route $ROUTE is not under $BRIDGE_ADMIN), or the CLI's output format
    moved. Investigate before retrying."
  fi
  echo "    ok: $want  ($(usd "$want"))"
}

# view-starcoin-bridge copies every entry of sequence_nums with no zero-filtering
# (bridge-cli/src/main.rs:715), so an ABSENT LimitUpdate entry really does mean the
# counter is still 0. That is what makes this readable in pure shell.
live_nonce() {
  nonces=$(printf '%s' "$STATE" | sed -n 's/.*"nonces":\({[^}]*}\).*/\1/p')
  [ -n "$nonces" ] || die "no nonces object in view-starcoin-bridge output:
$STATE"
  case "$nonces" in
    *LimitUpdate*) printf '%s' "$nonces" | sed -n 's/.*"LimitUpdate":\([0-9]*\).*/\1/p' ;;
    *) echo 0 ;;
  esac
}

assert_route "$OLD_LIMIT"

step "reading the next limit-update nonce (sequence_nums[$UPDATE_BRIDGE_LIMIT])"
NONCE=$(live_nonce)
echo "    ok: LimitUpdate=$NONCE"
# Read it, then sign with it. Taking the nonce as an argument instead is how a message
# ends up signed for a sequence the chain has already moved past -- Move requires
# seq_num to be exactly the next value, and anything else aborts.

step "signing the message with $SIGNER"
SIGN_OUT=$("$CLI" governance-sign \
  --key-path "$SIGNER" \
  --starcoin-chain-id "$RECEIVING_CHAIN" \
  update-limit \
  --nonce "$NONCE" \
  --sending-chain "$SENDING_CHAIN" \
  --new-usd-limit "$NEW_LIMIT" 2>&1) \
  || die "governance-sign failed:
$(printf '%s' "$SIGN_OUT" | sed -n '1,15p')"
# Exactly one whole line of 130 hex chars. The rest of that banner is indented by two
# spaces too, so a looser match would pick up "  Nonce: 5".
SIG=$(printf '%s\n' "$SIGN_OUT" | sed -n 's/^  \([0-9a-f]\{130\}\)$/\1/p')
case "$SIG" in
  "") die "could not find a 65-byte signature in governance-sign output:
$(printf '%s' "$SIGN_OUT" | sed -n '1,20p')" ;;
  *"
"*) die "governance-sign printed more than one signature; refusing to guess which one
    is for nonce $NONCE and route $ROUTE." ;;
esac
echo "    signed for nonce $NONCE, route $ROUTE"
echo "    $SIG"

CFG=$WORK/bridge-cli-config.yaml
cat >"$CFG" <<EOF
starcoin-bridge-rpc-url: $STC_RPC
starcoin-bridge-proxy-address: '$BRIDGE_ADMIN'
starcoin-bridge-key-path: $KEY
eth-rpc-url: $ETH_RPC
eth-bridge-proxy-address: '$ETH_BRIDGE_PROXY'
eth-key-path: $ETH_KEY
EOF

step "plan"
echo "    route $ROUTE:  $(usd "$OLD_LIMIT")  ->  $(usd "$NEW_LIMIT")"
echo "    message nonce $NONCE"
echo "    submitted by $BRIDGE_ADMIN as Bridge::execute_update_limit_single"

if [ -z "$EXECUTE" ]; then
  echo
  echo "REHEARSAL ONLY - nothing was sent."
  echo "    to broadcast: $0 --admin-key $KEY --signer-key $SIGNER --execute"
  exit 0
fi

step "broadcasting"
"$CLI" governance-execute \
  --config-path "$CFG" \
  --starcoin-chain-id "$RECEIVING_CHAIN" \
  --signatures "$SIG" \
  update-limit \
  --nonce "$NONCE" \
  --sending-chain "$SENDING_CHAIN" \
  --new-usd-limit "$NEW_LIMIT"

# Read the chain back rather than trusting the CLI's exit code.
assert_route "$NEW_LIMIT"

step "the update landed (the counter should now be $((NONCE + 1)))"
need_state
LIVE=$(live_nonce)
[ "$LIVE" = "$((NONCE + 1))" ] || die "the transaction was submitted but the limit-update counter is $LIVE, expected $((NONCE + 1)).
    Investigate before retrying -- a second attempt would abort on nonce."
echo "    ok: LimitUpdate=$LIVE"

echo
echo "OK - the $ROUTE route is now capped at $(usd "$NEW_LIMIT") per rolling 24h."
