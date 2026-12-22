#!/usr/bin/env bash
# Serve the public maven-moq-dev B2 bucket at https://maven.moq.dev: a proxied
# CNAME to the bucket's download host, a rewrite of every path onto its
# /file/maven-moq-dev/ URL, and Full (Strict) TLS to B2, so Cloudflare validates
# B2's certificate, which covers the CNAME target rather than maven.moq.dev,
# whatever the zone's default mode. Proxied, B2's egress to Cloudflare is free.
# Safe to rerun: it updates the record and its two rules in place.
#
# Environment:
#   CLOUDFLARE_API_TOKEN  DNS, Transform Rules, and Config Rules edit on moq.dev
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../../sh/jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../../sh/jq.sh"

ZONE=6e4171f84c4faa5bb2c9549723eda5d7 # moq.dev
HOST=maven.moq.dev
ORIGIN=f005.backblazeb2.com # the us-east-005 download host
BUCKET=maven-moq-dev
: "${CLOUDFLARE_API_TOKEN:?CLOUDFLARE_API_TOKEN is required}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Prints the HTTP status; the body lands in $work/body.
api() {
    local method=$1 path=$2
    shift 2
    curl -sS -o "$work/body" -w '%{http_code}' -X "$method" \
        -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" -H "Content-Type: application/json" \
        "https://api.cloudflare.com/client/v4/zones/$ZONE$path" "$@"
}

ok() {
    local code
    code=$(api "$@")
    if [[ "$code" != 200 ]]; then
        echo "error: $1 $2 answered $code:" >&2
        cat "$work/body" >&2
        exit 1
    fi
}

record=$(jq --binary -n --arg name "$HOST" --arg content "$ORIGIN" \
    '{type: "CNAME", name: $name, content: $content, proxied: true, ttl: 1, comment: "infra/maven/cloudflare.sh"}')
ok GET "/dns_records?name=$HOST"
id=$(jq --binary -r '.result[0].id // empty' "$work/body")
if [[ -n "$id" ]]; then
    ok PUT "/dns_records/$id" --data "$record"
else
    ok POST /dns_records --data "$record"
fi
echo "$HOST: CNAME $ORIGIN, proxied"

# Adds or replaces the rule with this ref in a phase's entrypoint, leaving the
# phase's other rules alone.
rule() {
    local phase=$1 rule=$2 ref code ruleset existing
    ref=$(jq --binary -r .ref <<<"$rule")
    code=$(api GET "/rulesets/phases/$phase/entrypoint")
    case "$code" in
        200)
            ruleset=$(jq --binary -r .result.id "$work/body")
            existing=$(jq --binary -r --arg ref "$ref" '.result.rules[]? | select(.ref == $ref) | .id' "$work/body")
            if [[ -n "$existing" ]]; then
                ok PATCH "/rulesets/$ruleset/rules/$existing" --data "$rule"
            else
                ok POST "/rulesets/$ruleset/rules" --data "$rule"
            fi
            ;;
        404) ok PUT "/rulesets/phases/$phase/entrypoint" --data "$(jq --binary -n --argjson rule "$rule" '{rules: [$rule]}')" ;;
        *)
            echo "error: reading the $phase entrypoint answered $code:" >&2
            cat "$work/body" >&2
            exit 1
            ;;
    esac
    echo "$HOST: $phase rule $ref"
}

match="(http.host eq \"$HOST\")"
rule http_request_transform "$(jq --binary -n --arg match "$match" --arg prefix "/file/$BUCKET" '{
    ref: "maven_moq_dev_path",
    description: "maven.moq.dev: serve the maven-moq-dev B2 bucket",
    expression: $match,
    action: "rewrite",
    action_parameters: {uri: {path: {expression: "concat(\"\($prefix)\", http.request.uri.path)"}}}
}')"
rule http_config_settings "$(jq --binary -n --arg match "$match" '{
    ref: "maven_moq_dev_tls",
    description: "maven.moq.dev: validate the B2 origin certificate",
    expression: $match,
    action: "set_config",
    action_parameters: {ssl: "strict"}
}')"
