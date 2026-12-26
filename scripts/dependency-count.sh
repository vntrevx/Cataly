#!/bin/sh
# Holds the number of packages each Cataly build depends on to the counts in
# scripts/dependency-ceilings (DESIGN 10.2: few, well-known crates). CI's `cargo deny` job runs it:
#
#   sh scripts/dependency-count.sh [ceilings-file]
#
# Count distinct packages by name and version in each target's normal dependency graph,
# including proc macros but not build-only or dev-only crates. Explicit triples give the same
# counts on every host. Require exact counts: one above means a new dependency, one below a
# ceiling left too high for the next pull request to fill unnoticed. A missing line or a Cargo
# failure also fails the check.
#
# Needs cargo and awk; reads only the locked graph (`cargo tree --locked`).
set -eu
export LC_ALL=C

root="$(cd "$(dirname "$0")/.." && pwd)"
ceilings="${1:-$root/scripts/dependency-ceilings}"
[ -r "$ceilings" ] || {
	echo "dependency-count: cannot read $ceilings" >&2
	exit 1
}
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

failed=
error() {
	echo "::error::dependency-count: $*" >&2
	failed=1
}

check() {
	target=$1 triple=$2
	max=$(awk -v k="$target" '$1 == k { print $2; exit }' "$ceilings")
	case $max in
	'' | *[!0-9]*)
		error "$ceilings has no count for $target"
		return 0
		;;
	esac
	if ! cargo tree --locked --quiet --manifest-path "$root/Cargo.toml" --target "$triple" \
		-e normal --prefix none >"$tmp"; then
		error "cargo tree failed for $target"
		return 0
	fi
	n=$(sed -e 's/ (\*)$//' -e 's/ (proc-macro)//' "$tmp" | grep -v '^$' | sort -u | wc -l | tr -d ' ')
	if [ "$n" -eq "$max" ]; then
		echo "dependency-count: Cataly on $target depends on $n packages"
	elif [ "$n" -gt "$max" ]; then
		error "Cataly on $target depends on $n packages, $((n - max)) more than its $max. A pull request that adds a dependency sets \"$target $n\" in $ceilings and says why the crate is worth it (DESIGN.md 10.2)."
	else
		error "Cataly on $target depends on $n packages, $((max - n)) fewer than its $max: set \"$target $n\" in $ceilings, so the room is not filled unnoticed later."
	fi
}

for t in linux-x64:x86_64-unknown-linux-gnu linux-arm64:aarch64-unknown-linux-gnu \
	darwin-arm64:aarch64-apple-darwin \
	windows-x64:x86_64-pc-windows-msvc; do
	check "${t%%:*}" "${t#*:}"
done
[ -z "$failed" ]
