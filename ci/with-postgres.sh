#!/usr/bin/env bash
# Run a test command against a disposable PostgreSQL cluster, never an existing database.
set -euo pipefail
if (( $# == 0 )); then
    echo "usage: $0 <test command> [args...]" >&2
    exit 2
fi

image=postgres:17-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325
POSTGRES_PASSWORD=$(openssl rand -hex 24)
IRMINSUL_TEST_PASSWORD=$(openssl rand -hex 24)
export IRMINSUL_SCHEDULER_PASSWORD IRMINSUL_WEBHOOK_PASSWORD
IRMINSUL_SCHEDULER_PASSWORD=$(openssl rand -hex 24)
IRMINSUL_WEBHOOK_PASSWORD=$(openssl rand -hex 24)
export IRMINSUL_WORKFLOW_PASSWORD
IRMINSUL_WORKFLOW_PASSWORD=$(openssl rand -hex 24)
export IRMINSUL_PORTAL_PASSWORD
IRMINSUL_PORTAL_PASSWORD=$(openssl rand -hex 24)
export POSTGRES_PASSWORD IRMINSUL_TEST_PASSWORD
options=()
if [[ ${IRMINSUL_TEST_TRACK_COMMITS:-0} == 1 ]]; then
    options=(-c track_commit_timestamp=on)
fi
container=$(docker run --rm --detach --env POSTGRES_PASSWORD \
    --tmpfs /var/lib/postgresql/data --publish 127.0.0.1::5432 "$image" "${options[@]}")
trap 'docker stop --time 5 "$container" >/dev/null' EXIT
port=$(docker port "$container" 5432/tcp)
# Probe TCP so the temporary Unix-only postmaster used by initdb cannot pass.
for _ in {1..60}; do
    if docker exec "$container" pg_isready -q -h 127.0.0.1 -U postgres; then
        break
    fi
    sleep 1
done
docker exec "$container" pg_isready -q -h 127.0.0.1 -U postgres || { echo "test database startup timed out" >&2; exit 1; }
docker exec -i --env IRMINSUL_SCHEDULER_PASSWORD --env IRMINSUL_WEBHOOK_PASSWORD --env IRMINSUL_WORKFLOW_PASSWORD --env IRMINSUL_TEST_PASSWORD --env IRMINSUL_PORTAL_PASSWORD "$container" \
    psql -X -U postgres -v ON_ERROR_STOP=1 <<'SQL'
\getenv app_password IRMINSUL_TEST_PASSWORD
CREATE ROLE irminsul_app LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOBYPASSRLS PASSWORD :'app_password';
\getenv portal_password IRMINSUL_PORTAL_PASSWORD
CREATE ROLE irminsul_portal LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOBYPASSRLS PASSWORD :'portal_password';
\getenv workflow_password IRMINSUL_WORKFLOW_PASSWORD
CREATE ROLE irminsul_workflow LOGIN IN ROLE irminsul_app PASSWORD :'workflow_password';
\getenv scheduler_password IRMINSUL_SCHEDULER_PASSWORD
\getenv webhook_password IRMINSUL_WEBHOOK_PASSWORD
CREATE ROLE irminsul_scheduler LOGIN IN ROLE irminsul_app PASSWORD :'scheduler_password';
CREATE ROLE irminsul_webhook LOGIN IN ROLE irminsul_app PASSWORD :'webhook_password';
SHOW server_version;
SQL
export DATABASE_URL="postgres://postgres:${POSTGRES_PASSWORD}@${port}/postgres"
unset POSTGRES_PASSWORD
# Permit the opt-in restore drill to run the server's matching dump tools.
export IRMINSUL_TEST_PG_CONTAINER="$container"
"$@"
