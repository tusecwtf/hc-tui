#!/usr/bin/env bash
set -euo pipefail

export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [[ -z "${ZIG:-}" && -x "${HOME}/.local/share/hc-tui-zig-0.16.0/zig" ]]; then
  export ZIG="${HOME}/.local/share/hc-tui-zig-0.16.0/zig"
  export PATH="$(dirname "${ZIG}"):${PATH}"
fi

CORE_BIN="${HC_TUI_TEST_CORE:-$(command -v hc || true)}"
if [[ -z "${CORE_BIN}" || ! -x "${CORE_BIN}" ]]; then
  echo "error: hc binary not found; set HC_TUI_TEST_CORE=/path/to/hc or add hc to PATH" >&2
  exit 1
fi

export HC_TUI_TEST_CORE="${CORE_BIN}"
cd "${REPO_ROOT}"

echo "=== Running isolated real_core_smoke against ${HC_TUI_TEST_CORE} ==="
cargo test -p hc-tui --test real_core_smoke -- --ignored --test-threads=1 --nocapture

echo "=== Running isolated three_client_stress against ${HC_TUI_TEST_CORE} ==="
cargo test -p hc-tui --test three_client_stress -- --ignored --test-threads=1 --nocapture

echo "=== All three-client and real-core verification checks passed ==="
