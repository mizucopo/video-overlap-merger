#!/usr/bin/env bash
set -euo pipefail

install_windows_ffmpeg() {
  local platform sha256 name workspace archive bin
  case "$NATIVE_PR_TARGET" in
    x86_64-pc-windows-msvc)
      platform=win64
      sha256=69f58130894c67902d03a475cc3faec8ed621118f803b32a954d430035762264
      ;;
    aarch64-pc-windows-msvc)
      platform=winarm64
      sha256=2c33782b84f6f6693a6a850a0905cfe570cc49016514c72c4c20b71ae52bfdd8
      ;;
    *) printf 'Unsupported native target: %s\n' "$NATIVE_PR_TARGET" >&2; return 1 ;;
  esac
  name="ffmpeg-n8.1.3-1018-g945159fc5b-$platform-gpl-8.1"
  workspace=$(mktemp -d "$(cygpath -u "${RUNNER_TEMP:?}")/video-overlap-ffmpeg.XXXXXX")
  archive="$workspace/$name.zip"
  bin="$workspace/bin"
  curl --fail --location --retry 3 --output "$archive" \
    "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/$name.zip"
  printf '%s  %s\n' "$sha256" "$archive" | sha256sum --check
  "$(cygpath -u "${SYSTEMROOT:?}")/System32/tar.exe" -xf "$(cygpath -w "$archive")" \
    -C "$(cygpath -w "$workspace")" --strip-components=1 '*/bin/ffmpeg.exe' '*/bin/ffprobe.exe'
  export PATH="$bin:$PATH"
  cygpath -w "$bin" >> "${GITHUB_PATH:?}"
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
