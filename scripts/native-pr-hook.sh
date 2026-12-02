#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
  before)
    if ! command -v ffmpeg >/dev/null || ! command -v ffprobe >/dev/null; then
      case "${NATIVE_PR_TARGET:?}" in
        x86_64-unknown-linux-gnu) sudo apt-get install -y ffmpeg ;;
        aarch64-apple-darwin) HOMEBREW_NO_AUTO_UPDATE=1 brew install ffmpeg ;;
        *) printf 'Unsupported native target: %s\n' "$NATIVE_PR_TARGET" >&2; exit 1 ;;
      esac
    fi
    ffmpeg -version
    ffprobe -version
    ;;
  after) ;;
  *) printf 'Usage: %s before|after\n' "$0" >&2; exit 2 ;;
esac
