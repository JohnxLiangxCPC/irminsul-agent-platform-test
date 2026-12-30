#!/bin/sh
# The official postgres image sources this script once per new volume.
set -eu
[ "$BOUNDARY" = fixture ] || exit 1
export APP_PASSWORD="$(cat /run/secrets/app.db)"
export PORTAL_PASSWORD="$(cat /run/secrets/portal.db)"
export PUBLISHER_PASSWORD="$(cat /run/secrets/publisher.db)"
export RUNTIME_PASSWORD="$(cat /run/secrets/runtime.db)"
export MIGRATOR_PASSWORD="$(cat /run/secrets/migrator.db)"
psql -X -q -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" <<'SQL'
\getenv app APP_PASSWORD
\getenv portal PORTAL_PASSWORD
\getenv publisher PUBLISHER_PASSWORD
\getenv runtime RUNTIME_PASSWORD
\getenv migrator MIGRATOR_PASSWORD
CREATE ROLE irminsul_app LOGIN PASSWORD :'app';
CREATE ROLE irminsul_portal LOGIN PASSWORD :'portal';
CREATE ROLE irminsul_publisher LOGIN IN ROLE irminsul_app PASSWORD :'publisher';
CREATE ROLE irminsul_runtime LOGIN IN ROLE irminsul_app PASSWORD :'runtime';
CREATE ROLE irminsul_migrator LOGIN PASSWORD :'migrator';
GRANT CREATE ON DATABASE irminsul TO irminsul_migrator;
GRANT CREATE ON SCHEMA public TO irminsul_migrator;
CREATE TABLE public.installation (boundary text PRIMARY KEY, ready boolean NOT NULL);
INSERT INTO public.installation VALUES ('fixture', false);
GRANT SELECT ON public.installation TO irminsul_app, irminsul_portal, irminsul_migrator;
GRANT UPDATE (ready) ON public.installation TO irminsul_migrator;
SQL
unset APP_PASSWORD PORTAL_PASSWORD PUBLISHER_PASSWORD RUNTIME_PASSWORD MIGRATOR_PASSWORD
