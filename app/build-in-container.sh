#!/usr/bin/env bash
# Runs inside the build container (called by app/build). /src = app/ (read-only), /out = APK output, /key = keystore.
# Env: VERSION (versionCode), PROBE=1 (no HOME category), PANEL_URLS (space-separated origins, preferred first).
set -euo pipefail
VERSION=${VERSION:-1}
PANEL_URLS=${PANEL_URLS:-http://127.0.0.1:8780}
B=/tmp/b; rm -rf $B; mkdir -p $B/classes $B/gen/dev/hellpanel
MANIFEST=/src/AndroidManifest.xml
if [ "${PROBE:-0}" = 1 ]; then
  grep -v '<!--HOME-->' /src/AndroidManifest.xml > $B/AndroidManifest.xml; MANIFEST=$B/AndroidManifest.xml
fi
{ echo "package dev.hellpanel;"; echo "final class Config {"; printf '    static final String[] ORIGINS = {'
  sep=""; for u in $PANEL_URLS; do printf '%s"%s"' "$sep" "${u%/}"; sep=", "; done; echo "};"; echo "}"; } > $B/gen/dev/hellpanel/Config.java
aapt2 link -o $B/base.apk -I "$ANDROID_JAR" --manifest $MANIFEST \
  --min-sdk-version 21 --target-sdk-version 22 --version-code "$VERSION" --version-name "$VERSION"
javac -nowarn --release 8 -encoding UTF-8 -classpath "$ANDROID_JAR" -d $B/classes $(find /src/java $B/gen -name '*.java') 2>&1 \
  | grep -v "^warning: \[options\]\|^1 warning\|^Note:" || true
d8 --release --min-api 21 --lib "$ANDROID_JAR" --output $B $(find $B/classes -name '*.class')
cd $B && cp base.apk unsigned.apk
TZ=UTC touch -t 198001010000 classes.dex   # fixed timestamp inside the zip: same input, same APK
zip -X -q unsigned.apk classes.dex
zipalign -f -p 4 unsigned.apk aligned.apk
sha256sum aligned.apk | sed 's#aligned.apk#(unsigned)#'
apksigner sign --ks /key/hellpanel.jks --ks-pass file:/key/hellpanel.pass --out /out/hellpanel.apk aligned.apk
apksigner verify /out/hellpanel.apk && ls -l /out/hellpanel.apk
