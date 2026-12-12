#!/bin/sh
for a in "$@"; do
  case "$a" in
    --target=*|-Wl,--fix-cortex-a53-843419|--fix-cortex-a53-843419) ;;
    *) set -- "$@" "$a" ;;
  esac
  shift
done
exec zig cc -target aarch64-linux-musl "$@"
