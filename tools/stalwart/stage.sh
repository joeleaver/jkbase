#!/usr/bin/env bash
# Lay out what the mail layer has in /opt/stalwart: the program, the spam rules and our settings.
#
#   tools/stalwart/stage.sh <build-dir> <stage-dir>     (<build-dir> as build.sh leaves it)
#
# `build.json` names all that went in. The agent applies the settings again when it differs.
set -euo pipefail
cd "$(dirname "$0")/../.."
[ $# = 2 ] || { sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
BUILD="$1" STAGE="$2"

# Upstream's rules, without those that look something up on the network (spam-rules.py).
RULES_VERSION=v3.0.8
RULES_SHA=32d1f4da4851ad312fd47c803a0735094d664aa6ab240eca3e748d182f8f1735
RULES_URL="https://github.com/stalwartlabs/spam-filter/releases/download/$RULES_VERSION/spam-filter-rules.json.gz"

for f in stalwart build.json; do
    [ -f "$BUILD/$f" ] || { echo "stage: no $BUILD/$f: run tools/stalwart/build.sh" >&2; exit 1; }
done
tools/stalwart/check-program.sh "$BUILD/stalwart"
got="$(sha256sum "$BUILD/stalwart" | cut -d' ' -f1)"
want="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["program_sha256"])' "$BUILD/build.json")"
[ "$got" = "$want" ] || { echo "stage: build.json is about another program" >&2; exit 1; }

RULES="${STALWART_SPAM_RULES:-$BUILD/spam-filter-rules-$RULES_VERSION.json.gz}"
[ -f "$RULES" ] || curl -fsSL --retry 3 -o "$RULES" "$RULES_URL"
echo "$RULES_SHA  $RULES" | sha256sum -c --quiet || { echo "stage: $RULES isn't $RULES_VERSION" >&2; exit 1; }

rm -rf "$STAGE"
install -Dm0755 "$BUILD/stalwart" "$STAGE/bin/stalwart"
install -Dm0644 images/stalwart/config.json "$STAGE/etc/config.json"
install -Dm0644 images/stalwart/settings.json "$STAGE/settings.json"
tools/stalwart/spam-rules.py "$RULES" "$STAGE/etc/spam-rules.json.gz"
python3 - "$BUILD/build.json" "$RULES_VERSION" "$STAGE/etc/spam-rules.json.gz" "$STAGE/build.json" <<'PY'
import hashlib, json, sys
build, version, rules, out = sys.argv[1:]
d = json.load(open(build))
d["spam_rules"] = {"version": version, "sha256": hashlib.sha256(open(rules, "rb").read()).hexdigest()}
with open(out, "w") as f:
    json.dump(d, f, indent=2)
    f.write("\n")
PY
chmod 0644 "$STAGE/etc/spam-rules.json.gz" "$STAGE/build.json"
