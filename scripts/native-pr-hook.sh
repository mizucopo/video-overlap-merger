#!/usr/bin/env bash
set -euo pipefail

install_windows_ffmpeg() {
  local native_bin bin
  native_bin=$(python -I .github/scripts/install-native-ffmpeg.py \
    --build n8.1.3-1018-g945159fc5b-gpl-8.1 \
    --encoders libx264 aac)
  bin=$(cygpath -u "$native_bin")
  export PATH="$bin:$PATH"
}

case "${1:-}" in
  before)
    if [[ ${ARTIFACT_PLATFORM:-} == linux-x86_64 ]]; then
      sudo apt-get install -y --no-install-recommends gstreamer1.0-plugins-good gstreamer1.0-libav
    fi
    if [[ ${NATIVE_PR_TARGET:?} == *-pc-windows-msvc ]]; then
      install_windows_ffmpeg
    elif ! command -v ffmpeg >/dev/null || ! command -v ffprobe >/dev/null; then
      case "${NATIVE_PR_TARGET:?}" in
        x86_64-unknown-linux-gnu) sudo apt-get install -y ffmpeg ;;
        aarch64-apple-darwin) HOMEBREW_NO_AUTO_UPDATE=1 brew install ffmpeg ;;
        *) printf 'Unsupported native target: %s\n' "$NATIVE_PR_TARGET" >&2; exit 1 ;;
      esac
    fi
    ffmpeg -version
    ffprobe -version
    encoders=$(ffmpeg -hide_banner -encoders)
    for encoder in libx264 aac; do
      if ! grep -Eq "[[:space:]]${encoder}[[:space:]]" <<< "$encoders"; then
        echo "FFmpeg encoder missing: $encoder" >&2
        exit 1
      fi
    done
    ;;
  after) ;;
  *) printf 'Usage: %s before|after\n' "$0" >&2; exit 2 ;;
esac
