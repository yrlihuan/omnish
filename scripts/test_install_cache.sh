#!/usr/bin/env bash
# Exercise archive handling with isolated homes and no network or daemon.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export HOME="$work/home"
mkdir -p "$HOME" "$work/release/omnish-1.2.3/bin" "$work/mock"
printf 'test client\n' > "$work/release/omnish-1.2.3/bin/omnish"
platform="linux-$(uname -m)"
name="omnish-1.2.3-$platform.tar.gz"
export MOCK_ARCHIVE="$work/$name"
tar -czf "$MOCK_ARCHIVE" -C "$work/release" omnish-1.2.3

cat > "$work/mock/curl" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ "$2" == "https://github.com/yrlihuan/omnish/releases/download/v1.2.3/${MOCK_ARCHIVE##*/}" ]]
[[ "$3" == "-o" ]]
cp "$MOCK_ARCHIVE" "$4"
EOF
chmod +x "$work/mock/curl"
export PATH="$work/mock:$PATH"
export OMNISH_HOME="$work/github"
bash "$root/install.sh" --upgrade --version=v1.2.3
cmp "$MOCK_ARCHIVE" "$OMNISH_HOME/updates/$platform/$name"

export OMNISH_HOME="$work/offline"
bash "$root/install.sh" --upgrade --dir="$work"
cmp "$MOCK_ARCHIVE" "$OMNISH_HOME/updates/$platform/$name"

export OMNISH_HOME="$work/client"
bash "$root/install.sh" --upgrade --client-only --dir="$work"
[[ -f "$OMNISH_HOME/bin/omnish" && ! -e "$OMNISH_HOME/updates" ]]
echo "install cache tests passed"
