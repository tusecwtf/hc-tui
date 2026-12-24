#!/bin/sh
set -eu
ZIG_BIN="${ZIG:-$HOME/.local/share/hc-tui-zig-0.16.0/zig}"
exec "$ZIG_BIN" ar "$@"
