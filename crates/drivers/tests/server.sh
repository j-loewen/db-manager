#!/usr/bin/env bash
# Starts a database server in a container for the tests, waits until it takes
# logins and prints the variable that the tests need:
#
#   crates/drivers/tests/server.sh postgres:18
#   DB_MANAGER_TEST_POSTGRES=127.0.0.1:5432|postgres|...
#
# Works with Docker and Podman. The servers are for tests only: their
# passwords are written here, and they listen on this computer only.
set -euo pipefail

image=${1:?which image, for example postgres:18}
password='Dbm-Test-1'
name="dbm-test-$(tr -c 'a-z0-9\n' '-' <<<"${image##*/}")"
engine=$(command -v docker || command -v podman) || { echo 'Docker or Podman is needed.' >&2; exit 1; }

start() { # port, then the arguments of "run"
    local port=$1
    shift
    "$engine" rm -f "$name" >/dev/null 2>&1 || true
    "$engine" run -d --name "$name" -p "127.0.0.1:$port:$port" "$@" >/dev/null
}

# Until this works in the container. Over TCP, because some images first start
# a server without it to set themselves up.
wait_for() {
    for _ in $(seq 150); do
        if "$engine" exec "$name" "$@" >/dev/null 2>&1; then return; fi
        if [ "$("$engine" inspect -f '{{.State.Running}}' "$name")" != true ]; then break; fi
        sleep 2
    done
    "$engine" logs --tail 60 "$name" >&2
    echo "$image did not start." >&2
    exit 1
}

case "$image" in
*postgres:*)
    # With the certificate that the image has, so that TLS is tested too.
    start 5432 -e POSTGRES_PASSWORD="$password" "$image" -c ssl=on \
        -c ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem -c ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key
    wait_for env PGPASSWORD="$password" psql -h 127.0.0.1 -U postgres -c 'SELECT 1'
    echo "DB_MANAGER_TEST_POSTGRES=127.0.0.1:5432|postgres|$password|postgres|trust"
    ;;
*mysql:*)
    start 3306 -e MYSQL_ROOT_PASSWORD="$password" "$image"
    wait_for mysql -h 127.0.0.1 -u root "-p$password" -e 'SELECT 1'
    echo "DB_MANAGER_TEST_MYSQL=127.0.0.1:3306|root|$password|trust"
    ;;
*mariadb:*)
    start 3306 -e MARIADB_ROOT_PASSWORD="$password" "$image"
    wait_for mariadb -h 127.0.0.1 -u root "-p$password" -e 'SELECT 1'
    echo "DB_MANAGER_TEST_MYSQL=127.0.0.1:3306|root|$password|trust"
    ;;
*mssql/server:*)
    start 1433 -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD="$password" "$image"
    wait_for /opt/mssql-tools18/bin/sqlcmd -C -b -S 127.0.0.1 -U sa -P "$password" -Q 'SELECT 1'
    echo "DB_MANAGER_TEST_MSSQL=127.0.0.1|sa|$password"
    ;;
*oracle-free:*)
    start 1521 -e ORACLE_PASSWORD="$password" -e APP_USER=dbm -e APP_USER_PASSWORD="$password" "$image"
    wait_for bash -c "echo 'SELECT 1 FROM dual;' | sqlplus -s -L 'dbm/\"$password\"@127.0.0.1:1521/FREEPDB1'"
    echo "DB_MANAGER_TEST_ORACLE=127.0.0.1:1521/FREEPDB1|dbm|$password"
    ;;
*)
    echo "No tests for $image." >&2
    exit 1
    ;;
esac
