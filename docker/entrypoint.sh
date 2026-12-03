#!/bin/sh
# Container entrypoint: the gateway plus the services bundled from services/.
#
# Each bundled service keeps its own listener; the gateway publishes the public
# paths of the services it actually started (see router/service_proxy.go). When
# a service cannot start, its routes stay on the gateway instead of returning a
# proxy error, so a partially configured deployment still serves the dashboard.
set -eu

BIN_DIR="${SERVICES_BIN_DIR:-/usr/local/bin}"
GATEWAY_BIN="${GATEWAY_BIN:-/new-api}"
DATA_DIR="${SERVICES_DATA_DIR:-/data}"
MAX_ATTEMPTS="${SERVICES_MAX_RESTART_ATTEMPTS:-0}"
MAX_BACKOFF_SECONDS=60
READY_TIMEOUT_SECONDS="${SERVICES_READY_TIMEOUT_SECONDS:-30}"
HEALTHY_UPTIME_SECONDS="${SERVICES_HEALTHY_UPTIME_SECONDS:-60}"
HEALTHCHECK_INTERVAL_SECONDS="${SERVICES_HEALTHCHECK_INTERVAL_SECONDS:-30}"
HEALTHCHECK_FAILURES="${SERVICES_HEALTHCHECK_FAILURES:-3}"

case "$MAX_ATTEMPTS" in '' | *[!0-9]*) MAX_ATTEMPTS=0 ;; esac
case "$READY_TIMEOUT_SECONDS" in '' | *[!0-9]*) READY_TIMEOUT_SECONDS=30 ;; esac
case "$HEALTHY_UPTIME_SECONDS" in '' | *[!0-9]*) HEALTHY_UPTIME_SECONDS=60 ;; esac
case "$HEALTHCHECK_INTERVAL_SECONDS" in '' | *[!0-9]*) HEALTHCHECK_INTERVAL_SECONDS=30 ;; esac
case "$HEALTHCHECK_FAILURES" in '' | *[!0-9]*) HEALTHCHECK_FAILURES=3 ;; esac

log() { printf '[bundled-services] %s\n' "$*"; }

value_of() { printenv "$1" 2>/dev/null || true; }

mkdir -p "$DATA_DIR" 2>/dev/null || true

# The bundled services load $DATA_DIR/.env themselves, but this script decides
# which of them start, so it has to see the same file. A variable that already
# exists in the process environment is kept, matching the gateway's own loading.
load_env_file() {
	file="$DATA_DIR/.env"
	[ -f "$file" ] || return 0
	loaded=0
	while IFS= read -r line || [ -n "$line" ]; do
		case "$line" in
		'' | '#'*) continue ;;
		esac
		line="${line#export }"
		case "$line" in
		*=*) ;;
		*) continue ;;
		esac
		key="$(printf '%s' "${line%%=*}" | tr -d '[:space:]')"
		case "$key" in
		'' | [!A-Za-z_]*) continue ;;
		esac
		value="$(printf '%s' "${line#*=}" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
		case "$value" in
		'"'*'"') value="${value#\"}" && value="${value%\"}" ;;
		"'"*"'") value="${value#\'}" && value="${value%\'}" ;;
		esac
		eval "current=\${$key-}"
		if [ -n "$current" ]; then
			continue
		fi
		eval "export $key=\"\$value\""
		loaded=$((loaded + 1))
	done <"$file"
	if [ "$loaded" -gt 0 ]; then
		log "loaded $loaded value(s) from $file"
	fi
}
load_env_file

# Every bundled service listens on a loopback port next to the gateway, so a
# deployment that changes PORT keeps working without restating service
# addresses; the *_LISTEN_ADDR variables still override each one.
PORT="${PORT:-3000}"
case "$PORT" in
'' | *[!0-9]*) PORT=3000 ;;
esac
export PORT
service_port() { printf '%s' "$((PORT + $1))"; }

# invitations needs the new-api database and its own tables, both over
# PostgreSQL, and SQL_DSN already holds a PostgreSQL URL. A deployment that
# only sets SQL_DSN therefore needs no separate database variable.
sql_dsn="$(value_of SQL_DSN)"
case "$sql_dsn" in
postgres://* | postgresql://*) ;;
*) sql_dsn="" ;;
esac
if [ -z "$(value_of NEWAPI_DATABASE_URL)" ] && [ -n "$sql_dsn" ]; then
	export NEWAPI_DATABASE_URL="$sql_dsn"
fi
if [ -z "$(value_of INVITATIONS_DATABASE_URL)" ]; then
	invitations_db="$(value_of DATABASE_URL)"
	case "$invitations_db" in
	postgres://* | postgresql://*) ;;
	*) invitations_db="$(value_of NEWAPI_DATABASE_URL)" ;;
	esac
	if [ -n "$invitations_db" ]; then
		export INVITATIONS_DATABASE_URL="$invitations_db"
		if [ "$invitations_db" = "$(value_of NEWAPI_DATABASE_URL)" ]; then
			log "invitations keeps its tables in the new-api database; set INVITATIONS_DATABASE_URL to give it its own"
		fi
	fi
fi

probe_http() {
	address="$1"
	path="$2"
	if command -v wget >/dev/null 2>&1; then
		wget -q -S --tries=1 -O /dev/null -T 3 "http://$address$path" 2>&1 | grep -Eq 'HTTP/[0-9.]+[[:space:]]+[1-4][0-9][0-9]'
		return $?
	fi
	if command -v curl >/dev/null 2>&1; then
		curl -sS -o /dev/null -D - -m 3 "http://$address$path" 2>&1 | grep -Eq 'HTTP/[0-9.]+[[:space:]]+[1-4][0-9][0-9]'
		return $?
	fi
	return 0
}

# wait_ready returns as soon as the service answers HTTP, so the first proxied
# request is not a race against the service's startup.
wait_ready() {
	name="$1"
	address="$2"
	path="$3"
	if ! command -v wget >/dev/null 2>&1 && ! command -v curl >/dev/null 2>&1; then
		log "neither wget nor curl is available; not probing $name"
		return 0
	fi
	waited=0
	while [ "$waited" -lt "$READY_TIMEOUT_SECONDS" ]; do
		if probe_http "$address" "$path"; then
			log "$name is listening on $address"
			return 0
		fi
		sleep 1
		waited=$((waited + 1))
	done
	log "$name did not answer within ${READY_TIMEOUT_SECONDS}s; the gateway reports 502 until it does"
	return 0
}

# The services read overlapping variable names (DATABASE_URL, LISTEN_ADDR,
# BASE_PATH) with different meanings, so this container maps its per-service
# variables onto each service here instead of letting one value leak into two
# processes. Every value still falls back to the name the standalone service
# documented, so an environment migrated from the separate deployments keeps
# working as long as the shared names do not disagree.
run_ai_bridge() {
	export AI_BRIDGE_LISTEN_ADDR="${AI_BRIDGE_LISTEN_ADDR:-127.0.0.1:$(service_port 1)}"
	export AI_BRIDGE_ADMIN_CONFIG_FILE="${AI_BRIDGE_ADMIN_CONFIG_FILE:-$DATA_DIR/ai-bridge/admin-config.env}"
	# ai-bridge forwards to the gateway next to it, so its upstream follows PORT.
	export AI_BRIDGE_UPSTREAM_BASE_URL="${AI_BRIDGE_UPSTREAM_BASE_URL:-http://127.0.0.1:$PORT}"
	export AI_BRIDGE_CYBER_POLICY_BLACKLIST_FILE="${AI_BRIDGE_CYBER_POLICY_BLACKLIST_FILE:-$DATA_DIR/ai-bridge/black.txt}"
	export AI_BRIDGE_CYBER_POLICY_BLACK_LOG_FILE="${AI_BRIDGE_CYBER_POLICY_BLACK_LOG_FILE:-$DATA_DIR/ai-bridge/black_log}"
	export AI_BRIDGE_CYBER_POLICY_IP_BLACKLIST_FILE="${AI_BRIDGE_CYBER_POLICY_IP_BLACKLIST_FILE:-$DATA_DIR/ai-bridge/black_ip}"
	export AI_BRIDGE_CYBER_POLICY_WHITELIST_FILE="${AI_BRIDGE_CYBER_POLICY_WHITELIST_FILE:-$DATA_DIR/ai-bridge/white.txt}"
	export AI_BRIDGE_CYBER_POLICY_WHITE_LOG_FILE="${AI_BRIDGE_CYBER_POLICY_WHITE_LOG_FILE:-$DATA_DIR/ai-bridge/white_log}"
	export AI_BRIDGE_502_LOG_DIR="${AI_BRIDGE_502_LOG_DIR:-$DATA_DIR/ai-bridge/log/502}"
	export AI_BRIDGE_503_LOG_DIR="${AI_BRIDGE_503_LOG_DIR:-$DATA_DIR/ai-bridge/log/503}"
	exec "$BIN_DIR/ai-bridge"
}

# invitations serves its API under /api, which is where the gateway forwards
# /invitations/api/* to. NEW_API_BASE_URL is what it calls back on, so it
# follows PORT like ai-bridge's upstream does.
run_invitations() {
	export LISTEN_ADDR="${INVITATIONS_LISTEN_ADDR:-127.0.0.1:$(service_port 2)}"
	export DATABASE_URL="${INVITATIONS_DATABASE_URL:-}"
	export NEW_API_BASE_URL="${INVITATIONS_NEW_API_BASE_URL:-${NEW_API_BASE_URL:-http://127.0.0.1:$PORT}}"
	export BASE_PATH="${INVITATIONS_BASE_PATH:-}"
	exec "$BIN_DIR/invitations"
}

# connect needs the public prefix it is mounted under, so its OAuth2 endpoints
# stay under /connect.
run_connect() {
	export LISTEN_ADDR="${CONNECT_LISTEN_ADDR:-127.0.0.1:$(service_port 3)}"
	export DATABASE_URL="${CONNECT_DATABASE_URL:-sqlite:connect.db?mode=rwc}"
	export API_BASE_URL="${CONNECT_API_BASE_URL:-http://127.0.0.1:$PORT}"
	export BASE_PATH="${CONNECT_BASE_PATH:-/connect}"
	exec "$BIN_DIR/connect"
}

# port_of extracts the port from a host:port listen address.
port_of() { printf '%s' "${1##*:}"; }

watch_health() {
	name="$1"
	address="$2"
	path="$3"
	target_pid="$4"
	[ "$HEALTHCHECK_INTERVAL_SECONDS" -gt 0 ] || return 0
	[ "$HEALTHCHECK_FAILURES" -gt 0 ] || return 0
	if ! command -v wget >/dev/null 2>&1 && ! command -v curl >/dev/null 2>&1; then
		return 0
	fi
	consecutive_failures=0
	while kill -0 "$target_pid" 2>/dev/null; do
		sleep "$HEALTHCHECK_INTERVAL_SECONDS"
		kill -0 "$target_pid" 2>/dev/null || return 0
		if probe_http "$address" "$path"; then
			consecutive_failures=0
			continue
		fi
		consecutive_failures=$((consecutive_failures + 1))
		if [ "$consecutive_failures" -ge "$HEALTHCHECK_FAILURES" ]; then
			log "$name on $address failed $consecutive_failures consecutive health checks; terminating pid $target_pid for restart"
			kill -TERM "$target_pid" 2>/dev/null || true
			waited_kill=0
			while [ "$waited_kill" -lt 10 ] && kill -0 "$target_pid" 2>/dev/null; do
				sleep 1
				waited_kill=$((waited_kill + 1))
			done
			if kill -0 "$target_pid" 2>/dev/null; then
				log "$name (pid $target_pid) did not exit after SIGTERM; sending SIGKILL"
				kill -KILL "$target_pid" 2>/dev/null || true
			fi
			return 0
		fi
	done
}

# supervise keeps one bundled service running in its own background job.
supervise() {
	name="$1"
	address="$2"
	path="$3"
	command="$4"
	attempts=0
	backoff=2
	stopping=0
	watchdog=""
	trap 'stopping=1; [ -n "$watchdog" ] && kill "$watchdog" 2>/dev/null || true; kill "${child:-0}" 2>/dev/null || true' TERM INT
	while :; do
		started_at="$(date +%s)"
		"$command" &
		child=$!
		log "started $name (pid $child)"
		wait_ready "$name" "$address" "$path"
		if [ "$stopping" -eq 0 ] && kill -0 "$child" 2>/dev/null; then
			watch_health "$name" "$address" "$path" "$child" &
			watchdog=$!
		else
			watchdog=""
		fi
		set +e
		wait "$child"
		status=$?
		if [ -n "$watchdog" ]; then
			kill "$watchdog" 2>/dev/null || true
			wait "$watchdog" 2>/dev/null || true
			watchdog=""
		fi
		set -e
		if [ "$stopping" -ne 0 ]; then
			log "$name stopped"
			return 0
		fi
		ran_for=$(( $(date +%s) - started_at ))
		if [ "$status" -eq 0 ] && [ "$ran_for" -ge "$HEALTHY_UPTIME_SECONDS" ]; then
			attempts=0
			backoff=2
			log "$name exited cleanly after ${ran_for}s; restarting immediately"
			continue
		fi
		if [ "$ran_for" -ge "$HEALTHY_UPTIME_SECONDS" ]; then
			attempts=0
			backoff=2
		fi
		attempts=$((attempts + 1))
		if [ "$MAX_ATTEMPTS" -gt 0 ] && [ "$attempts" -ge "$MAX_ATTEMPTS" ]; then
			log "$name exited $attempts times (last status $status); leaving it stopped"
			return 0
		fi
		log "$name exited with status $status after ${ran_for}s (attempt $attempts); restarting in ${backoff}s"
		sleep "$backoff"
		backoff=$((backoff * 2))
		[ "$backoff" -le "$MAX_BACKOFF_SECONDS" ] || backoff=$MAX_BACKOFF_SECONDS
	done
}

supervisors=""
if [ -z "$(value_of SESSION_SECRET)" ] && { [ -x "$BIN_DIR/connect" ] || [ -x "$BIN_DIR/ai-bridge" ]; }; then
	log "SESSION_SECRET is not set: the bundled services cannot decode the dashboard session, so /connect and /ai-bridge answer unauthorized. Set one SESSION_SECRET for the gateway and the services, in the container environment or in $DATA_DIR/.env."
fi

start_service() {
	name="$1"
	address="$2"
	path="$3"
	command="$4"
	supervise "$name" "$address" "$path" "$command" &
	supervisors="$supervisors $!"
}

if [ "$(value_of AI_BRIDGE_AUTOSTART)" != "false" ] && [ -x "$BIN_DIR/ai-bridge" ]; then
	mkdir -p "$DATA_DIR/ai-bridge" 2>/dev/null || true
	ai_bridge_listen="$(value_of AI_BRIDGE_LISTEN_ADDR)"
	ai_bridge_listen="${ai_bridge_listen:-127.0.0.1:$(service_port 1)}"
	export AI_BRIDGE_LISTEN_ADDR="$ai_bridge_listen"
	start_service ai-bridge "127.0.0.1:$(port_of "$ai_bridge_listen")" /healthz run_ai_bridge
	export AI_BRIDGE_SERVICE_URL="${AI_BRIDGE_SERVICE_URL:-http://127.0.0.1:$(port_of "$ai_bridge_listen")}"
fi

if [ "$(value_of INVITATIONS_AUTOSTART)" != "false" ] && [ -x "$BIN_DIR/invitations" ]; then
	if [ -n "$(value_of INVITATIONS_DATABASE_URL)" ] && [ -n "$(value_of NEWAPI_DATABASE_URL)" ] && [ -n "$(value_of SESSION_SECRET)" ]; then
		invitations_listen="$(value_of INVITATIONS_LISTEN_ADDR)"
		invitations_listen="${invitations_listen:-127.0.0.1:$(service_port 2)}"
		export INVITATIONS_LISTEN_ADDR="$invitations_listen"
		start_service invitations "127.0.0.1:$(port_of "$invitations_listen")" /api/ run_invitations
		export INVITATIONS_SERVICE_URL="${INVITATIONS_SERVICE_URL:-http://127.0.0.1:$(port_of "$invitations_listen")}"
	else
		log "not starting invitations: it needs SESSION_SECRET and a PostgreSQL database - set SQL_DSN (reused for NEWAPI_DATABASE_URL), or NEWAPI_DATABASE_URL plus INVITATIONS_DATABASE_URL"
		unset INVITATIONS_SERVICE_URL 2>/dev/null || true
	fi
fi

if [ "$(value_of CONNECT_AUTOSTART)" != "false" ] && [ -x "$BIN_DIR/connect" ]; then
	connect_db="$(value_of CONNECT_DATABASE_URL)"
	if [ -z "$connect_db" ]; then
		case "$(value_of DATABASE_URL)" in
		sqlite:*) connect_db="$(value_of DATABASE_URL)" ;;
		esac
	fi
	connect_db="${connect_db:-sqlite:connect.db?mode=rwc}"
	case "$connect_db" in
	sqlite:*) ;;
	*)
		log "not starting connect: it only supports SQLite, but CONNECT_DATABASE_URL is not a sqlite: DSN. Set CONNECT_DATABASE_URL=sqlite:connect.db?mode=rwc; a shared DATABASE_URL belongs to invitations."
		unset CONNECT_SERVICE_URL 2>/dev/null || true
		connect_db=""
		;;
	esac
	if [ -n "$connect_db" ]; then
		if [ -n "$(value_of SESSION_SECRET)" ] && [ -n "$(value_of ISSUER_URL)" ]; then
			connect_listen="$(value_of CONNECT_LISTEN_ADDR)"
			connect_listen="${connect_listen:-127.0.0.1:$(service_port 3)}"
			export CONNECT_LISTEN_ADDR="$connect_listen"
			export CONNECT_DATABASE_URL="$connect_db"
			start_service connect "127.0.0.1:$(port_of "$connect_listen")" /connect/ run_connect
			export CONNECT_SERVICE_URL="${CONNECT_SERVICE_URL:-http://127.0.0.1:$(port_of "$connect_listen")}"
		else
			log "not starting connect: SESSION_SECRET and ISSUER_URL are required (ISSUER_URL is the origin clients reach, for example https://example.com)"
			unset CONNECT_SERVICE_URL 2>/dev/null || true
		fi
	fi
fi

"$GATEWAY_BIN" "$@" &
gateway=$!
trap 'kill "$gateway" $supervisors 2>/dev/null' TERM INT

set +e
wait "$gateway"
status=$?
set -e

log "gateway exited with status $status; stopping bundled services"
kill $supervisors 2>/dev/null || true
wait $supervisors 2>/dev/null || true
exit "$status"
