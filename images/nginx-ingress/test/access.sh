#!/bin/bash
set -euo pipefail
cd /var/lib/skate/ingress
mkdir -p services /etc/resty-auto-ssl/storage
chown nobody /etc/resty-auto-ssl/storage
echo 'events {} http { server { listen 80; return 200; } }' > nginx.conf
/usr/local/openresty/bin/openresty -c "$PWD/nginx.conf"
cp nginx.next repeat
cp domains.next anchors
mkdir -p services/old
touch services/old/{80,443}.conf
bash activate.sh "$1"
[[ ! -e services/old && -s services/active-domains ]]
check() {
    local status
    local -a bind=()
    if [[ -n "${6:-}" ]]; then bind=(--interface "$6"); fi
    status=$(curl --noproxy '*' "${bind[@]}" -ksS --max-time 4 -o /dev/null -w '%{http_code}' -H "Host: $2.test" \
        -H 'X-Forwarded-For: 10.13.13.1' -H 'X-Real-IP: 10.13.13.1' "$3://${5:-127.0.0.1}${4:-/}")
    [[ "$status" == "$1" ]] || { echo "$2 $3 expected $1, got $status" >&2; exit 1; }
}
for scheme in http https; do
    check 403 restricted "$scheme"
    check 204 private "$scheme"
    check 204 public "$scheme"
    check 403 partial "$scheme" /other
    check 403 partial "$scheme" /app
    check 204 private "$scheme" / '[::1]'
    check 403 restricted "$scheme" / '[::1]'
    check 403 redirect "$scheme" / 127.0.0.1 127.0.0.2
    check 403 private "$scheme" / 127.0.0.1 127.0.0.2
    check 204 public "$scheme" / 127.0.0.1 127.0.0.2
done
check 301 redirect http
echo proof > /etc/resty-auto-ssl/storage/file/restricted.test%3Achallenge%3Aknown
check 200 restricted http /.well-known/acme-challenge/known
check 404 restricted http /.well-known/acme-challenge/unknown
[[ $(wc -l < /tmp/backend.log) == 8 ]]
cp repeat nginx.next
cp anchors domains.next
bash activate.sh "$1"
mkdir -p services/rollback
touch services/rollback/80.conf
echo 'invalid;' > nginx.next
cp anchors domains.next
if bash activate.sh invalid; then exit 1; fi
check 403 restricted https
# A valid candidate that never serves the expected generation must fail.
cp repeat nginx.next
cp anchors domains.next
if bash activate.sh stale; then exit 1; fi
cmp nginx.conf repeat
[[ -f services/rollback/80.conf ]]
check 403 restricted http
# The existing image formats the persisted configuration on startup.
nginxfmt -v "$PWD/nginx.conf"
/usr/local/openresty/bin/openresty -t -c "$PWD/nginx.conf"
