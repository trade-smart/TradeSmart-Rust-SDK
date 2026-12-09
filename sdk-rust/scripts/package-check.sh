#!/bin/sh
# Checks what crates.io would receive, before a publish makes it permanent. Run from sdk-rust/:
#   docker compose run --rm dev sh scripts/package-check.sh              # every change to the packages (no network)
#   docker compose run --rm deps sh scripts/package-check.sh --release   # the release gate (network, git checkout)
# Steps:
#   1. `cargo package` of tradesmart and tradesmart-cli (--locked): each .crate is built and then compiled on its own
#      from the unpacked package, the login command against the packed library, in a build folder of its own that is
#      emptied first (cargo treats the packed library as a registry crate and never rebuilds a registry crate it has
#      built once, so a reused folder would check the command against an earlier library);
#   2. each .crate's real file list (tar) against scripts/package-rules.sh: required files present, every file on the
#      crate's allow-list, nothing forbidden (the tests that read outside the crate, bin/, target/, live results,
#      credentials, keys);
#   3. each .crate at most 10 MiB (crates.io's limit);
#   4. the packed Cargo.toml has no path dependency in any dependency table (package_manifest_check), and the packed
#      README is the crate's README byte for byte;
#   5. .cargo_vcs_info.json, when cargo wrote one (a git checkout), says path_in_vcs = "sdk-rust/<crate>";
#   6. the docs.rs rehearsal: the unpacked library documented as docs.rs does (every feature, `--cfg docsrs`, the
#      image's pinned nightly), warnings as errors, and its crate page showing the feature badges.
# With --release (the release gate and the release workflow's verify job), also:
#   7. no --allow-dirty (cargo refuses uncommitted changes), and .cargo_vcs_info.json required in both packages;
#   8. scripts/releasecheck.sh <the workspace version>;
#   9. `cargo publish --dry-run --locked` of both crates (reads the crates.io index: needs a network).
set -eu
cd "$(dirname "$0")/.."
. scripts/package-rules.sh

release=0
case "${1:-}" in
"") ;;
--release) release=1 ;;
*)
	echo "package check: usage: sh scripts/package-check.sh [--release]" >&2
	exit 1
	;;
esac

NIGHTLY="${TRADESMART_NIGHTLY:-nightly-2026-12-01}"
LIMIT=10485760 # crates.io's default upload limit, 10 MiB
target="${CARGO_TARGET_DIR:-target}"
start=$(grep -n '^\[workspace\.package\]' Cargo.toml | head -n 1 | cut -d: -f1)
version=$(awk -v s="$start" 'NR > s && /^\[/ { exit } NR > s && /^version = "/ { gsub(/^version = "|"$/, ""); print; exit }' Cargo.toml)
if [ -z "$version" ]; then
	echo "package check: no workspace version in Cargo.toml" >&2
	exit 1
fi
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
problems=0
problem() {
	printf 'package check: %s\n' "$1" >&2
	problems=$((problems + 1))
}

# 1. Package (and verify) both crates. A compiler flag from the environment (the live-order driver's tap build) never
# reaches the published crates' check.
dirty="--allow-dirty"
[ "$release" -eq 0 ] || dirty=""
# A fresh build folder for the packed crates (see step 1 above): an earlier run's compiled library is never reused.
pack="$target/package-check"
rm -rf "$pack"
# shellcheck disable=SC2086 # $dirty is one flag or none
env -u RUSTFLAGS -u RUSTDOCFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_ENCODED_RUSTDOCFLAGS \
	cargo package -p tradesmart -p tradesmart-cli --locked $dirty --target-dir "$pack"

for crate in tradesmart tradesmart-cli; do
	file="$pack/package/$crate-$version.crate"
	if [ ! -f "$file" ]; then
		problem "$crate: $file was not written"
		continue
	fi
	# 2. The real contents.
	tar -tzf "$file" | sed "s#^$crate-$version/##" >"$work/$crate.list"
	if ! package_list_check "$crate" "$work/$crate.list" >"$work/$crate.problems"; then
		while IFS= read -r line; do problem "${line#package check: }"; done <"$work/$crate.problems"
	fi
	# 3. The size.
	size=$(wc -c <"$file" | tr -d ' ')
	[ "$size" -le "$LIMIT" ] || problem "$crate: the .crate is $size bytes, over crates.io's $LIMIT"
	# 4. The packed manifest and README.
	mkdir -p "$work/unpacked"
	tar -xzf "$file" -C "$work/unpacked"
	packed="$work/unpacked/$crate-$version"
	# Any `path` in a dependency table (not only `path = "..`); a target's own `path` (`[lib]`, `[[bin]]`) is fine.
	if ! package_manifest_check "$packed/Cargo.toml" >"$work/paths"; then
		while IFS= read -r line; do problem "$crate: ${line#package check: }"; done <"$work/paths"
	fi
	cmp -s "$packed/README.md" "$crate/README.md" || problem "$crate: the packed README.md differs from $crate/README.md"
	# 5. Where the package came from.
	if [ -f "$packed/.cargo_vcs_info.json" ]; then
		grep -q "\"path_in_vcs\": \"sdk-rust/$crate\"" "$packed/.cargo_vcs_info.json" ||
			problem "$crate: .cargo_vcs_info.json has no \"path_in_vcs\": \"sdk-rust/$crate\""
		if [ "$release" -eq 1 ] && grep -q '"dirty": true' "$packed/.cargo_vcs_info.json"; then
			problem "$crate: packaged from a checkout with uncommitted changes"
		fi
	elif [ "$release" -eq 1 ]; then
		problem "$crate: no .cargo_vcs_info.json (a release is packaged from a git checkout)"
	else
		echo "package check: $crate: no .cargo_vcs_info.json (not a git checkout cargo can read; required with --release)"
	fi
	echo "package check: $crate $version: $(wc -l <"$work/$crate.list" | tr -d ' ') files, $size bytes"
done

# 6. docs.rs: the unpacked library, every feature, --cfg docsrs (its manifest's rustdoc-args), the pinned nightly.
if [ -d "$work/unpacked/tradesmart-$version" ]; then
	rm -rf "$target/docsrs/doc" # never read an earlier run's pages
	env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_ENCODED_RUSTDOCFLAGS RUSTDOCFLAGS="--cfg docsrs -D warnings" \
		cargo "+$NIGHTLY" doc --manifest-path "$work/unpacked/tradesmart-$version/Cargo.toml" \
		--all-features --no-deps --locked --target-dir "$target/docsrs"
	# The feature badges docs.rs shows (`--cfg docsrs` and the crate's doc_cfg attribute).
	for feature in blocking cli testing; do
		grep -q "Available on crate feature \`$feature\` only" "$target/docsrs/doc/tradesmart/index.html" ||
			problem "docs.rs: the crate page shows no \"$feature\" feature badge"
	done
else
	problem "docs.rs: no unpacked tradesmart-$version to document"
fi

if [ "$release" -eq 1 ]; then
	# 8. The release text and the version numbers.
	sh scripts/releasecheck.sh "$version" || problems=$((problems + 1))
	# 9. The publish itself, short of the upload.
	env -u RUSTFLAGS -u RUSTDOCFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_ENCODED_RUSTDOCFLAGS \
		cargo publish -p tradesmart -p tradesmart-cli --dry-run --locked --target-dir "$pack" || problems=$((problems + 1))
fi

if [ "$problems" -ne 0 ]; then
	echo "package check FAILED: $problems problems" >&2
	exit 1
fi
if [ "$release" -eq 1 ]; then
	echo "package check ok: tradesmart and tradesmart-cli $version, release (packages, docs.rs, release text, publish dry run)"
else
	echo "package check ok: tradesmart and tradesmart-cli $version (packages, contents, manifests, sizes, docs.rs)"
fi
