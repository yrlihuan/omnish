#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL="$ROOT/install.sh"

if [[ -z "${OMNISH_DAEMON_BIN:-}" ]]; then
    cargo build -p omnish-daemon --manifest-path "$ROOT/Cargo.toml" --quiet
    export OMNISH_DAEMON_BIN="$ROOT/target/debug/omnish-daemon"
fi

fail() { echo "FAIL: $*" >&2; exit 1; }
assert_contains() { [[ "$1" == *"$2"* ]] || fail "expected output to contain: $2"$'\n'"$1"; }
assert_not_contains() { [[ "$1" != *"$2"* ]] || fail "expected output NOT to contain: $2"$'\n'"$1"; }

new_work() {
    local d
    d=$(mktemp -d)
    mkdir -p "$d/plugins/web_search" "$d/plugins/web_fetch"
    cp "$ROOT/plugins/web_search/setup.json" "$d/plugins/web_search/setup.json"
    cp "$ROOT/plugins/web_fetch/setup.json" "$d/plugins/web_fetch/setup.json"
    printf '[llm]\ndefault = "x"\n' > "$d/daemon.toml"
    echo "$d"
}

run_setup() {
    local plugin="$1" answers="$2" work="$3"
    printf '%b' "$answers" | python3 "$ROOT/scripts/plugin_setup_driver.py" "$INSTALL" "$work" "$plugin"
}

plugin_values() {
    local plugin="$1" work="$2"
    "$OMNISH_DAEMON_BIN" --plugin-config-read "$work/daemon.toml" "$plugin"
}

# 1. Fresh web_fetch, default deepseek, empty key: skip and leave no section.
w=$(new_work)
out=$(run_setup web_fetch '\n\n' "$w")
assert_contains "$out" "Parameter 'api_key' is required when provider='deepseek'"
grep -q '^\[plugins\.web_fetch\]' "$w/daemon.toml" && fail "empty deepseek key should not write config"
rm -rf "$w"

# 2. Selecting Jina allows an empty key, shows the Jina prompt, and stores no key.
w=$(new_work)
out=$(run_setup web_fetch 'jina\n\nn\n' "$w")
assert_contains "$out" "Jina API key (optional"
assert_not_contains "$out" "DeepSeek API key"
grep -q '^provider = "jina"' "$w/daemon.toml" || fail "jina provider not written"
grep -q '^api_key' "$w/daemon.toml" && fail "empty jina key should be omitted"
rm -rf "$w"

# 3. Provider input is trimmed/lowercased and validated.
w=$(new_work)
out=$(run_setup web_fetch ' JINA \n\nn\n' "$w")
grep -q '^provider = "jina"' "$w/daemon.toml" || fail "uppercase provider was not normalized"
rm -rf "$w"

w=$(new_work)
out=$(run_setup web_fetch 'DeepSeeek\n' "$w")
assert_contains "$out" "Unsupported value 'deepseeek' for 'provider' (supported: deepseek, jina)"
grep -q '^provider' "$w/daemon.toml" && fail "invalid provider should not be written"
rm -rf "$w"

# 4. DeepSeek key is masked in confirmation and not echoed on input.
w=$(new_work)
out=$(run_setup web_fetch 'deepseek\ntop-secret-key\nn\n' "$w")
assert_contains "$out" "api_key = ********"
assert_not_contains "$out" "top-secret-key"
grep -q '^provider = "deepseek"' "$w/daemon.toml" || fail "deepseek provider not written"
grep -q '^api_key = "top-secret-key"' "$w/daemon.toml" || fail "deepseek key not written"
rm -rf "$w"

# 5. Legacy config without provider can explicitly select the legacy service
#    and keep its key, custom base_url, and other settings.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
enabled = false
api_key = "old-key"
base_url = "https://old.example"
TOML
out=$(run_setup web_fetch '\n\nn\n' "$w")
grep -q '^provider = "jina"' "$w/daemon.toml" || fail "legacy jina not preserved"
grep -q '^api_key = "old-key"' "$w/daemon.toml" || fail "legacy key was not preserved"
grep -q '^base_url = "https://old.example"' "$w/daemon.toml" || fail "legacy base_url was not preserved"
grep -q '^enabled = false' "$w/daemon.toml" || fail "enabled flag was not preserved as bool"
rm -rf "$w"

# 6. Actually switching provider clears the previous key and base_url.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
enabled = true
api_key = "old-key"
base_url = "https://old.example"
TOML
out=$(run_setup web_fetch 'deepseek\nnew-key\nn\n' "$w")
assert_contains "$out" "previous api_key/base_url will not be reused"
grep -q '^provider = "deepseek"' "$w/daemon.toml" || fail "new provider not written"
grep -q '^api_key = "new-key"' "$w/daemon.toml" || fail "new key not written"
grep -q '^base_url' "$w/daemon.toml" && fail "old base_url should be cleared on provider switch"
rm -rf "$w"

# 7. Switching provider without a new key skips and leaves the old config intact.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_search]
provider = "brave"
api_key = "brave-key"
base_url = "https://brave.example"
TOML
before=$(cat "$w/daemon.toml")
out=$(run_setup web_search 'deepseek\n\n' "$w")
assert_contains "$out" "Required parameter 'api_key' not provided"
[[ "$(cat "$w/daemon.toml")" == "$before" ]] || fail "skipped switch modified existing config"
rm -rf "$w"

# 8. Reconfiguring the same provider keeps existing key/base_url; Brave prompt is used.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_search]
provider = "brave"
api_key = "brave-key"
base_url = "https://brave.example"
TOML
out=$(run_setup web_search '\n\nn\n' "$w")
assert_contains "$out" "Brave Search API key"
grep -q '^provider = "brave"' "$w/daemon.toml" || fail "brave provider lost"
grep -q '^api_key = "brave-key"' "$w/daemon.toml" || fail "same-provider key was not preserved"
grep -q '^base_url = "https://brave.example"' "$w/daemon.toml" || fail "same-provider base_url was not preserved"
rm -rf "$w"

# 9. Fresh web_search default deepseek writes the key.
w=$(new_work)
out=$(run_setup web_search '\nsearch-key\nn\n' "$w")
assert_contains "$out" "DeepSeek API key (required)"
grep -q '^provider = "deepseek"' "$w/daemon.toml" || fail "search deepseek provider not written"
grep -q '^api_key = "search-key"' "$w/daemon.toml" || fail "search key not written"
rm -rf "$w"

# 10. Quoted key written by old installs is removed semantically on switch.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
"api_key" = "old-key"
provider = "deepseek"
TOML
out=$(run_setup web_fetch 'jina\n\nn\n' "$w")
vals=$(plugin_values web_fetch "$w")
[[ "$(jq -r '.values.provider' <<< "$vals")" == "jina" ]] || fail "quoted-key switch provider wrong: $vals"
[[ "$(jq -r '.values.api_key // empty' <<< "$vals")" == "" ]] || fail "quoted old key survived switch: $vals"
rm -rf "$w"

# 11. Commented section header and other fields survive updates.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch] # configured
provider = "deepseek"
enabled = false
api_key = "old-key"
TOML
out=$(run_setup web_fetch '\n\nn\n' "$w")
vals=$(plugin_values web_fetch "$w")
[[ "$(jq -r '.values.provider' <<< "$vals")" == "deepseek" ]] || fail "provider lost: $vals"
[[ "$(jq -r '.values.enabled' <<< "$vals")" == "false" ]] || fail "enabled lost: $vals"
[[ "$(jq -r '.values.api_key' <<< "$vals")" == "old-key" ]] || fail "key lost: $vals"
grep -q '# configured' "$w/daemon.toml" || fail "section comment lost"
rm -rf "$w"

# 12. base_url containing '#' is preserved and keeps TOML valid.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
provider = "jina"
api_key = "old-key"
base_url = "https://old.example/#frag"
TOML
out=$(run_setup web_fetch '\n\nn\n' "$w")
vals=$(plugin_values web_fetch "$w")
[[ "$(jq -r '.values.base_url' <<< "$vals")" == "https://old.example/#frag" ]] || fail "base_url mangled: $vals"
grep -q 'base_url = "https://old.example/#frag"' "$w/daemon.toml" || fail "base_url not preserved verbatim"
rm -rf "$w"

# 13. Existing Jina key keeps-current prompt does not mention unauthenticated use.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
provider = "jina"
api_key = "jina-key"
TOML
out=$(run_setup web_fetch '\n\nn\n' "$w")
assert_contains "$out" "Jina API key (leave empty to keep current)"
assert_not_contains "$out" "unauthenticated"
vals=$(plugin_values web_fetch "$w")
[[ "$(jq -r '.values.api_key' <<< "$vals")" == "jina-key" ]] || fail "jina key not preserved: $vals"
rm -rf "$w"

# 14. Incompatible old daemons are rejected via safe --version probing only.
w=$(new_work)
fake="$w/old-daemon"
cat > "$fake" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" ]]; then
    echo "omnish-daemon 0.8.0"
    exit 0
fi
echo "unexpected: $*" >> "${FAKE_LOG:?}"
exit 1
EOF
chmod +x "$fake"
out=$(printf '\n\n' | FAKE_LOG="$w/called" OMNISH_DAEMON_BIN="$fake" \
    python3 "$ROOT/scripts/plugin_setup_driver.py" "$INSTALL" "$w" web_fetch)
assert_contains "$out" "Compatible omnish-daemon binary not found"
[[ ! -f "$w/called" ]] || fail "old daemon was invoked with unsupported arguments"
rm -rf "$w"

# 15. Secrets are sent through stdin, not daemon command-line arguments.
w=$(new_work)
args_log="$w/daemon-args.log"
wrapper="$w/daemon-wrapper"
cat > "$wrapper" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$OMNISH_TEST_ARGS_LOG"
exec "$OMNISH_TEST_REAL_DAEMON" "$@"
EOF
chmod +x "$wrapper"
out=$(OMNISH_TEST_REAL_DAEMON="$OMNISH_DAEMON_BIN" OMNISH_TEST_ARGS_LOG="$args_log" \
    OMNISH_DAEMON_BIN="$wrapper" bash -c '
        printf "deepseek\nsecret-in-stdin-check\nn\n" |         python3 "$1" "$2" "$3" web_fetch
    ' _ "$ROOT/scripts/plugin_setup_driver.py" "$INSTALL" "$w")
grep -q 'secret-in-stdin-check' "$args_log" && fail "secret leaked into daemon argv"
grep -q '^api_key = "secret-in-stdin-check"' "$w/daemon.toml" || fail "secret was not written"
rm -rf "$w"

# 16. Temp file operation failure aborts before commit and cleans up secrets.
w=$(new_work)
cat > "$w/daemon.toml" <<'TOML'
[plugins.web_fetch]
provider = "jina"
api_key = "old-key"
base_url = "https://old.example"
TOML
before=$(cat "$w/daemon.toml")
mkdir -p "$w/tmp" "$w/fakebin"
real_mv=$(command -v mv)
cat > "$w/fakebin/mv" <<EOF
#!/usr/bin/env bash
for arg in "\$@"; do
    if [[ "\$arg" == */remove.json ]]; then
        echo "injected mv failure" >&2
        exit 1
    fi
done
exec "$real_mv" "\$@"
EOF
chmod +x "$w/fakebin/mv"
out=$(printf 'deepseek\nnew-secret\nn\n' | \
    PATH="$w/fakebin:$PATH" TMPDIR="$w/tmp" \
    python3 "$ROOT/scripts/plugin_setup_driver.py" "$INSTALL" "$w" web_fetch)
assert_contains "$out" "Failed to prepare config update"
[[ "$(cat "$w/daemon.toml")" == "$before" ]] || fail "failed mv still modified config"
leftover=$(find "$w/tmp" -mindepth 1 -print -quit)
[[ -z "$leftover" ]] || fail "setup temp dir was not cleaned up: $leftover"
rm -rf "$w"

echo "plugin setup tests passed"
