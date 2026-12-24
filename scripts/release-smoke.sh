#!/usr/bin/env bash
# Exercise the signed Unix installer in an empty home, using a throwaway key.
set -euo pipefail
target=$1
# macOS ships LibreSSL as `openssl`, without ed25519 signing of raw input.
ossl=openssl
if [ "$(uname -s)" = Darwin ]; then
  ossl="$(brew --prefix openssl@3)/bin/openssl"
  [ -x "$ossl" ] || { brew install openssl@3; ossl="$(brew --prefix openssl@3)/bin/openssl"; }
fi
W="$RUNNER_TEMP/smoke"
A="$W/assets"
mkdir -p "$A"
"$ossl" genpkey -algorithm ed25519 -out "$W/key.pem"
key=$("$ossl" pkey -in "$W/key.pem" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n')
version=$(sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export CATALY_RELEASE_KEY="$key" CATALY_COMMIT="$GITHUB_SHA" SOURCE_DATE_EPOCH
build() {
  local suffix=$1 binary triple
  shift
  if [[ $target == linux-* ]]; then
    triple="$(uname -m)-unknown-linux-musl"
    bash scripts/build-linux-release.sh "$triple" "$@"
    binary="${CARGO_TARGET_DIR:-target}/$triple/release/cataly"
  else
    cargo build --locked --release "$@"
    binary="${CARGO_TARGET_DIR:-target}/release/cataly"
  fi
  cp "$binary" "$A/cataly-$version-$target$suffix"
}
build '' --features voice
build -core --no-default-features
"$A/cataly-$version-$target" extension > "$A/cataly-$version.ts"
( cd "$A"
  if command -v sha256sum > /dev/null; then sum() { sha256sum "$1"; }; else sum() { shasum -a 256 "$1"; }; fi
  for f in cataly-*; do printf '%s  %s\n' "$(sum "$f" | cut -d' ' -f1)" "$f"; done > SHA256SUMS
  "$ossl" pkeyutl -sign -rawin -inkey "$W/key.pem" -in SHA256SUMS -out "$W/sig.bin"
  od -An -v -tx1 "$W/sig.bin" | tr -d ' \n' > SHA256SUMS.sig )
for edition in full core; do
  dir="$W/$edition"
  export HOME="$dir/home" XDG_CONFIG_HOME="$dir/config" XDG_STATE_HOME="$dir/state" XDG_RUNTIME_DIR="$dir/run"
  export XDG_DATA_HOME="$dir/data" PI_CODING_AGENT_DIR="$dir/omp"
  mkdir -p "$HOME" "$XDG_CONFIG_HOME/cataly" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
  CATALY_EDITION="$edition" sh install.sh "$A"
  c="$HOME/.local/bin/cataly"
  "$c" version
  # Both a plain reinstall and an update must choose the installed edition.
  env -u CATALY_EDITION sh install.sh "$A"
  "$c" update --from "$A"
  "$c" version --json | jq -e --arg v "$version" --arg t "$target" --arg c "$GITHUB_SHA" --arg e "$edition" \
    '.version == $v and .target == $t and .commit == $c and .edition == $e'
  printf '[update]\ncheck = false\n' > "$XDG_CONFIG_HOME/cataly/config.toml"
  chmod 600 "$XDG_CONFIG_HOME/cataly/config.toml"
  "$c" hub 2> "$dir/hub.err" &
  P=$!
  for _ in $(seq 500); do "$c" status --json > "$dir/status.json" 2>/dev/null && break; sleep 0.02; done
  jq -es --arg v "$version" 'length == 1 and .[0].version == $v and .[0].config_error == null' "$dir/status.json"
  # Health answers with its checks; without OMP or a bot here it reports warnings and exits 1.
  "$c" health || true
  "$c" health --json > "$dir/health.json" || true
  jq -e '.checks | length > 0' "$dir/health.json"
  kill -TERM "$P"
  wait "$P"
done
