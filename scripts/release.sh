#!/bin/sh
# Build a signed Mac release on this machine: .dmg + updater bundle (.app.tar.gz + .sig) + latest.json.
#   sh scripts/release.sh            build only, files in out/
#   sh scripts/release.sh --publish  also create GitHub release v<version> (Mac only; CI builds all platforms)
# Normally you don't need this: every push to main releases Mac + Windows through GitHub Actions.
set -e
cd "$(dirname "$0")/.."
VERSION=$(node -p "require('./package.json').version")
REPO=${DBCLONE_RELEASES_REPO:-AImunich20/dbclone-releases}
if [ -z "$TAURI_SIGNING_PRIVATE_KEY" ]; then
  KEY=${TAURI_SIGNING_PRIVATE_KEY_PATH:-$HOME/.tauri/dbclone.key}
  [ -f "$KEY" ] || { echo "Signing key not found: $KEY"; exit 1; }
  export TAURI_SIGNING_PRIVATE_KEY="$(cat "$KEY")"
fi
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}"

case "$(uname -m)" in arm64) PLATFORM=darwin-aarch64 ;; *) PLATFORM=darwin-x86_64 ;; esac
npx tauri build --bundles app
rm -rf out dist
node scripts/collect.js "$PLATFORM"
echo "Release files in out/:"; ls -1 out

if [ "$1" = "--publish" ]; then
  mkdir -p dist && cp out/* dist/
  RELEASE_NOTES="${RELEASE_NOTES:-DBClone v$VERSION}" node scripts/publish.js "$REPO" "$VERSION"
fi
