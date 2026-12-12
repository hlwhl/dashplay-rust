#!/bin/sh
args=""
for a in "$@"; do
  case "$a" in
    --target=*) ;;
    *) set -- "$@" "$a" ;;
  esac
  shift
done
exec zig cc -target aarch64-linux-musl "$@"
