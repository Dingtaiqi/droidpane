#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
SDK=${ANDROID_SDK_ROOT:-/opt/android-sdk}
PLATFORM="$SDK/platforms/android-36/android.jar"
TOOLS="$SDK/build-tools/36.0.0"
OUT=target/android
export JAVA_TOOL_OPTIONS="-Xmx384m -XX:ActiveProcessorCount=2"
mkdir -p "$OUT"
BUILD=$(mktemp -d "$OUT/stage.XXXXXXXX")
trap 'rm -rf -- "$BUILD"' EXIT
mkdir "$BUILD/classes" "$BUILD/dex"
javac -encoding UTF-8 --release 11 -cp "$PLATFORM" -d "$BUILD/classes" droidlink-android/src/link/*.java
javac -encoding UTF-8 --release 11 -cp "$BUILD/classes" -d "$OUT/test" droidlink-android/test/link/*.java
java -cp "$BUILD/classes:$OUT/test" link.Check
jar --create --file "$BUILD/classes.jar" -C "$BUILD/classes" .
"$TOOLS/d8" --min-api 29 --lib "$PLATFORM" --output "$BUILD/dex" "$BUILD/classes.jar"
"$TOOLS/dexdump" "$BUILD/dex/classes.dex" > "$BUILD/inspect.txt"
grep -q 'Llink/Agent;' "$BUILD/inspect.txt"
jar --create --date=2024-01-01T00:00:00Z --file "$OUT/droidlink-agent.jar" -C "$BUILD/dex" classes.dex
cp "$BUILD/dex/classes.dex" "$OUT/classes.dex"
cp "$BUILD/classes.jar" "$OUT/classes.jar"
sha256sum "$OUT/droidlink-agent.jar" "$OUT/classes.dex"
