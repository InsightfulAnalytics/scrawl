#!/usr/bin/env bash
# Builds Scrawl and installs it for this user, without an AppImage: for a distribution that
# ships GStreamer and its plugins itself (Arch, Omarchy). Then restarts the tray app.
#
#   ./scripts/linux/install-local.sh            # cargo build --release, then install
#   ./scripts/linux/install-local.sh --no-build # install what target/release holds
#   ./scripts/linux/install-local.sh --force    # restart the app even while it's recording
#
# Puts the binary and transcribe.cpp's libraries (found beside it through $ORIGIN) in
# ~/.local/lib/scrawl, links ~/.local/bin/scrawl to it, and adds the app launcher entry and icon.
# Arch packages: base-devel cmake ninja clang gst-plugins-{base,good,bad,ugly} gst-plugin-pipewire
# gst-libav x264 wl-clipboard vulkan-icd-loader.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
lib="$HOME/.local/lib/scrawl"
bin="$HOME/.local/bin"
apps="$HOME/.local/share/applications"
icons="$HOME/.local/share/icons/hicolor/256x256/apps"

build=1
force=0
for arg in "$@"; do
  case "$arg" in
    --no-build) build=0 ;;
    --force) force=1 ;;
    *) echo "Unknown option: $arg (expected --no-build or --force)" >&2; exit 2 ;;
  esac
done

# The tray app's processes (`scrawl app`, perhaps `app --record`), not every process called
# scrawl: a `scrawl` command someone is running (`scrawl zoom`, `scrawl send`) is left alone.
app_pids() {
  local pid
  for pid in $(pgrep -x scrawl 2>/dev/null); do
    tr '\0' '\n' 2>/dev/null < "/proc/$pid/cmdline" | sed -n 2p | grep -qx app && echo "$pid"
  done
  return 0
}

# Where captures go: SCRAWL_CAPTURES_DIR, else "capturesDir" in config.json (a leading ~ is
# home), else the built-in folder, as `handoff::default_captures_dir` decides.
captures_dir() {
  local config="${XDG_CONFIG_HOME:-$HOME/.config}/scrawl/config.json" dir=""
  if [[ -n "${SCRAWL_CAPTURES_DIR:-}" ]]; then
    dir="$SCRAWL_CAPTURES_DIR"
  elif [[ -f "$config" ]] && command -v jq >/dev/null; then
    dir="$(jq -r '.capturesDir // empty | strings' "$config" 2>/dev/null || true)"
    [[ "$dir" == "~" || "$dir" == "~/"* ]] && dir="$HOME${dir:1}"
  fi
  [[ "$dir" == /* && -d "$dir" ]] || dir="${XDG_DATA_HOME:-$HOME/.local/share}/scrawl/captures"
  echo "$dir"
}

# Whether the app looks to be recording: the newest bundle has no scrawl.json yet (it's written
# when a capture is finished) and something in it changed in the last few minutes. The app
# has no SIGTERM handler, so restarting it now would leave that capture unfinished.
capture_under_way() {
  [[ -n "$(app_pids)" ]] || return 1
  local dir newest
  dir="$(captures_dir)"
  [[ -d "$dir" ]] || return 1
  newest="$(ls -1td "$dir"/*.scrawl 2>/dev/null | head -n 1 || true)"
  [[ -n "$newest" && ! -f "$newest/scrawl.json" ]] || return 1
  [[ -n "$(find "$newest" -mmin -5 -print -quit 2>/dev/null)" ]]
}

refuse_while_recording() {
  if (( ! force )) && capture_under_way; then
    echo "Scrawl looks to be recording ($(ls -1td "$(captures_dir)"/*.scrawl | head -n 1))." >&2
    echo "Finish the capture first, or pass --force to restart it anyway. $1" >&2
    exit 1
  fi
}

refuse_while_recording "Nothing was installed."

if (( build )); then
  (cd "$root" && cargo build --release)
fi
release="$root/target/release"
[[ -x "$release/scrawl" ]] || { echo "No $release/scrawl; build it first" >&2; exit 1; }

# Whether a library calls CBLAS (transcribe.cpp's cblas_sgemm) that none of the libraries it
# names provides. Arch's netlib `blas` has no CBLAS: libtranscribe names only libblas.so.3, and
# the app died without a word at the transcribe step of every capture. libcblas.so.3 fills it.
needs_cblas() {
  [[ "$(basename "$1")" == .libtranscribe.so* ]] || return 1
  nm -D --undefined-only "$1" 2>/dev/null | grep ' cblas_sgemm$' >/dev/null || return 1
  local dep
  while read -r dep; do
    [[ -f "$dep" ]] && nm -D --defined-only "$dep" 2>/dev/null | grep ' cblas_sgemm$' >/dev/null && return 1
  done < <(ldd "$1" 2>/dev/null | awk '$2 == "=>" && $3 ~ /^\// { print $3 }')
  if ! ldconfig -p | grep 'libcblas\.so\.3 ' >/dev/null; then
    echo "warning: $(basename "$1") needs CBLAS; install cblas (pacman -S cblas)" >&2
    return 1
  fi
  command -v patchelf >/dev/null || { echo "warning: install patchelf to link $(basename "$1") to libcblas" >&2; return 1; }
}

mkdir -p "$lib" "$bin" "$apps" "$icons"
# Copy then rename: the running app holds the old files open, and a rename leaves them be.
for file in "$release/scrawl" "$release"/*.so*; do
  [[ -f "$file" ]] || continue
  name="$(basename "$file")"
  cp -f "$file" "$lib/.$name.new"
  needs_cblas "$lib/.$name.new" && patchelf --add-needed libcblas.so.3 "$lib/.$name.new"
  mv -f "$lib/.$name.new" "$lib/$name"
done
ln -sfn "$lib/scrawl" "$bin/scrawl"

install -m 644 "$root/packaging/linux/dev.kitlangton.scrawl.png" "$icons/dev.kitlangton.scrawl.png"
sed "s|^Exec=.*|Exec=$lib/scrawl app|" "$root/packaging/linux/dev.kitlangton.scrawl.desktop" \
  > "$apps/dev.kitlangton.scrawl.desktop"
update-desktop-database "$apps" >/dev/null 2>&1 || true

# Restart the tray app from the new binary, outside this shell's process group. A capture may
# have started during the build: the files are in place, so only the restart is held back.
refuse_while_recording "It is installed; restart Scrawl when the capture is done."
pids="$(app_pids)"
if [[ -n "$pids" ]]; then
  # shellcheck disable=SC2086
  kill $pids 2>/dev/null || true
  # The new copy waits for the old one's instance lock, so make sure it's gone.
  for _ in $(seq 50); do
    alive=0
    for pid in $pids; do kill -0 "$pid" 2>/dev/null && alive=1; done
    (( alive )) || break
    sleep 0.1
  done
  # shellcheck disable=SC2086
  (( alive )) && kill -9 $pids 2>/dev/null || true
fi
if command -v uwsm-app >/dev/null 2>&1; then
  setsid uwsm-app -- "$lib/scrawl" app >/dev/null 2>&1 < /dev/null &
else
  setsid "$lib/scrawl" app >/dev/null 2>&1 < /dev/null &
fi
echo "Installed $lib/scrawl (on PATH as $bin/scrawl) and started it"
