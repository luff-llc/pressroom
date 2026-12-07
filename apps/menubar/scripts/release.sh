#!/bin/sh
# Make a notarized release of Pressroom for macOS (Apple silicon): the menu bar app with the
# daemon, press and devdisk inside, signed as LUFF LLC, notarized and stapled.
# Usage: scripts/release.sh VERSION    (VERSION must equal Cargo.toml's)
# Needs: LUFF LLC's Developer ID in the keychain, and `asc` signed in with an App Store
# Connect API key of the LUFF LLC team (asc auth status). Start it through pressroom:
#   pressroom run --threads 4 --memory-gb 6 -- apps/menubar/scripts/release.sh 0.1.0
# Run it from a clean checkout of origin/main. It takes the floor hold `pressroom:release` itself
# (a pressroom lane is not a lock), writes dist/<VERSION>/Pressroom-<VERSION>-macOS-arm64.zip,
# prints its SHA-256, then tags and publishes the GitHub release, refusing if main moved or the
# tag appeared meanwhile (release-guard.sh). RELEASE_NOTES=FILE gives the notes. The tap's
# formula is bumped after it.
set -eu
version=$1
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
cargo_version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
[ "$cargo_version" = "$version" ] || { echo "release.sh: Cargo.toml says $cargo_version, not $version" >&2; exit 64; }
[ "$(uname -m)" = "arm64" ] || { echo "release.sh: build on Apple silicon" >&2; exit 64; }
. "$here/scripts/release-guard.sh"
release_start "$root" "$version"
out="$root/dist/$version"
rm -rf "$out" && mkdir -p "$out"

(cd "$root" && CARGO_TARGET_DIR="$root/target" cargo build --release --locked)
devdisk_version=$(sed -n 's/.*static let version = "\(.*\)"/\1/p' "$root/apps/devdisk/Sources/DevDiskCore/DevDiskCommandLine.swift")
(cd "$root/apps/devdisk" && swift build -c release --jobs "${PRESSROOM_THREADS:-4}" --product devdisk)
devdisk_bin=$(cd "$root/apps/devdisk" && swift build -c release --show-bin-path)/devdisk
"$devdisk_bin" version | grep -qx "$devdisk_version" || { echo "release.sh: devdisk build does not say $devdisk_version" >&2; exit 1; }
PRESSROOM_DAEMON="$root/target/release/pressroom" PRESSROOM_PRESS="$root/target/release/press" \
    PRESSROOM_DEVDISK="$devdisk_bin" "$here/scripts/bundle.sh" "$out" >/dev/null
for tool in pressroom press devdisk; do
    [ -x "$out/Pressroom.app/Contents/MacOS/$tool" ] || { echo "release.sh: $tool missing from the app" >&2; exit 1; }
done
app="$out/Pressroom.app"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$app/Contents/Info.plist"
"$here/scripts/sign.sh" "$app"
codesign -dv "$app" 2>&1 | grep -q "TeamIdentifier=J53CA7SFMK" || { echo "release.sh: not signed as LUFF LLC" >&2; exit 1; }

zip="$out/Pressroom-$version-macOS-arm64.zip"
ditto -c -k --keepParent "$app" "$out/submit.zip"
result=$(asc notarization submit --file "$out/submit.zip" --wait --timeout 1h --output json)
echo "$result" > "$out/notarization.json"
echo "$result" | grep -q '"Accepted"' || { echo "release.sh: notarization was not accepted: $result" >&2; exit 1; }
rm "$out/submit.zip"
xcrun stapler staple "$app"
xcrun stapler validate "$app"
spctl --assess --type execute --verbose "$app"
# No extended attributes or resource forks in the zip: plain `unzip` (Homebrew's) would write
# them out as `._` files inside the app and break its seal.
ditto -c -k --norsrc --noextattr --keepParent "$app" "$zip"
! unzip -Z1 "$zip" | grep -q -e '__MACOSX/' -e '/\._' || { echo "release.sh: zip carries ._ entries" >&2; exit 1; }
(cd "$out" && shasum -a 256 "$(basename "$zip")") | tee "$zip.sha256"
release_publish "$version" "$zip" "$zip.sha256"
