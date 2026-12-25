#!/usr/bin/env bash
# Sourced by the launchers: export the CARLA_* settings from the carla.env the
# systemd units read, so a manual run uses the same ones. A variable the caller
# already set wins, even an empty one.
#
# The file is parsed, never sourced: it also holds MOQ_URL, whose query string
# is shell syntax and whose token no manual run asked for. Values are literal,
# as in systemd's EnvironmentFile. The syntax this does not implement (escapes,
# partial quotes) is refused rather than read differently from systemd.

load_carla_env() {
    local file="${CARLA_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/moq}/carla.env"
    [[ -e "$file" ]] || return 0

    local assignment='^[[:space:]]*(CARLA_[A-Za-z0-9_]+)[[:space:]]*=[[:space:]]*(.*)$'
    local attempt='^[[:space:]]*(export[[:space:]]+)?CARLA_'
    local double='^"([^"\]*)"$' single="^'([^']*)'\$" bare="^[^\"'\\]*\$"
    local line key value number=0
    local -A settings=()
    while IFS= read -r line || [[ -n "$line" ]]; do
        number=$((number + 1))
        if [[ "$line" =~ $assignment ]]; then
            key="${BASH_REMATCH[1]}"
            value="${BASH_REMATCH[2]}"
            [[ -v "$key" ]] && continue
            value="${value%"${value##*[![:space:]]}"}"
            if [[ "$value" =~ $double || "$value" =~ $single ]]; then
                settings["$key"]="${BASH_REMATCH[1]}"
                continue
            elif [[ "$value" =~ $bare ]]; then
                settings["$key"]="$value"
                continue
            fi
        elif [[ ! "$line" =~ $attempt ]]; then
            continue
        fi
        echo "carla: $file:$number: expected CARLA_NAME=value, optionally quoted, without escapes" >&2
        return 1
    done <"$file"

    # Exported only once the whole file is read, so a repeated key takes its
    # last value, as in systemd.
    for key in "${!settings[@]}"; do
        export "$key=${settings[$key]}"
    done
}

load_carla_env
