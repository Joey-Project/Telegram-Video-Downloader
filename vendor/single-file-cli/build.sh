#!/usr/bin/env bash

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
deno_bin="${DENO_BIN:-deno}"
output_path="${1:-$script_dir/dist/single-file}"

if ! command -v "$deno_bin" >/dev/null 2>&1; then
	printf 'Deno 2.9.8 is required; set DENO_BIN to that executable.\n' >&2
	exit 127
fi

version_line="$("$deno_bin" --version | sed -n '1p')"
case "$version_line" in
	"deno 2.9.8 "*) ;;
	*)
		printf 'Expected Deno 2.9.8, found: %s\n' "$version_line" >&2
		exit 2
		;;
esac

case "$output_path" in
	/*) ;;
	*) output_path="$PWD/$output_path" ;;
esac
mkdir -p -- "$(dirname -- "$output_path")"

cd -- "$script_dir"
DENO_NO_UPDATE_CHECK=1 "$deno_bin" compile \
	--vendor \
	--cached-only \
	--frozen \
	--no-check \
	--allow-read \
	--allow-write \
	--allow-net \
	--allow-env \
	--allow-run \
	--output "$output_path" \
	./single-file
