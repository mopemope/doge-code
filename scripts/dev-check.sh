#!/usr/bin/env bash
# Keep real provider CLIs out of the workspace test harness.
set -euo pipefail
case "${1:-}" in
  rust|guidance|tui-deps|msrv) ;;
  *) echo "expected rust, guidance, tui-deps or msrv" >&2; exit 2 ;;
esac
export PATH="$HOME/.rustup/toolchains/1.99.0-$(uname -m)-$(case "$(uname -s)" in Darwin) echo apple-darwin;; Linux) echo unknown-linux-gnu;; *) exit 1;; esac)/bin:/usr/bin:/bin"
if [[ "$1" == msrv ]]; then
  export PATH="$PATH:$HOME/.cargo/bin"
fi
if [[ "$1" == rust ]] && { command -v claude || command -v codex; }; then
  echo "exclude real providers from test PATH" >&2
  exit 1
fi
exec bash scripts/verify.sh "$1"
