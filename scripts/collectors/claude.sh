#!/bin/bash
# Read version-1 private OAuth context on stdin and emit normalized usage windows.
# Tokens are passed to curl through a pipe, never command arguments or temp files.
set -euo pipefail
directory=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
context=$(cat)
token=$(printf '%s' "$context" | jq -er 'select(.version == 1) | .auth.token | select(type == "string" and length > 0 and (test("[\u0000-\u001f\u007f]") | not))')
case "$token" in *$'\n'*|*$'\r'*) exit 1 ;; esac
# Read only the account e-mail, organization name, subscription type and rate-limit tier from
# the login directory; tokens stay in the files. Any failure leaves the identity unknown.
claude_identity() {
  local login=$1 credentials config candidate
  [[ $login == /* ]] || { printf '{}'; return; }
  credentials=$(head -c 1048576 -- "$login/.credentials.json" 2>/dev/null |
    jq -c '(if (.claudeAiOauth | type) == "object" then .claudeAiOauth else . end)
           | {subscription_type:.subscriptionType, rate_limit_tier:.rateLimitTier}
           | with_entries(select(.value | type == "string"))' 2>/dev/null) || credentials=
  config=
  # Claude Code keeps .claude.json in the config directory, or beside a default ~/.claude.
  for candidate in "$login/.claude.json" "${login%/*}/.claude.json"; do
    [[ $candidate == "$login/.claude.json" || ${login##*/} == .claude ]] || continue
    config=$(head -c 1048576 -- "$candidate" 2>/dev/null |
      jq -ce '.oauthAccount | select(type == "object")
              | {email:.emailAddress, organization:.organizationName}
              | with_entries(select(.value | type == "string"))' 2>/dev/null) || config=
    [[ -z $config ]] || break
  done
  credentials=${credentials:-'{}'}
  config=${config:-'{}'}
  jq -nc --argjson a "$credentials" --argjson b "$config" '$a + $b' 2>/dev/null || printf '{}'
}
login=$(printf '%s' "$context" | jq -r '.auth.directory // empty | select(type == "string")')
identity=$(claude_identity "$login")
metadata=$(printf '%s' "$context" | jq -ec --argjson identity "$identity" '{models,now,claude_identity:$identity}')
# Reset grants are only reported to the Claude Code CLI surface; mirror its client headers.
binary=$(printf '%s' "$context" | jq -r '.harness.command // empty')
version=
if [[ $binary == /* && -x $binary ]]; then
  version=$(timeout 5 "$binary" --version 2>/dev/null | awk 'NR == 1 {print $1}') || version=
fi
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || version=2.1.326
url=${1:-https://api.anthropic.com/api/oauth/usage}
case "$url" in *\?*) url="$url&cedar_ember=1" ;; *) url="$url?cedar_ember=1" ;; esac
printf 'Authorization: Bearer %s\nanthropic-beta: oauth-2025-04-20\nUser-Agent: claude-cli/%s (external, cli)\nx-app: cli\n' "$token" "$version" |
  curl -q --fail --silent --show-error --connect-timeout 10 --max-time 25 --max-filesize 2097152 --header @- \
    "$url" |
  jq -e -L "$directory" --argjson ctx "$metadata" -f "$directory/claude.jq"
