#!/usr/bin/env bash
# Package only allowlisted outputs. Each target has a separate Docker context.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=${1:-development}
case "$mode" in
  development) bins="api publisher agent-runtime mock-gateway"; sites="studio portal" ;;
  full) bins="api publisher agent-runtime"; sites="studio portal" ;;
  portal) bins=api; sites=portal ;;
  studio) bins="api publisher"; sites=studio ;;
  runtime) bins=agent-runtime; sites="" ;;
  workflow) bins=workflow-runtime; sites="" ;;
  scheduler) bins=scheduler; sites="" ;;
  *) exit 2 ;;
esac
for bin in $bins; do
    # Keep publisher-only Cargo features out of the other services.
    cargo build --locked -p "$bin" --bin "$bin"
    dst="target/deploy/$bin"
    mkdir -p "$dst"
    strip -o "$dst/$bin" "target/debug/$bin"
    cp deploy/Dockerfile "$dst/"
    printf '*\n!%s\n' "$bin" > "$dst/.dockerignore"
done
for site in $sites; do
    src=portal
    if [[ $site = studio ]]; then src=dashboard; fi
    dst="target/deploy/$site"
    mkdir -p "$dst"
    cp "deploy/Dockerfile.$site" "$dst/Dockerfile"
    printf '*\n!index.html\n!app.js\n!app.css\n!licenses.txt\n!%s.conf\n' "$site" > "$dst/.dockerignore"
    install -m 0444 "$src/dist/"{index.html,app.js,app.css,licenses.txt} "$dst/"
    if [[ $site = portal ]]; then
        sed 's/server_name portal.test/server_name portal.localhost/; s/!= portal.test/!= portal.localhost:8321/' deploy/portal.conf > "$dst/portal.conf"
    else
        cp deploy/studio.conf "$dst/"
    fi
done
if [[ $mode = development ]]; then
    dst=target/deploy/test-idp
    mkdir -p "$dst"
    printf '*\n!idp.mjs\n!test-idp.mjs\n' > "$dst/.dockerignore"
    cp deploy/Dockerfile.idp "$dst/Dockerfile"
    cp deploy/test-idp.mjs tests/e2e/oidc/idp.mjs "$dst/"
fi
