#!/bin/bash
# Build Spotifast.app from a GUI binary, on a macOS machine.
#
#   packaging/macos/bundle.sh <binary> <output.app> <version>
#
# CODESIGN_IDENTITY overrides the local profile configured with signing.py.
# Without either, use ad-hoc signing. CI ignores the local profile.
# See PACKAGING.md for stable local identities and their update limitations.
#
# The .icns is generated here from the committed 1024px PNG, because iconutil
# only exists on macOS. The Info.plist template lives next to this script.
set -euo pipefail

binary="$1"
destination="$2"
version="$3"
here="$(cd "$(dirname "$0")" && pwd)"

# Resolve the profile before touching the output. Build and sign a private
# sibling, so a failed copy, icon conversion or signature keeps the old app.
signing="$(python3 "$here/signing.py" resolve)"
parent="$(dirname "$destination")"
mkdir -p "$parent"
work="$(mktemp -d "$parent/.spotifast-bundle.XXXXXX")"
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
app="$work/Spotifast.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

executable=Spotifast
identifier=rocks.spotifast.Spotifast
cp "$binary" "$app/Contents/MacOS/$executable"
chmod 755 "$app/Contents/MacOS/$executable"
# The build number has to be numbers: a release candidate's -rc1 comes off.
build="${version%%-*}"
sed -e "s/__VERSION__/$version/g" -e "s/__BUILD__/$build/g" \
    -e "s/__EXECUTABLE__/$executable/g" -e "s/__IDENTIFIER__/$identifier/g" "$here/Info.plist" \
    > "$app/Contents/Info.plist"
# Starting in the tray at login: a login item cannot pass --start-hidden, so
# SMAppService registers this agent from the bundle instead (#122).
mkdir -p "$app/Contents/Library/LaunchAgents"
cp "$here/autostart.plist" "$app/Contents/Library/LaunchAgents/$identifier.autostart.plist"

iconset="$work/spotifast.iconset"
mkdir -p "$iconset"
# iconutil reads only these base sizes, each with an optional @2x. It ignores
# an icon_64x64 without saying so, so generating one is two wasted sips calls.
for size in 16 32 128 256 512; do
    sips -z $size $size "$here/icon-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double "$here/icon-1024.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/spotifast.icns"

python3 "$here/signing.py" sign "$app" --selection "$signing"
python3 "$here/signing.py" publish "$app" "$destination"

echo "$destination"
