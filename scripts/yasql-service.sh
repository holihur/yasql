#!/usr/bin/env bash
# Install, uninstall and control yasql as a systemd system or user service.
# Systemd unit generation is self-contained; no repository checkout is needed.
set -euo pipefail

NAME="yasql"
SCOPE=""
BIN_PATH="${YASQL_BIN:-}"
DATA_DIR=""
DATA_DIR_SET=0
CONFIG_FILE=""
RUN_USER="${YASQL_SERVICE_USER:-}"
STORAGE=""
STORAGE_SET=0
HOST=""
PORT=""
PG_PORT=""
REDIS_PORT=""
UNIT_DIR="${YASQL_UNIT_DIR:-}"
PURGE=0
NO_START=0
DRY_RUN=0
ACTION=""

usage() {
    cat <<'EOF'
Usage: yasql-service.sh <install|uninstall|start|stop|restart|status> [options]

Install or manage yasql as a systemd service (system or user scope).

Options:
  --scope system|user   Service scope (default: system when running as root, else user)
  --name NAME           Unit name (default: yasql; creates NAME.service)
  --bin PATH            yasql binary path (default: YASQL_BIN, PATH, target/release/yasql, /usr/local/bin/yasql)
  --data-dir DIR        Data directory (system: /var/lib/NAME; user: ~/.local/share/NAME)
  --config FILE         Pass --config FILE to yasql (other explicit flags override)
  --run-user USER       Run-as user for --scope system (default: yasql; created if missing as root)
  --storage KIND        memory|wal|wal-fast (default: wal for generated unit)
  --host ADDR           Listen address passed to yasql
  --port PORT           MySQL protocol port passed to yasql
  --pg-port PORT        PostgreSQL protocol port passed to yasql
  --redis-port PORT     Redis protocol port passed to yasql
  --unit-dir DIR        Override unit directory (also YASQL_UNIT_DIR; useful for packaging/tests)
  --no-start            Write/remove the unit without calling systemctl (install/uninstall)
  --purge               With uninstall: also remove the unit's WorkingDirectory data dir
  --dry-run             Print the generated unit / planned actions without changing files
  -h, --help            Show this help

Examples:
  sudo ./scripts/yasql-service.sh install --bin /usr/local/bin/yasql --redis-port 6379
  ./scripts/yasql-service.sh install --scope user --bin ~/.local/bin/yasql
  sudo ./scripts/yasql-service.sh status
  sudo ./scripts/yasql-service.sh uninstall
  sudo ./scripts/yasql-service.sh uninstall --purge
EOF
}

die() {
    printf 'yasql-service: error: %s\n' "$*" >&2
    exit 1
}

note() {
    printf 'yasql-service: %s\n' "$*" >&2
}

valid_name() {
    [[ "$1" =~ ^[A-Za-z0-9_.-]+$ ]]
}

valid_port() {
    local label="$1" value="$2"
    if ! [[ "$value" =~ ^[0-9]+$ ]] || [ "$value" -lt 1 ] || [ "$value" -gt 65535 ]; then
        die "invalid $label '$value' (expected 1..65535)"
    fi
}

systemd_quote() {
    local v="$1"
    v="${v//%/%%}"
    v="${v//\\/\\\\}"
    v="${v//\"/\\\"}"
    printf '"%s"' "$v"
}

abs_bin() {
    local path="$1"
    if [[ "$path" != /* ]]; then
        local dir base
        dir="$(dirname "$path")"
        base="$(basename "$path")"
        path="$(cd "$dir" && pwd)/$base"
    fi
    printf '%s' "$path"
}

if [ "$#" -eq 0 ]; then
    usage
    exit 2
fi
ACTION="$1"
shift
[ "$ACTION" = "-h" ] || [ "$ACTION" = "--help" ] || true
case "$ACTION" in
    install|uninstall|start|stop|restart|status) ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown action '$ACTION' (use --help)" ;;
esac

while [ "$#" -gt 0 ]; do
    case "$1" in
        --scope)
            [ "$#" -ge 2 ] || die "--scope requires a value"
            SCOPE="$2"; shift 2 ;;
        --name)
            [ "$#" -ge 2 ] || die "--name requires a value"
            NAME="$2"; shift 2 ;;
        --bin)
            [ "$#" -ge 2 ] || die "--bin requires a value"
            BIN_PATH="$2"; shift 2 ;;
        --data-dir)
            [ "$#" -ge 2 ] || die "--data-dir requires a value"
            DATA_DIR="$2"; DATA_DIR_SET=1; shift 2 ;;
        --config)
            [ "$#" -ge 2 ] || die "--config requires a value"
            CONFIG_FILE="$2"; shift 2 ;;
        --run-user)
            [ "$#" -ge 2 ] || die "--run-user requires a value"
            RUN_USER="$2"; shift 2 ;;
        --storage)
            [ "$#" -ge 2 ] || die "--storage requires a value"
            STORAGE="$2"; STORAGE_SET=1; shift 2 ;;
        --host)
            [ "$#" -ge 2 ] || die "--host requires a value"
            HOST="$2"; shift 2 ;;
        --port)
            [ "$#" -ge 2 ] || die "--port requires a value"
            PORT="$2"; shift 2 ;;
        --pg-port)
            [ "$#" -ge 2 ] || die "--pg-port requires a value"
            PG_PORT="$2"; shift 2 ;;
        --redis-port)
            [ "$#" -ge 2 ] || die "--redis-port requires a value"
            REDIS_PORT="$2"; shift 2 ;;
        --unit-dir)
            [ "$#" -ge 2 ] || die "--unit-dir requires a value"
            UNIT_DIR="$2"; shift 2 ;;
        --purge)
            PURGE=1; shift ;;
        --no-start)
            NO_START=1; shift ;;
        --dry-run)
            DRY_RUN=1; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            die "unknown option '$1' (use --help)" ;;
    esac
done

NAME="${NAME%.service}"
valid_name "$NAME" || die "invalid service name '$NAME' (allowed: letters, digits, _ . -)"

if [ -z "$SCOPE" ]; then
    if [ "$(id -u)" = "0" ]; then
        SCOPE="system"
    else
        SCOPE="user"
    fi
fi
if [ "$SCOPE" != "system" ] && [ "$SCOPE" != "user" ]; then
    die "invalid scope '$SCOPE' (expected system or user)"
fi
if [ -z "$UNIT_DIR" ]; then
    if [ "$SCOPE" = "system" ]; then
        UNIT_DIR="/etc/systemd/system"
    else
        UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
    fi
fi
if [ -z "$DATA_DIR" ]; then
    if [ "$SCOPE" = "system" ]; then
        DATA_DIR="/var/lib/$NAME"
    else
        DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/$NAME"
    fi
fi
if [ "$SCOPE" = "system" ]; then
    SYSTEMCTL=(systemctl)
    WANTED_BY="multi-user.target"
else
    SYSTEMCTL=(systemctl --user)
    WANTED_BY="default.target"
fi
UNIT_FILE="${UNIT_DIR%/}/${NAME}.service"

if [ -n "$PORT" ]; then valid_port "--port" "$PORT"; fi
if [ -n "$PG_PORT" ]; then valid_port "--pg-port" "$PG_PORT"; fi
if [ -n "$REDIS_PORT" ]; then valid_port "--redis-port" "$REDIS_PORT"; fi
if [ -n "$STORAGE" ] && [ "$STORAGE" != "memory" ] && [ "$STORAGE" != "wal" ] && [ "$STORAGE" != "wal-fast" ]; then
    die "invalid storage '$STORAGE' (expected memory, wal or wal-fast)"
fi
if [ -n "$CONFIG_FILE" ] && [ ! -f "$CONFIG_FILE" ] && [ "$DRY_RUN" != "1" ]; then
    die "config file not found: $CONFIG_FILE"
fi
if [ -n "$HOST" ] && [ -z "$HOST" ]; then
    die "--host must not be empty"
fi

manage_systemctl() {
    local sub="$1"
    shift
    if ! command -v systemctl >/dev/null 2>&1; then
        return 127
    fi
    "${SYSTEMCTL[@]}" "$sub" "$@"
}

build_unit() {
    if [ -z "$BIN_PATH" ]; then
        if command -v yasql >/dev/null 2>&1; then
            BIN_PATH="$(command -v yasql)"
        elif [ -x "$PWD/target/release/yasql" ]; then
            BIN_PATH="$PWD/target/release/yasql"
        else
            BIN_PATH="/usr/local/bin/yasql"
        fi
    fi
    BIN_PATH="$(abs_bin "$BIN_PATH")"
    if [ ! -x "$BIN_PATH" ]; then
        die "yasql binary not found or not executable: $BIN_PATH (use --bin PATH or install yasql first)"
    fi

    local -a args=()
    if [ -n "$CONFIG_FILE" ]; then
        local cfg_abs
        cfg_abs="$(abs_bin "$CONFIG_FILE")"
        args+=("--config" "$cfg_abs")
    fi
    if [ -z "$CONFIG_FILE" ] || [ "$STORAGE_SET" = "1" ]; then
        args+=("--storage" "${STORAGE:-wal}")
    fi
    if [ -z "$CONFIG_FILE" ] || [ "$DATA_DIR_SET" = "1" ]; then
        args+=("--data-dir" "$DATA_DIR")
    fi
    if [ -n "$HOST" ]; then args+=("--host" "$HOST"); fi
    if [ -n "$PORT" ]; then args+=("--port" "$PORT"); fi
    if [ -n "$PG_PORT" ]; then args+=("--pg-port" "$PG_PORT"); fi
    if [ -n "$REDIS_PORT" ]; then args+=("--redis-port" "$REDIS_PORT"); fi

    local exec_start
    exec_start="$(systemd_quote "$BIN_PATH")"
    local a
    for a in "${args[@]}"; do
        exec_start+=" $(systemd_quote "$a")"
    done

    local workdir_escaped
    workdir_escaped="${DATA_DIR//%/%%}"
    local user_line=""
    if [ "$SCOPE" = "system" ]; then
        user_line="User=$RUN_USER"
    fi
    UNIT_CONTENT="[Unit]
Description=yasql single-node multi-protocol database server (${NAME})
Documentation=https://github.com/holihur/yasql
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
${user_line}
WorkingDirectory=${workdir_escaped}
ExecStart=${exec_start}
Restart=on-failure
RestartSec=2
LimitNOFILE=65536
KillSignal=SIGTERM
TimeoutStopSec=30

[Install]
WantedBy=${WANTED_BY}
"
}

if [ "$ACTION" = "install" ]; then
    if [ "$SCOPE" = "system" ] && [ "$(id -u)" != "0" ] && [ "$DRY_RUN" != "1" ]; then
        die "system scope requires root (use --scope user for a per-user service)"
    fi
    if [ "$SCOPE" = "system" ]; then
        if [ -z "$RUN_USER" ]; then RUN_USER="yasql"; fi
        if [ "$DRY_RUN" != "1" ]; then
            if ! id "$RUN_USER" >/dev/null 2>&1; then
                if [ "$RUN_USER" = "yasql" ] && command -v useradd >/dev/null 2>&1; then
                    useradd --system --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$RUN_USER" >/dev/null 2>&1 || true
                fi
            fi
            if ! id "$RUN_USER" >/dev/null 2>&1; then
                die "run user '$RUN_USER' does not exist (create it or pass --run-user)"
            fi
        fi
    fi
    build_unit
    if [ "$DRY_RUN" = "1" ]; then
        printf '%s' "$UNIT_CONTENT"
        exit 0
    fi
    mkdir -p "$DATA_DIR"
    if [ "$SCOPE" = "system" ]; then
        chown "$RUN_USER:" "$DATA_DIR" 2>/dev/null || chown "$RUN_USER" "$DATA_DIR" 2>/dev/null || true
        if command -v chmod >/dev/null 2>&1; then chmod 0750 "$DATA_DIR" 2>/dev/null || true; fi
    fi
    mkdir -p "$UNIT_DIR"
    tmp_unit="${UNIT_FILE}.tmp.$$"
    printf '%s' "$UNIT_CONTENT" > "$tmp_unit"
    chmod 0644 "$tmp_unit"
    mv -f "$tmp_unit" "$UNIT_FILE"
    note "installed $UNIT_FILE"
    if [ "$NO_START" = "1" ]; then
        note "--no-start: systemctl not invoked"
    elif manage_systemctl daemon-reload; then
        if manage_systemctl enable --now "$NAME.service"; then
            note "started $NAME.service"
        else
            note "warning: could not enable/start $NAME.service; run: ${SYSTEMCTL[*]} enable --now $NAME.service"
        fi
    else
        note "systemctl unavailable or failed; unit installed but not enabled"
    fi
    exit 0
fi

if [ "$ACTION" = "uninstall" ]; then
    if [ "$SCOPE" = "system" ] && [ "$(id -u)" != "0" ] && [ "$DRY_RUN" != "1" ]; then
        die "system scope requires root (use --scope user for a per-user service)"
    fi
    old_data=""
    if [ -f "$UNIT_FILE" ]; then
        old_data="$(sed -n 's/^WorkingDirectory=//p' "$UNIT_FILE" | head -n 1)"
    fi
    if [ "$DRY_RUN" = "1" ]; then
        echo "would stop/disable ${NAME}.service and remove $UNIT_FILE"
        if [ "$PURGE" = "1" ]; then
            purge_preview=""
            if [ "$DATA_DIR_SET" = "1" ]; then
                purge_preview="$DATA_DIR"
            elif [ -n "$old_data" ]; then
                purge_preview="$old_data"
            fi
            echo "would purge ${purge_preview:-<unknown data dir>}"
        fi
        exit 0
    fi
    if [ "$NO_START" != "1" ]; then
        manage_systemctl disable --now "$NAME.service" >/dev/null 2>&1 || true
    fi
    if [ -f "$UNIT_FILE" ]; then
        rm -f "$UNIT_FILE"
        note "removed $UNIT_FILE"
    else
        note "unit not installed: $UNIT_FILE"
    fi
    if [ "$NO_START" != "1" ]; then
        manage_systemctl daemon-reload >/dev/null 2>&1 || true
    fi
    if [ "$PURGE" = "1" ]; then
        purge_dir=""
        if [ "$DATA_DIR_SET" = "1" ]; then
            purge_dir="$DATA_DIR"
        elif [ -n "$old_data" ]; then
            purge_dir="$old_data"
        fi
        case "$purge_dir" in
            ""|"/"|"."|"..")
                die "refusing to purge unsafe/unknown data directory '${purge_dir}'" ;;
            *)
                rm -rf -- "$purge_dir"
                note "purged data directory $purge_dir" ;;
        esac
    fi
    exit 0
fi

# start / stop / restart / status
if ! command -v systemctl >/dev/null 2>&1; then
    die "systemctl not found; cannot run '$ACTION'"
fi
exec "${SYSTEMCTL[@]}" "$ACTION" "$NAME.service"
