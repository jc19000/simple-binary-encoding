#!/usr/bin/env sh
# Regenerates golden/fixtures/ from golden/inputs/ with sbe-tool's OtfMessageDecoder.
# Usage: rust-otf/golden/generate.sh [path to the sbe-all jar]
# The jar defaults to the one built from this repository by `./gradlew :sbe-all:shadowJar`.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
jar=${1:-$(ls "$root"/sbe-all/build/libs/sbe-all-*.jar | head -n 1)}
mkdir -p "$here/fixtures"
for input in "$here"/inputs/*.txt; do
    name=$(basename "$input" .txt)
    java --add-exports java.base/jdk.internal.misc=ALL-UNNAMED -cp "$jar" \
        "$here/GoldenGen.java" "$root" "$input" "$here/fixtures/$name.json"
done
