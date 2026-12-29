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
javac -encoding UTF-8 --release 11 -cp "$BUILD/classes" -d "$OUT/test" droidlink-android/test/link/*.java \
  droidlink-android/test/android/hardware/display/*.java
java -cp "$BUILD/classes:$OUT/test" link.Check
java -cp "$BUILD/classes:$OUT/test" link.ScreenProbe
java -cp "$BUILD/classes:$OUT/test" link.VideoProbe
java -cp "$BUILD/classes:$OUT/test" link.CommandProbe
java -cp "$BUILD/classes:$OUT/test" link.ControlsProbe
java -cp "$BUILD/classes:$OUT/test" link.ClipboardProbe
java -cp "$BUILD/classes:$OUT/test" link.LeaseProbe
java -cp "$BUILD/classes:$OUT/test" link.AudioProbe
java -cp "$BUILD/classes:$OUT/test" link.ProfileProbe
jar --create --date=2024-01-01T00:00:00Z --file "$BUILD/classes.jar" -C "$BUILD/classes" .
"$TOOLS/d8" --min-api 29 --lib "$PLATFORM" --output "$BUILD/dex" "$BUILD/classes.jar"
"$TOOLS/dexdump" -d "$BUILD/dex/classes.dex" > "$BUILD/inspect.txt"
if grep -Eq 'Ljava/nio/ByteBuffer;\.(position|limit):\(I\)Ljava/nio/ByteBuffer;' "$BUILD/inspect.txt"; then
  echo 'JDK-only ByteBuffer descriptors found in agent DEX' >&2
  exit 1
fi
grep -q 'Ljava/nio/Buffer;.position:(I)Ljava/nio/Buffer;' "$BUILD/inspect.txt"
grep -q 'Ljava/nio/Buffer;.limit:(I)Ljava/nio/Buffer;' "$BUILD/inspect.txt"
echo 'DEX Buffer position and limit descriptors PASS'
grep -Fq 'Landroid/media/MediaCodec;.getOutputFormat:()Landroid/media/MediaFormat;' "$BUILD/inspect.txt"
grep -Fq 'Landroid/media/MediaFormat;.getByteBuffer:(Ljava/lang/String;)Ljava/nio/ByteBuffer;' "$BUILD/inspect.txt"
grep -Fq 'Llink/VideoOutput;.format:(J[Ljava/nio/ByteBuffer;)V' "$BUILD/inspect.txt"
for key in csd-0 csd-1 csd-2; do
  grep -Fq "\"$key\"" "$BUILD/inspect.txt"
done
echo 'DEX MediaCodec output format and CSD forwarding PASS'
grep -q 'Llink/Agent;' "$BUILD/inspect.txt"
grep -Fq 'Llink/DisplayLab;' "$BUILD/inspect.txt"
grep -Fq 'Landroid/hardware/display/VirtualDisplay;.setRotation:(I)V' "$BUILD/inspect.txt"
grep -Fq 'Landroid/media/MediaCodec;.getCodecInfo:()Landroid/media/MediaCodecInfo;' "$BUILD/inspect.txt"
if grep -Fq 'Landroid/hardware/display/DisplayManagerGlobal;' "$BUILD/inspect.txt"; then
  echo 'JVM display stub leaked into DEX' >&2
  exit 1
fi
echo 'DEX display lab rotation, hardware introspection and stub isolation PASS'
jar --create --date=2024-01-01T00:00:00Z --file "$OUT/droidlink-agent.jar" -C "$BUILD/dex" classes.dex
cp "$BUILD/dex/classes.dex" "$OUT/classes.dex"
cp "$BUILD/classes.jar" "$OUT/classes.jar"
sha256sum "$OUT/droidlink-agent.jar" "$OUT/classes.dex"
