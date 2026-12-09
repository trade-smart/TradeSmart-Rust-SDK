#!/bin/sh
# Refuses to release a version whose text or version numbers are not ready. A crates.io version is immutable: its
# README is shown on crates.io and docs.rs for that version forever, so this runs before the tag (release run book,
# step 1) and again first in the release workflow's tag job. It passes only when
#   - the workspace version (Cargo.toml [workspace.package]), tradesmart::VERSION (tradesmart/src/version.rs), the
#     login command's requirement on the library (tradesmart-cli/Cargo.toml) and both crates' Cargo.lock entries are
#     <version>,
#   - CHANGELOG.md has exactly one heading "## [<version>] — YYYY-MM-DD" (dated, not "unreleased") and it is the first
#     versioned heading (an "## [Unreleased]" section for later changes may stay above it),
#   - README.md, the two crate READMEs and the guide pages (docs/guide/*.md) say "unreleased" nowhere;
# otherwise it names each file and line that is not ready and exits 1. It reads the files of the sdk-rust/ folder it
# lives in, from any working folder:
#   docker compose run --rm dev sh scripts/releasecheck.sh 2.3.0
set -eu
cd "$(dirname "$0")/.."

version=${1:-}
if ! printf '%s\n' "$version" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+'; then
	printf 'release check: usage: sh scripts/releasecheck.sh X.Y.Z (the version without the v, not "%s")\n' "$version" >&2
	exit 1
fi
# The version as a pattern: its dots match only dots.
pattern=$(printf '%s' "$version" | sed 's/\./\\./g')
problems=0

problem() {
	# (printf, not echo: the message quotes file text, and dash's echo expands backslash escapes in it)
	printf 'release check: %s\n' "$1" >&2
	problems=$((problems + 1))
}

# first_line FILE PATTERN: the number of the first line matching the extended PATTERN (empty when none).
first_line() {
	grep -En "$2" "$1" 2>/dev/null | head -n 1 | cut -d: -f1
}

# The workspace version: the first `version = "..."` after [workspace.package].
if [ ! -f Cargo.toml ]; then
	problem "Cargo.toml: missing (run from sdk-rust/)"
else
	start=$(first_line Cargo.toml '^\[workspace\.package\]')
	line=""
	if [ -n "$start" ]; then
		line=$(awk -v s="$start" 'NR > s && /^\[/ { exit } NR > s && /^version = "/ { print NR; exit }' Cargo.toml)
	fi
	if [ -z "$line" ]; then
		problem "Cargo.toml: no version = \"$version\" in [workspace.package]"
	else
		code=$(sed -n "${line}s/^version = \"\(.*\)\"\$/\1/p" Cargo.toml)
		[ "$code" = "$version" ] || problem "Cargo.toml:$line: the workspace version is \"$code\", not \"$version\""
	fi
fi

# tradesmart::VERSION: the constant the User-Agent carries (its unit test ties it to the package version).
file=tradesmart/src/version.rs
line=$(first_line "$file" '^pub const VERSION: &str = ')
if [ -z "$line" ]; then
	problem "$file: no line pub const VERSION: &str = \"$version\";"
else
	code=$(sed -n "${line}s/^pub const VERSION: &str = \"\(.*\)\";\$/\1/p" "$file")
	[ "$code" = "$version" ] || problem "$file:$line: tradesmart::VERSION is \"$code\", not \"$version\""
fi

# The login command's requirement on the library: published, it must name exactly this version.
file=tradesmart-cli/Cargo.toml
line=$(first_line "$file" '^tradesmart = \{')
if [ -z "$line" ]; then
	problem "$file: no dependency line tradesmart = { ... version = \"$version\" ... }"
else
	code=$(sed -n "${line}s/.*version = \"\([^\"]*\)\".*/\1/p" "$file")
	[ "$code" = "$version" ] || problem "$file:$line: the requirement on tradesmart is \"$code\", not \"$version\""
fi

# Cargo.lock: both published crates at this version (the lock file is packed into each .crate).
for crate in tradesmart tradesmart-cli; do
	line=$(awk -v n="name = \"$crate\"" '$0 == n { print NR + 1; exit }' Cargo.lock 2>/dev/null || true)
	if [ -z "$line" ]; then
		problem "Cargo.lock: no entry for $crate"
	else
		code=$(sed -n "${line}s/^version = \"\(.*\)\"\$/\1/p" Cargo.lock)
		[ "$code" = "$version" ] || problem "Cargo.lock:$line: $crate is \"$code\", not \"$version\""
	fi
done

# CHANGELOG.md: the version's heading, dated.
if [ ! -f CHANGELOG.md ]; then
	problem "CHANGELOG.md: missing"
else
	headings=$(grep -n "^## \[$pattern\]" CHANGELOG.md || true)
	if [ -z "$headings" ]; then
		problem "CHANGELOG.md: no heading \"## [$version] — YYYY-MM-DD\""
	else
		# (a here-document, so problem() runs in this shell and counts)
		while IFS= read -r entry; do
			line=${entry%%:*}
			text=${entry#*:}
			if printf '%s\n' "$text" | grep -qi 'unreleased'; then
				problem "CHANGELOG.md:$line: the heading of $version says unreleased: $text"
			elif ! printf '%s\n' "$text" | grep -Eqx "## \[$pattern\] — [0-9]{4}-[0-9]{2}-[0-9]{2}"; then
				problem "CHANGELOG.md:$line: the heading of $version is not \"## [$version] — YYYY-MM-DD\": $text"
			fi
		done <<EOF
$headings
EOF
		count=$(printf '%s\n' "$headings" | wc -l | tr -d ' ')
		[ "$count" -eq 1 ] || problem "CHANGELOG.md: more than one heading for $version ($count)"
	fi
	# The newest entry is this version: the first versioned heading below an optional "## [Unreleased]".
	first=$(grep -n '^## \[' CHANGELOG.md | grep -v '^[0-9]*:## \[Unreleased\]' | head -n 1 || true)
	if [ -n "$first" ]; then
		first_version=$(printf '%s\n' "${first#*:}" | sed 's/^## \[\([^]]*\)\].*/\1/')
		[ "$first_version" = "$version" ] ||
			problem "CHANGELOG.md:${first%%:*}: the first version heading is $first_version, not $version: ${first#*:}"
	fi
fi

# The pages crates.io, docs.rs and the repository show for this version say nothing is unreleased.
for file in README.md tradesmart/README.md tradesmart-cli/README.md docs/guide/*.md; do
	if [ ! -f "$file" ]; then
		problem "$file: missing"
		continue
	fi
	marks=$(grep -ni 'unreleased' "$file" || true)
	if [ -n "$marks" ]; then
		while IFS= read -r entry; do
			problem "$file:${entry%%:*}: says unreleased: ${entry#*:}"
		done <<EOF
$marks
EOF
	fi
done

if [ "$problems" -ne 0 ]; then
	echo "release check FAILED: $version is not ready to release ($problems problems)" >&2
	exit 1
fi
echo "release check ok: $version (Cargo.toml, version.rs, tradesmart-cli/Cargo.toml, Cargo.lock, CHANGELOG.md, READMEs, guide)"
