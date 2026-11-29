#!/bin/sh
set -eu

source_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
prefix=${PREFIX:-"$HOME/.local"}
case "$prefix" in
    /*) ;;
    *) printf '%s\n' 'PREFIX must be an absolute directory' >&2; exit 1 ;;
esac

install -d "$prefix/bin" "$prefix/share/facade"
install -m 644 "$source_dir/config.example.toml" "$prefix/share/facade/config.example.toml"
install -m 755 "$source_dir/facade" "$prefix/bin/facade"
printf 'archive-v1\n' > "$prefix/share/facade/install-kind"
printf 'Installed %s\n' "$prefix/bin/facade"
