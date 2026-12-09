# What each published crate's package may hold, sourced by scripts/package-check.sh (and by the layout test that
# checks these rules on made-up lists). `package_list_check <crate> <list file>` reads one path per line, relative to
# the crate's folder inside the .crate (as `tar -tzf` prints them without the `<crate>-<version>/` prefix), prints one
# line per problem and returns 1 when there is any:
#   - forbidden: a path that must never be published (checked first, so its message names the rule);
#   - not allowed: a path outside the crate's allow-list (a new kind of file is a decision, not an accident);
#   - missing: a required file that is not there.
# The library's forbidden list holds every `exclude` entry of tradesmart/Cargo.toml (the tests and modules that read
# outside the crate); the layout test checks that.

# package_forbidden <path>: succeeds when the path must never be in either package. The path is compared in lower case,
# so letter case never hides one (a case-insensitive file system would serve `Tests/Layout.rs` as `tests/layout.rs`).
# This list only names the worst cases first; the guard is the allow-list below, which refuses everything it does not
# name, in any case.
package_forbidden() {
	pkg_lower=$(printf '%s' "$1" | tr 'A-Z' 'a-z')
	case "$pkg_lower" in
	src/conformance/* | src/conformance) return 0 ;;
	tests/layout.rs | tests/live_scan.rs | tests/livedriver_scan.rs | tests/no_float.rs | tests/public_text.rs) return 0 ;;
	# A new binary target (`src/bin/`) in either crate is a decision, never a stray file.
	src/bin/* | src/bin) return 0 ;;
	bin/* | target/* | */target/* | .live-results/* | */.live-results/* | coverage/*) return 0 ;;
	*credentials* | *.secret | .env | .env.* | */.env | */.env.*) return 0 ;;
	*.pem | *.key | *.p12 | *.pfx) return 0 ;;
	esac
	return 1
}

# package_allowed <crate> <path>: succeeds when the path is on the crate's allow-list.
package_allowed() {
	case "$2" in
	.cargo_vcs_info.json | Cargo.toml | Cargo.toml.orig | Cargo.lock | README.md | LICENSE | NOTICE) return 0 ;;
	esac
	case "$1" in
	tradesmart)
		case "$2" in
		src/*.rs | tests/*.rs | benches/*.rs) return 0 ;;
		esac
		;;
	tradesmart-cli)
		case "$2" in
		src/*.rs) return 0 ;;
		esac
		;;
	esac
	return 1
}

# package_required <crate>: the files every package of the crate must hold.
package_required() {
	case "$1" in
	tradesmart) echo "Cargo.toml Cargo.toml.orig Cargo.lock README.md LICENSE NOTICE src/lib.rs" ;;
	tradesmart-cli) echo "Cargo.toml Cargo.toml.orig Cargo.lock README.md LICENSE NOTICE src/main.rs" ;;
	esac
}

# package_manifest_check <Cargo.toml>: the packed (normalised) manifest keeps no path dependency, in any dependency
# table (`dependencies`, `dev-dependencies`, `build-dependencies`, each also under `target.<cfg>`), whether as a
# `path = ` line of a `[...dependencies.<name>]` table or inline (`name = { path = ... }`). A target's own `path`
# (`[lib]`, `[[bin]]`, `[[test]]`, `[[bench]]`) is fine. Prints one line per problem and returns 1 when there is any.
package_manifest_check() {
	awk '
		/^[ \t]*\[/ { deps = ($0 ~ /dependencies/); next }
		deps && /^[ \t]*path[ \t]*=/ { print "package check: path dependency in the packed manifest, line " NR ": " $0; bad = 1; next }
		deps && /\{([^}]*[ ,])?path[ \t]*=/ { print "package check: path dependency in the packed manifest, line " NR ": " $0; bad = 1 }
		END { exit bad }
	' "$1"
}

package_list_check() {
	pkg_crate=$1
	pkg_list=$2
	case "$pkg_crate" in
	tradesmart | tradesmart-cli) ;;
	*)
		echo "package check: unknown crate $pkg_crate (only tradesmart and tradesmart-cli are published)"
		return 1
		;;
	esac
	pkg_bad=0
	while IFS= read -r pkg_path; do
		[ -n "$pkg_path" ] || continue
		case "$pkg_path" in */) continue ;; esac # a folder entry
		if package_forbidden "$pkg_path"; then
			echo "package check: $pkg_crate: forbidden file in the package: $pkg_path"
			pkg_bad=1
		elif ! package_allowed "$pkg_crate" "$pkg_path"; then
			echo "package check: $pkg_crate: file not allowed in the package (add it to scripts/package-rules.sh only on purpose): $pkg_path"
			pkg_bad=1
		fi
	done <"$pkg_list"
	for pkg_need in $(package_required "$pkg_crate"); do
		if ! grep -Fqx "$pkg_need" "$pkg_list"; then
			echo "package check: $pkg_crate: required file missing from the package: $pkg_need"
			pkg_bad=1
		fi
	done
	return "$pkg_bad"
}
