#!/bin/sh
# Signs the release assets of one Cataly version on this Linux x64 host. Both editions come from the
# release workflow's verified builds (artifacts binary-<target>; scripts/publish.sh downloads them
# and runs this):
#
#   sh scripts/release.sh <version> --add linux-x64=<binary> --add linux-arm64=<binary> \
#     --add darwin-arm64=<binary> --add darwin-x64=<binary> --add windows-x64=<binary> \
#     --setup <windows-setup-exe>
#
# It refuses a working tree with uncommitted changes and a <version> other than Cargo.toml's, and
# needs all five targets. Each --add names the full binary with its -core sibling. `file` checks
# each executable format; the build stamp `cataly-build:<version>:<commit>:<key>:<edition>`
# must match this version, HEAD, the installers' key and the expected edition. Both linux-x64
# editions run here to verify their version reports. Full writes the common extension.
# Beside each pair lies THIRD-PARTY-NOTICES-<target>.txt,
# written by the same build job for that target's Rust triple. Into release-local/v<version>, next
# to the repository, it writes:
#
#   cataly-<version>-<target>[-core]          both editions of every target
#   cataly-<version>.ts                       the OMP extension (`cataly extension`), one for all
#   install.sh, install.ps1                   the bootstraps, which must already hold the release key
#   cataly-windows-x64-setup.exe              the graphical launcher from binary-windows-x64
#   LICENSE, THIRD-PARTY-NOTICES-<target>.txt the notices of every target
#   cataly-<version>.tgz, cataly-<target>-<version>.tgz   the npm and Bun packages (npm pack)
#   SHA256SUMS                                every file above
#   SHA256SUMS.sig                            hex ed25519 signature of SHA256SUMS
#
# The folder appears only when everything in it is written and the signature checks. Nothing is
# published, pushed or uploaded. The key pair lives in ~/.config/cataly-release: release.pub (64
# hex digits) and release.pem (the private key, used only by openssl).
#
# Needs file, git, grep, jq, npm, openssl, sha256sum and od.
set -eu

fail() {
	echo "release: $*" >&2
	exit 1
}

targets="linux-x64 linux-arm64 darwin-arm64 darwin-x64 windows-x64"
usage="usage: sh scripts/release.sh <version> --add <target>=<binary> (once for each of $targets) --setup <windows-setup-exe>"
[ $# -ge 1 ] || fail "$usage"
version=$1
shift
repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
keys="$HOME/.config/cataly-release"

# The binaries as space-separated "<target>=<absolute path>" words.
added=""
setup=""
while [ $# -gt 0 ]; do
	[ $# -ge 2 ] || fail "$usage"
	case "$1" in
	--setup)
		[ -z "$setup" ] || fail "--setup is given twice"
		[ -f "$2" ] || fail "$2 is not a file"
		setup=$2
		shift 2
		continue
		;;
	--add) ;;
	*) fail "$usage" ;;
	esac
	target=${2%%=*}
	path=${2#*=}
	if [ "$target" = "$2" ] || [ -z "$path" ]; then
		fail "--add takes <target>=<binary>, not '$2'"
	fi
	case " $targets " in
	*" $target "*) ;;
	*) fail "'$target' is not a release target ($targets)" ;;
	esac
	case " $added" in
	*" $target="*) fail "$target is added twice" ;;
	esac
	[ -f "$path" ] || fail "$path is not a file"
	path=$(cd "$(dirname "$path")" && pwd)/$(basename "$path")
	case "$path" in
	*[[:space:]]*) fail "'$path' holds white space; move the binary to a plain path" ;;
	esac
	added="$added $target=$path"
	shift 2
done
[ -n "$setup" ] || fail "no Windows Setup executable; $usage"
for target in $targets; do
	case " $added" in
	*" $target="*) ;;
	*) fail "no binary for $target; $usage" ;;
	esac
done

for tool in file git grep jq npm openssl sha256sum od; do
	command -v "$tool" >/dev/null 2>&1 || fail "$tool is not installed"
done
[ "$(uname -s) $(uname -m)" = "Linux x86_64" ] || fail "release.sh runs on Linux x86_64: it runs the linux-x64 binary"
[ -z "$(git status --porcelain)" ] || fail "the working tree has uncommitted changes; commit or remove them first"
manifest=$(sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
[ "$manifest" = "$version" ] || fail "Cargo.toml's version is $manifest, not $version"
for file in release.pub release.pem; do
	[ -f "$keys/$file" ] || fail "$keys/$file is missing"
done

key=$(tr -d ' \n' <"$keys/release.pub")
echo "$key" | grep -Eq '^[0-9a-f]{64}$' || fail "$keys/release.pub is not 64 lower-case hex digits"
# The private key must be the one the binary will trust.
pem_key=$(openssl pkey -in "$keys/release.pem" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n')
[ "$pem_key" = "$key" ] || fail "release.pem does not belong to release.pub"
# Bootstrap scripts carry their trust root; both must already hold this key.
grep -q "^RELEASE_KEY=\"$key\"\$" install.sh || fail "install.sh does not hold the key in $keys/release.pub"
grep -Fxq "\$ReleaseKey = '$key'" install.ps1 || fail "install.ps1 does not hold the key in $keys/release.pub"
commit=$(git rev-parse HEAD)

# check <target> <binary>: the format of <target>, the build stamp of this version, commit and key
# inside (src/sys/release.rs, BUILD_STAMP), and the notices the build job wrote beside it for the
# Rust triple it built.
check() {
	case "$1" in
	linux-x64) format="ELF 64-bit LSB.*x86-64" triple=x86_64-unknown-linux-musl ;;
	linux-arm64) format="ELF 64-bit LSB.*ARM aarch64" triple=aarch64-unknown-linux-musl ;;
	darwin-arm64) format="Mach-O 64-bit.*arm64" triple=aarch64-apple-darwin ;;
	darwin-x64) format="Mach-O 64-bit.*x86_64" triple=x86_64-apple-darwin ;;
	windows-x64) format="PE32\+ executable.*x86-64" triple=x86_64-pc-windows-msvc ;;
	esac
	for edition in full core; do
		path=$2
		if [ "$edition" = core ]; then path="$2-core"; fi
		file -b "$path" | grep -Eq "$format" || fail "$path is not a $1 executable: $(file -b "$path")"
		stamp="cataly-build:$version:$commit:$key:$edition"
		grep -aqF "$stamp" "$path" || fail "$path lacks the build stamp $stamp"
	done
	notices="$(dirname "$2")/THIRD-PARTY-NOTICES-$1.txt"
	[ -f "$notices" ] || fail "$notices is missing; it comes with the binary in the artifact binary-$1"
	[ "$(head -n 1 "$notices")" = "Third-party software in Cataly (target $triple, editions: full and core)" ] ||
		fail "$notices is not the notices of $triple"
}

for pair in $added; do
	check "${pair%%=*}" "${pair#*=}"
done
file -b "$setup" | grep -Eq 'PE32\+ executable .*[(]GUI[)].*x86-64' ||
	fail "$setup is not a graphical Windows x64 executable: $(file -b "$setup")"

out="$(dirname "$repo")/release-local/v$version"
[ ! -e "$out" ] || fail "$out exists; remove it to sign $version again"
part="$out.part"
rm -rf "$part"
mkdir -p "$part"
work=$(mktemp -d "${TMPDIR:-/tmp}/cataly-release.XXXXXX") || fail "no temporary folder"
trap 'rm -rf "$work"' EXIT INT TERM

packs=""
for pair in $added; do
	target=${pair%%=*}
	binary="$part/cataly-$version-$target"
	cp "${pair#*=}" "$binary"
	cp "${pair#*=}-core" "$binary-core"
	chmod 755 "$binary" "$binary-core"
	cp "$(dirname "${pair#*=}")/THIRD-PARTY-NOTICES-$target.txt" "$part/"
	chmod 644 "$part/THIRD-PARTY-NOTICES-$target.txt"
	packs="$packs $target=$binary"
done

bin="$part/cataly-$version-linux-x64"
for edition in full core; do
	path=$bin
	if [ "$edition" = core ]; then path="$bin-core"; fi
	report=$("$path" version --json) || fail "$path gave no version report"
	printf '%s\n' "$report" | jq -e --arg v "$version" --arg c "$commit" --arg e "$edition" \
		'.version == $v and .commit == $c and .target == "linux-x64" and .edition == $e' >/dev/null ||
		fail "$path gave an unexpected version report: $report"
done
"$bin" extension >"$part/cataly-$version.ts" || fail "the linux-x64 binary wrote no extension"
cp install.sh install.ps1 "$part/"
cp "$setup" "$part/cataly-windows-x64-setup.exe"
cp LICENSE "$part/"
# shellcheck disable=SC2086 # one word per target; release paths hold no white space
sh scripts/npm-pack.sh "$version" "$part" $packs

(
	cd "$part"
	for file in *; do
		case "$file" in
		SHA256SUMS*) ;;
		*) sha256sum -- "$file" ;;
		esac
	done >"$work/SHA256SUMS"
)
mv "$work/SHA256SUMS" "$part/SHA256SUMS"
openssl pkeyutl -sign -rawin -inkey "$keys/release.pem" -in "$part/SHA256SUMS" -out "$work/sig" ||
	fail "signing failed"
openssl pkeyutl -verify -rawin -inkey "$keys/release.pem" -sigfile "$work/sig" -in "$part/SHA256SUMS" >/dev/null ||
	fail "the signature does not verify"
od -An -v -tx1 "$work/sig" | tr -d ' \n' >"$part/SHA256SUMS.sig"

mv "$part" "$out"
echo "Cataly $version (commit $commit) in $out:"
ls -l "$out"
