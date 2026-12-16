#!/usr/bin/env bash
# Check the shipped bytes, not the staging tree. The tarball omits /usr.
set -euo pipefail

deb=${1:?expected deb}
archive=${2:?expected tarball}
root=cerastream-${3:?expected version}
triple=${4:?expected multiarch triple}
# shellcheck source=ci/cross/target-suite-lib.sh
source "$(dirname "$0")/../../ci/cross/target-suite-lib.sh"
rev=$(target_suite_declared GST_PLUGINS_RS_REV)
commit=$(target_suite_declared GST_PLUGINS_RS_COMMIT)
source_line="Source: https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs ${rev:?} ${commit:?}"

fail() { echo "NOTICE-CHECK failed: $1" >&2; exit 1; }
ok() { echo "NOTICE-CHECK ok: $1"; }

check_plugin() {
  local label=$1 listing=$2 notice=$3 pattern plugin
  # Read Files and Source from the same MPL paragraph, not the license text.
  pattern=$(awk -v source_line="$source_line" '
    BEGIN { RS=""; FS="\n" }
    /^Files: / {
      mpl = pinned = 0
      for (i = 2; i <= NF; i++) {
        if ($i == "License: MPL-2.0") mpl = 1
        if ($i == source_line) pinned = 1
      }
      if (mpl && pinned) print substr($1, 8)
    }' <<< "$notice")
  [[ -n $pattern ]] || fail "$label MPL-2.0 source"
  ok "$label gst-plugins-rs $rev $commit"
  local expected='lib/*/gstreamer-1.0/libgstfallbackswitch.so'
  if [[ $label == deb ]]; then expected="usr/$expected"; fi
  plugin=${expected/\*/$triple}
  grep -Fxq "$plugin" <<< "$listing" || fail "$label missing $plugin"
  [[ $pattern == "$expected" ]] || fail "$label MPL-2.0 Files: $pattern does not cover $plugin"
  ok "$label MPL-2.0 Files: $pattern covers $plugin"
}

copyright=usr/share/doc/cerastream/copyright
deb_paths=$(dpkg-deb -c "$deb" | awk '{sub(/^\.\//, "", $6); print $6}')
grep -Fxq "$copyright" <<< "$deb_paths" || fail "deb missing $copyright"
ok "deb $copyright"
license=$(dpkg-deb -f "$deb" License)
[[ $license == GPL-3.0-or-later ]] || fail "deb License: $license"
ok "deb License: $license"
deb_notice=$(dpkg-deb --fsys-tarfile "$deb" | tar -xOf - "./$copyright")
check_plugin deb "$deb_paths" "$deb_notice"

tar_paths=$(tar -tzf "$archive" | awk -v prefix="$root/" 'index($0, prefix) == 1 {print substr($0, length(prefix)+1)}')
for file in LICENSE NOTICE copyright; do
  grep -Fxq "$file" <<< "$tar_paths" || fail "tarball missing $file"
  ok "tarball $file"
done
tar_notice=$(tar -xOzf "$archive" "$root/copyright")
check_plugin tarball "$tar_paths" "$tar_notice"
