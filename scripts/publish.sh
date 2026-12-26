#!/bin/sh
# Publishes one Cataly version after the release workflow built it (DESIGN 11.4). Run it on the
# owner's Linux x64 machine, in a clean checkout of the tag v<version>:
#
#   sh scripts/publish.sh <version> [--prerelease] [--dry-run] [--notes <file>]
#
#   1. The release workflow run for the tag v<version> must have succeeded on this commit. Its four
#      artifacts binary-<target> are downloaded and each binary and the Windows Setup must match
#      the "sha256 <asset name>" check-run annotation of the job "build twice (<target>)",
#      read through the GitHub API.
#   2. scripts/release.sh signs them into release-local/v<version>, next to the repository. An
#      existing folder from an earlier run is kept and checked instead: both installers as in this
#      checkout, every file listed in SHA256SUMS with its hash, the signature against the key in
#      install.sh, each executable with its reported SHA-256, and all five npm tarballs.
#   3. Installs under `env -i` with separate temporary HOME and XDG_* folders: install.sh, then
#      `cataly status --install`; and upgrades from the newest earlier stable release and from
#      both 0.3.0 binaries when available. Each old hub starts and stops with a minimal config,
#      then `cataly update --from` the folder must leave a working hub reporting this version.
#      For 0.3.0, roll back to the exact original executable and repeat the whole hub/update check.
#   4. The GitHub release: a draft is created (notes from release-notes/v<version>.md or
#      --notes <file>) unless the release exists, in which case it is continued. Only missing assets
#      are uploaded; an asset already there is never replaced, and a published release gets
#      nothing. Every asset is downloaded back and must equal the folder's file; the count must
#      match and the downloaded SHA256SUMS must carry a valid signature by the key in install.sh.
#   5. npm: cataly-<target> for each target, then cataly. Each exact version must be downloadable
#      byte for byte and tagged latest (next with --prerelease) before continuing. Existing versions
#      are checked, not republished; an interrupted tag change can be resumed.
#   6. Only then is the draft published, marked latest (or as a prerelease with --prerelease).
#
# Every step can run again: a rerun after a failure continues where it stopped. --dry-run changes
# nothing on GitHub or npm and prints each such command instead; the local steps (downloads,
# release.sh, the installs) still run. It stops at the first failure.
#
# Needs gh (logged in to GitHub), npm (logged in to npm), git, jq, openssl, sha256sum, od and
# what release.sh needs.
set -eu

fail() {
	echo "publish: $*" >&2
	exit 1
}

say() {
	echo "publish: $*"
}

repo_slug=vntrevx/Cataly
targets="linux-x64 linux-arm64 darwin-arm64 windows-x64"
packages=""
for target in $targets; do
	packages="$packages cataly-$target"
done
packages="$packages cataly"
usage="usage: sh scripts/publish.sh <version> [--prerelease] [--dry-run] [--notes <file>]"
[ $# -ge 1 ] || fail "$usage"
version=$1
shift
pre=false
dry=false
notes=""
while [ $# -gt 0 ]; do
	case "$1" in
	--prerelease) pre=true ;;
	--dry-run) dry=true ;;
	--notes)
		[ $# -ge 2 ] || fail "$usage"
		[ -f "$2" ] || fail "$2 is not a file"
		notes=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
		shift
		;;
	*) fail "$usage" ;;
	esac
	shift
done
echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$' || fail "'$version' is not a version such as 1.2.3"
case "$version" in
*-*) [ "$pre" = true ] || fail "$version is a prerelease version; pass --prerelease" ;;
esac
tag="v$version"
setup="cataly-windows-x64-setup.exe"
dist=latest
[ "$pre" = false ] || dist=next

for tool in gh git jq npm openssl sha256sum od; do
	command -v "$tool" >/dev/null 2>&1 || fail "$tool is not installed"
done
[ "$(uname -s) $(uname -m)" = "Linux x86_64" ] || fail "publish.sh runs on Linux x86_64: it installs the linux-x64 binary"
repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
out="$(dirname "$repo")/release-local/$tag"
if [ -z "$notes" ] && [ -f "release-notes/$tag.md" ]; then
	notes="$repo/release-notes/$tag.md"
fi
commit=$(git rev-parse HEAD)
tagged=$(git rev-parse -q --verify "refs/tags/$tag^{commit}") || fail "there is no tag $tag here; run git fetch --tags"
[ "$tagged" = "$commit" ] || fail "HEAD is $commit, not $tag ($tagged); run git checkout $tag"
key=$(sed -n 's/^RELEASE_KEY="\([0-9a-f]\{64\}\)"$/\1/p' install.sh)
[ -n "$key" ] || fail "install.sh holds no release key"
grep -Fxq "\$ReleaseKey = '$key'" install.ps1 || fail "install.ps1 does not hold the same release key as install.sh"
gh auth status >/dev/null 2>&1 || fail "gh is not logged in; run gh auth login"
npm whoami >/dev/null 2>&1 || fail "npm is not logged in; run npm login"

work=$(mktemp -d "${TMPDIR:-/tmp}/cataly-publish.XXXXXX") || fail "no temporary folder"
runtime_root=""
hub=""
cleanup() {
	if [ -n "$hub" ]; then
		kill -TERM "$hub" 2>/dev/null || true
		wait "$hub" 2>/dev/null || true
	fi
	# Installed versions are read-only folders.
	chmod -R u+w "$work" 2>/dev/null || true
	rm -rf "$work" ${runtime_root:+"$runtime_root"}
}
trap cleanup EXIT
trap 'exit 130' INT TERM
case "$work" in
*[[:space:]]*) fail "the temporary folder $work holds white space; set TMPDIR to a plain path" ;;
esac

# Runs a command that changes GitHub or npm, or with --dry-run prints it.
act() {
	if [ "$dry" = true ]; then
		printf 'dry-run:'
		printf " '%s'" "$@"
		echo
	else
		"$@"
	fi
}

sha256() {
	sha256sum "$1" | cut -d' ' -f1
}

# verify_signature <SHA256SUMS> <SHA256SUMS.sig>: the hex ed25519 signature against install.sh's key.
verify_signature() {
	sig=$(tr -d ' \n' <"$2")
	echo "$sig" | grep -Eq '^[0-9a-f]{128}$' || fail "$2 is not a hex ed25519 signature"
	# An ed25519 public key in DER: the SubjectPublicKeyInfo prefix, then the 32 key bytes.
	unhex "302a300506032b6570032100$key" >"$work/release.der"
	unhex "$sig" >"$work/sig.bin"
	openssl pkeyutl -verify -pubin -keyform DER -inkey "$work/release.der" -rawin -in "$1" \
		-sigfile "$work/sig.bin" >/dev/null 2>&1 || fail "the signature of $1 does not verify with the key in install.sh"
}

# unhex <hex>: the bytes.
unhex() {
	echo "$1" | sed 's/../& /g' | tr ' ' '\n' | while read -r byte; do
		[ -z "$byte" ] || printf '%b' "\\0$(printf %o "$((0x$byte))")"
	done
}

# names <folder>: the names of the files in <folder>, one per line, sorted.
names() {
	for path in "$1"/*; do
		[ ! -e "$path" ] || echo "${path##*/}"
	done | LC_ALL=C sort
}

# digest <target>: the SHA-256 the build job of <target> reported.
digest() {
	echo " $digests" | sed "s/.* $1=\([0-9a-f]*\).*/\1/"
}

# annotated_digest <file>: return this build job's single SHA-256 for <file>.
annotated_digest() {
	hash=$(raw "$annotations" | jq -r --arg t "sha256 $1" '[.[] | select(.title == $t) | .message] | if length == 1 then .[0] else empty end')
	echo "$hash" | grep -Eq '^[0-9a-f]{64}$' ||
		fail "the $target build job of $run_url reported no single SHA-256 of $1"
	echo "$hash"
}

# raw <text>: <text> as is. dash's echo expands backslash escapes, which breaks JSON from the API
# (a "\n" in a commit message becomes a raw newline that jq refuses).
raw() {
	printf '%s\n' "$1"
}

say "1/6 the release workflow run of $tag"
runs=$(gh api "repos/$repo_slug/actions/workflows/release.yml/runs?event=push&branch=$tag&per_page=100") ||
	fail "the release workflow runs could not be read"
run=$(raw "$runs" | jq -c --arg tag "$tag" '[.workflow_runs[] | select(.head_branch == $tag)] | sort_by(.created_at) | last // empty')
[ -n "$run" ] || fail "no release workflow run for $tag; push the tag first"
run_id=$(raw "$run" | jq -r .id)
run_url=$(raw "$run" | jq -r .html_url)
[ "$(raw "$run" | jq -r .status)" = completed ] || fail "the release run $run_url is still running; publish after it ends"
conclusion=$(raw "$run" | jq -r .conclusion)
[ "$conclusion" = success ] || fail "the release run $run_url ended '$conclusion'; nothing of it is published"
[ "$(raw "$run" | jq -r .head_sha)" = "$commit" ] || fail "the release run $run_url built another commit than $tag ($commit)"
jobs=$(gh api "repos/$repo_slug/actions/runs/$run_id/jobs?per_page=100") || fail "the jobs of $run_url could not be read"
digests=""
for target in $targets; do
	job=$(raw "$jobs" | jq -r --arg n "build twice ($target)" '[.jobs[] | select(.name == $n and .conclusion == "success") | .id] | first // empty')
	[ -n "$job" ] || fail "the release run $run_url has no successful job 'build twice ($target)'"
	annotations=$(gh api "repos/$repo_slug/check-runs/$job/annotations") || fail "the annotations of the $target build job could not be read"
	hash=$(annotated_digest "cataly-$version-$target")
	digests="$digests $target=$hash"
	say "  $target: $hash"
	if [ "$target" = windows-x64 ]; then
		setup_digest=$(annotated_digest "$setup")
		say "  $setup: $setup_digest"
	fi
done
say "  run $run_url"

say "2/6 the signed folder $out"
if [ -e "$out" ]; then
	say "  kept from an earlier run; checking it"
else
	set --
	for target in $targets; do
		gh run download "$run_id" -R "$repo_slug" -n "binary-$target" --dir "$work/$target" >/dev/null ||
			fail "the artifact binary-$target of $run_url could not be downloaded (artifacts expire after 90 days)"
		asset="cataly-$version-$target"
		binary="$work/$target/$asset"
		[ -f "$binary" ] || fail "the artifact binary-$target holds no $asset"
		got=$(sha256 "$binary")
		expected=$(digest "$target")
		[ "$got" = "$expected" ] ||
			fail "$asset from $run_url has SHA-256 $got; its build job reported $expected"
		set -- "$@" --add "$target=$binary"
	done
	[ -f "$work/windows-x64/$setup" ] || fail "the artifact binary-windows-x64 holds no $setup"
	got=$(sha256 "$work/windows-x64/$setup")
	[ "$got" = "$setup_digest" ] ||
		fail "$setup from $run_url has SHA-256 $got; its build job reported $setup_digest"
	sh scripts/release.sh "$version" "$@" --setup "$work/windows-x64/$setup"
fi
for installer in install.sh install.ps1; do
	cmp -s "$installer" "$out/$installer" || fail "$out/$installer differs from this checkout's $installer"
done
for file in SHA256SUMS SHA256SUMS.sig; do
	[ -f "$out/$file" ] || fail "$out lacks $file"
done
(cd "$out" && sha256sum -c --quiet --strict SHA256SUMS) || fail "a file in $out does not match SHA256SUMS"
listed=$(cut -c67- "$out/SHA256SUMS" | LC_ALL=C sort)
files=$(names "$out" | grep -vxF -e SHA256SUMS -e SHA256SUMS.sig)
[ "$listed" = "$files" ] || fail "SHA256SUMS in $out does not list exactly the files there"
verify_signature "$out/SHA256SUMS" "$out/SHA256SUMS.sig"
# A reused folder can have a valid signature but belong to a different set of targets.
set -- LICENSE install.sh install.ps1 "$setup" "cataly-$version.ts"
for target in $targets; do
	asset="cataly-$version-$target"
	set -- "$@" "THIRD-PARTY-NOTICES-$target.txt" "$asset" "$asset-core"
	grep -Fxq "$(digest "$target")  $asset" "$out/SHA256SUMS" ||
		fail "$out/$asset is not the binary the $target build job reported"
	cmp -s "$out/$asset" "$out/$asset-core" ||
		fail "$out/$asset-core is not identical to $asset"
done
if ! grep -Fxq "$setup_digest  $setup" "$out/SHA256SUMS"; then
	fail "$out/$setup is not the Setup executable the windows-x64 build job reported"
fi
for package in $packages; do
	set -- "$@" "$package-$version.tgz"
	[ -f "$out/$package-$version.tgz" ] ||
		fail "$out lacks the required npm tarball $package-$version.tgz; nothing is published"
done
[ "$listed" = "$(printf '%s\n' "$@" | LC_ALL=C sort)" ] ||
	fail "$out does not contain exactly the release assets for $targets; nothing is published"
say "  signed by $key; every file matches"

# A sandbox for one install: its own HOME and XDG_* folders, nothing else from this environment
# but PATH.
# A long TMPDIR or asset name would send hub.sock to the user's fallback runtime directory.
runtime_root=$(mktemp -d /tmp/cataly-smoke.XXXXXX) || fail "no temporary runtime folder"
sandbox_id=0
new_sandbox() {
	sandbox="$work/$1"
	sandbox_id=$((sandbox_id + 1))
	runtime="$runtime_root/$sandbox_id"
	c="$sandbox/home/.local/bin/cataly"
	mkdir -p "$sandbox/home" "$sandbox/config/cataly" "$sandbox/state" "$sandbox/data" "$sandbox/cache" "$runtime" "$sandbox/tmp"
	chmod 700 "$runtime"
}
# isolated <command>...: runs it in the sandbox. Call it in a subshell: it replaces the shell.
isolated() {
	exec env -i PATH="$PATH" HOME="$sandbox/home" XDG_CONFIG_HOME="$sandbox/config" \
		XDG_STATE_HOME="$sandbox/state" XDG_DATA_HOME="$sandbox/data" XDG_CACHE_HOME="$sandbox/cache" \
		XDG_RUNTIME_DIR="$runtime" TMPDIR="$sandbox/tmp" "$@"
}
# hub_start <name>: the sandbox's hub, until it answers (10 s at most).
hub_start() {
	(isolated "$c" hub 2>"$sandbox/hub-$1.err") &
	hub=$!
	tries=0
	until (isolated "$c" status >/dev/null 2>&1); do
		if ! kill -0 "$hub" 2>/dev/null; then
			cat "$sandbox/hub-$1.err" >&2
			hub=""
			fail "the $1 hub ended at its start"
		fi
		tries=$((tries + 1))
		[ "$tries" -le 100 ] || fail "the $1 hub did not answer within 10 s"
		sleep 0.1
	done
}
hub_stop() {
	kill -TERM "$hub"
	wait "$hub" || true
	hub=""
}
# hub_status <name>: the hub's status, which must name <version> and no config error.
hub_status() {
	(isolated "$c" status --json) >"$sandbox/status-$1.json" ||
		fail "cataly status --json failed against the $1 hub"
	jq -e --arg v "$2" '.version == $v and .config_error == null' "$sandbox/status-$1.json" >/dev/null ||
		fail "the $1 hub does not report version $2 without a config error: $(cat "$sandbox/status-$1.json")"
}

check_installed() {
	cmp -s "$c" "$out/cataly-$version-linux-x64" || fail "$c differs from the signed $tag binary"
	(isolated "$c" version --json) | jq -e --arg v "$version" --arg c "$commit" \
		'.version == $v and .commit == $c and .target == "linux-x64" and (has("edition") | not)' >/dev/null ||
		fail "$c did not report the installed release $tag"
}

# Exercise the installed updater, with a working hub on both sides of the switch.
update_and_check() {
	hub_start "$previous"
	hub_status "$previous" "$prev"
	hub_stop
	(isolated "$c" update --from "$out") || fail "cataly update --from $out failed over $old"
	check_installed
	hub_start "$tag"
	hub_status "$tag" "$version"
	hub_stop
}

# upgrade <old asset> [installer environment]: verify the starting binary as well as the result.
upgrade() {
	old=$1
	shift
	new_sandbox "upgrade-$old"
	(isolated "$@" sh "$prev_dir/install.sh" "$prev_dir") || fail "install.sh of $previous failed for $old"
	cmp -s "$c" "$prev_dir/$old" || fail "install.sh of $previous did not install $old"
	printf '[update]\ncheck = false\n\n[omp]\npath = "%s"\n' "$sandbox/no-omp" >"$sandbox/config/cataly/config.toml"
	chmod 600 "$sandbox/config/cataly/config.toml"
	update_and_check
	if [ "$legacy" = true ]; then
		say "  roll back to $old and upgrade again"
		(isolated "$c" rollback) || fail "cataly rollback to $old failed"
		cmp -s "$c" "$prev_dir/$old" || fail "cataly rollback did not restore $old"
		update_and_check
	fi
}

say "3/6 installs in empty homes"
new_sandbox fresh
(isolated sh "$out/install.sh" "$out") || fail "install.sh failed"
(isolated "$c" status --install) || fail "cataly status --install failed"
check_installed
releases=$(gh api --paginate "repos/$repo_slug/releases?per_page=100") || fail "the release list could not be read"
# Only 0.3.0 shipped distinct binaries. Newer releases carry a second filename, not a second build.
upgrades=$(raw "$releases" | jq -sr --arg v "${version%%-*}" --argjson pre "$pre" '
	def components: split(".") | map(tonumber);
	($v | components) as $this
	| [.[][] | select((.draft | not) and (.prerelease | not) and (.tag_name | test("^v[0-9]+\\.[0-9]+\\.[0-9]+$")))
	  | (.tag_name | ltrimstr("v")) as $version
	  | select(any(.assets[]?; .name == "SHA256SUMS")
	           and any(.assets[]?; .name == "cataly-\($version).ts"))
	  | {tag: .tag_name, n: ($version | components),
	     legacy: ($version == "0.3.0" and any(.assets[]?; .name == "cataly-0.3.0-linux-x64-core"))}]
	| sort_by(.n)
	| if ($pre | not) and (.[-1].n > $this) then error("newer stable release \(.[-1].tag) is already published")
	  else map(select(.n < $this)) end
	| .[-1].tag as $latest
	| .[] | select(.tag == $latest or .legacy) | [.tag, .legacy] | @tsv')
if [ -z "$upgrades" ]; then
	say "  no earlier stable release: the upgrade check starts with the second release"
fi
while read -r previous legacy <&3 && [ -n "$previous" ]; do
	say "  upgrade from $previous"
	prev=${previous#v}
	prev_dir="$work/$previous"
	asset="cataly-$prev-linux-x64"
	set -- --pattern "$asset"
	if [ "$legacy" = true ]; then
		set -- "$@" --pattern "$asset-core"
	fi
	gh release download "$previous" -R "$repo_slug" --dir "$prev_dir" --pattern SHA256SUMS --pattern SHA256SUMS.sig \
		--pattern install.sh "$@" --pattern "cataly-$prev.ts" >/dev/null ||
		fail "release $previous could not be downloaded"
	verify_signature "$prev_dir/SHA256SUMS" "$prev_dir/SHA256SUMS.sig"
	# The previous installer itself runs here. Check the downloaded subset before executing it.
	for name in $(names "$prev_dir"); do
		case "$name" in SHA256SUMS | SHA256SUMS.sig) continue ;; esac
		grep -Fxq "$(sha256 "$prev_dir/$name")  $name" "$prev_dir/SHA256SUMS" ||
			fail "$name of $previous does not match its signed SHA256SUMS"
	done
	upgrade "$asset"
	if [ "$legacy" = true ]; then
		upgrade "$asset-core" CATALY_EDITION=core
	fi
done 3<<EOF
$upgrades
EOF

say "4/6 the GitHub release $tag"
if view=$(gh release view "$tag" -R "$repo_slug" --json isDraft,isPrerelease,assets 2>"$work/view.err"); then
	draft=$(raw "$view" | jq -r .isDraft)
	[ "$(raw "$view" | jq -r .isPrerelease)" = "$pre" ] ||
		fail "the release $tag has prerelease $(raw "$view" | jq -r .isPrerelease), not $pre; change it or the --prerelease flag"
	present=$(raw "$view" | jq -r '.assets[].name')
	if [ "$draft" = true ]; then
		say "  continuing the draft"
	else
		say "  already published"
	fi
else
	grep -q 'not found' "$work/view.err" || fail "gh release view $tag failed: $(cat "$work/view.err")"
	[ -n "$notes" ] || fail "there is no release $tag yet: commit release-notes/$tag.md or pass --notes <file>"
	if [ "$pre" = true ]; then
		act gh release create "$tag" -R "$repo_slug" --draft --verify-tag --title "$tag" --notes-file "$notes" --prerelease
	else
		act gh release create "$tag" -R "$repo_slug" --draft --verify-tag --title "$tag" --notes-file "$notes"
	fi
	draft=true
	present=""
fi
for name in $present; do
	[ -f "$out/$name" ] || fail "the release $tag carries $name, which $out lacks"
done
pending=0
for name in $(names "$out"); do
	if printf '%s\n' "$present" | grep -qxF "$name"; then
		continue
	fi
	[ "$draft" = true ] || fail "the published release $tag lacks $name; nothing is added to a published release"
	act gh release upload "$tag" -R "$repo_slug" "$out/$name"
	pending=$((pending + 1))
done
back="$work/back"
mkdir "$back"
if [ "$dry" = false ] || [ -n "$present" ]; then
	gh release download "$tag" -R "$repo_slug" --dir "$back" >/dev/null || fail "the assets of $tag could not be downloaded back"
fi
for name in $(names "$back"); do
	[ -f "$out/$name" ] || fail "the release $tag carries $name, which $out lacks"
	[ "$(sha256 "$back/$name")" = "$(sha256 "$out/$name")" ] ||
		fail "$name on the release $tag differs from $out/$name; it is never replaced (delete it from the draft by hand)"
done
count=$(names "$back" | wc -l)
total=$(names "$out" | wc -l)
if [ "$dry" = true ]; then
	[ $((count + pending)) -eq "$total" ] || fail "the release would carry $((count + pending)) assets, not $total"
	[ ! -f "$back/SHA256SUMS.sig" ] || verify_signature "$back/SHA256SUMS" "$back/SHA256SUMS.sig"
	say "  read back $count of $total assets (dry run)"
else
	[ "$count" -eq "$total" ] || fail "the release $tag carries $count assets, not $total"
	(cd "$back" && sha256sum -c --quiet --strict SHA256SUMS) || fail "an asset of $tag does not match its SHA256SUMS"
	verify_signature "$back/SHA256SUMS" "$back/SHA256SUMS.sig"
	say "  read back all $total assets; SHA256SUMS is signed by $key"
fi

say "5/6 npm ($dist)"
# on_npm <package>: whether <package>@<version> is on the registry.
on_npm() {
	if got=$(npm view "$1@$version" version 2>"$work/npm.err"); then
		[ "$got" = "$version" ]
	else
		grep -q E404 "$work/npm.err" || fail "npm view $1@$version failed: $(cat "$work/npm.err")"
		return 1
	fi
}

# Both npm publish and npm dist-tag add can move latest. Check it before either write.
read_tag() {
	if tags=$(npm view "$1" dist-tags --json 2>"$work/npm.err"); then
		tagged_version=$(raw "$tags" | jq -r --arg t "$dist" '.[$t] // empty')
	else
		if [ "${2:-}" != unpublished ] || ! grep -q E404 "$work/npm.err"; then
			fail "npm view $1 dist-tags failed: $(cat "$work/npm.err")"
		fi
		tagged_version=""
	fi
	if [ "$dist" = latest ] && [ -n "$tagged_version" ]; then
		printf '%s\n' "${tagged_version%%-*}" "$version" | sort -VC ||
			fail "npm latest of $1 is already $tagged_version, newer than $version"
	fi
}

# The launcher depends on the exact platform versions. A visible version alone is not enough:
# fetch the registry tarball into a fresh cache, even when resuming an earlier publication.
mkdir "$work/npm"
for package in $packages; do
	archive="$package-$version.tgz"
	if on_npm "$package"; then
		existing=true
		say "  $package@$version is already on npm"
	else
		existing=false
		read_tag "$package" unpublished
		if [ "$tagged_version" != "$version" ]; then
			act npm publish "$out/$archive" --tag "$dist"
		fi
		[ "$dry" = false ] || continue
		tries=0
		until on_npm "$package"; do
			tries=$((tries + 1))
			[ "$tries" -le 60 ] || fail "$package@$version did not appear on npm within 5 minutes"
			sleep 5
		done
	fi
	npm pack "$package@$version" --pack-destination "$work/npm" --cache "$work/npm-cache" \
		--ignore-scripts --silent >/dev/null || fail "npm could not download $package@$version"
	cmp -s "$work/npm/$archive" "$out/$archive" || fail "$package@$version on npm differs from $out/$archive"
	read_tag "$package"
	if [ "$existing" = true ] && [ "$tagged_version" != "$version" ]; then
		act npm dist-tag add "$package@$version" "$dist"
		[ "$dry" = false ] || continue
		read_tag "$package"
	fi
	[ "$tagged_version" = "$version" ] ||
		fail "npm's dist-tag $dist of $package is '$tagged_version', not $version"
done

say "6/6 publish $tag"
if [ "$draft" = true ]; then
	if [ "$pre" = true ]; then
		act gh release edit "$tag" -R "$repo_slug" --draft=false --prerelease
	else
		act gh release edit "$tag" -R "$repo_slug" --draft=false --latest
	fi
	if [ "$dry" = false ]; then
		[ "$(gh release view "$tag" -R "$repo_slug" --json isDraft --jq .isDraft)" = false ] ||
			fail "the release $tag is still a draft"
	fi
else
	say "  already published"
fi
if [ "$dry" = false ]; then
	say "Cataly $version is published: $run_url, npm $dist"
else
	say "dry run done: nothing on GitHub or npm was changed"
fi
