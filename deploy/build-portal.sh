#!/usr/bin/env bash
# Package independently built Linux artifacts. No source tree or secrets in either context.
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:?supply a unique release tag}
[[ "$version" =~ ^[a-z0-9][a-z0-9._-]{0,127}$ && "$version" != latest ]] || exit 2
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/web" "$stage/server"
cp deploy/portal.conf portal/dist/{app.css,app.js,licenses.txt} "$stage/web/"
sed "s|<head>|<head><meta name=\"release\" content=\"$version\">|" portal/dist/index.html > "$stage/web/index.html"
chmod 0444 "$stage/web/"*
strip -o "$stage/server/api" "${API_BINARY:-target/debug/api}"
docker build -f deploy/Dockerfile.portal --build-arg "VERSION=$version" \
    -t "irminsul/portal:$version" "$stage/web"
docker build -f deploy/Dockerfile --target api --build-arg "VERSION=$version" \
    -t "irminsul/api:$version" "$stage/server"
