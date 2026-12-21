#!/bin/bash
set -Eeuo pipefail
trap 'echo "OpenResty check failed on line $LINENO" >&2' ERR
cd /var/lib/skate/ingress
mkdir -p services /etc/resty-auto-ssl/storage
chown nobody /etc/resty-auto-ssl/storage
echo 'events {} http { server { listen 80; return 200; } }' > nginx.conf
/usr/local/openresty/bin/openresty -c "$PWD/nginx.conf"
cp nginx.next repeat
cp domains.next anchors
mkdir -p services/old
touch services/old/{80,443}.conf
# Hold a request open so the old worker drains instead of exiting. It must
# stop taking new requests before activation returns.
master=$(cat /usr/local/openresty/nginx/logs/nginx.pid)
old=$(awk '{print $1}' "/proc/$master/task/$master/children")
exec 7<>/dev/tcp/127.0.0.1/80
printf 'GET / HTTP/1.1\r\n' >&7
bash activate.sh "$1"
if [[ -e "/proc/$old/cmdline" ]]; then
    grep -aq "worker process is shutting down" "/proc/$old/cmdline"
fi
exec 7>&-
[[ ! -e services/old && -s services/active-domains ]]
check() {
    local status
    local -a bind=()
    if [[ -n "${6:-}" ]]; then bind=(--interface "$6"); fi
    local port=80
    if [[ "$3" == https ]]; then port=443; fi
    status=$(curl --resolve "$2.test:$port:${5:-127.0.0.1}" --noproxy '*' "${bind[@]}" -ksS --max-time 4 -o /dev/null -w '%{http_code}' -H "Host: $2.test" \
        -H 'X-Forwarded-For: 10.13.13.1' -H 'X-Real-IP: 10.13.13.1' "$3://$2.test${4:-/}")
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
# The image has OpenSSL 3. Permit old client ciphers here so that rejection
# must come from the server. Confirm both supported protocol versions too.
handshake() {
    timeout 6 "$tls_client" s_client -connect 127.0.0.1:443 -brief "$@" </dev/null > /tmp/tls.log 2>&1
}
tls_client=openssl
if [[ "$2" == hybrid ]]; then
    tls_client=/usr/local/openresty/openssl3/bin/openssl
    # Verify the negotiated group, not just the list advertised by the library.
    for offer in X25519MLKEM768 X25519:X25519MLKEM768; do
        handshake -tls1_3 -servername public.test -groups "$offer"
        grep -qi 'Negotiated TLS1.3 group: X25519MLKEM768' /tmp/tls.log || { cat /tmp/tls.log >&2; exit 1; }
    done
    handshake -tls1_3 -servername public.test -groups X25519
    grep -qi 'Peer Temp Key: X25519,' /tmp/tls.log || { cat /tmp/tls.log >&2; exit 1; }
fi
for protocol in tls1 tls1_1; do
    if handshake -servername public.test "-$protocol" -cipher 'DEFAULT:@SECLEVEL=0'; then exit 1; fi
    grep -qi 'alert protocol version' /tmp/tls.log
done
for protocol in tls1_2 tls1_3; do
    handshake -servername public.test "-$protocol"
    grep -q 'CONNECTION ESTABLISHED' /tmp/tls.log
done
if handshake -noservername; then exit 1; fi
grep -qi 'unrecognized name' /tmp/tls.log
if handshake -servername missing.test; then exit 1; fi
grep -qi 'unrecognized name' /tmp/tls.log

for host in missing.test private.test; do
    code=$(curl -ksS --noproxy '*' --resolve public.test:443:127.0.0.1 --max-time 4 \
        -H "Host: $host" -o /dev/null -w '%{http_code}' https://public.test/)
    [[ "$code" == 421 ]]
done
[[ $(wc -l < /tmp/backend.log) == 8 ]]

for scheme in http https; do
    port=80
    if [[ "$scheme" == https ]]; then port=443; fi
    result=$(curl -kfsS --noproxy '*' --resolve "public.test:$port:127.0.0.1" --max-time 4 \
        -D /tmp/response -H 'X-Forwarded-For: 192.0.2.9' -H 'X-Real-IP: 192.0.2.9' \
        -H 'Forwarded: for=192.0.2.9' -H 'X-Forwarded-Proto: other' -H 'X-Forwarded-Prefix: /old' \
        -H 'X-Forwarded-Port: 123' -H 'X-Forwarded-Host: other.test' \
        -H 'Connection: Upgrade' -H 'Upgrade: websocket' "$scheme://public.test/headers")
    [[ "$result" == "127.0.0.1|127.0.0.1|$scheme|public.test|$port|||websocket|upgrade" ]] || {
        echo "incorrect upstream headers: $result" >&2
        exit 1
    }
    if grep -Ei '^server: .*/[0-9]' /tmp/response; then exit 1; fi
done
curl -ksS --noproxy '*' --resolve restricted.test:443:127.0.0.1 --max-time 4 -i https://restricted.test/ >/tmp/error
grep -q '403 Forbidden' /tmp/error
if grep -Ei '(openresty|nginx)/[0-9]' /tmp/error; then exit 1; fi

# A partial request must time out before reaching the upstream.
python3 - <<'PY'
import socket
import time
with socket.create_connection(("127.0.0.1", 80), timeout=15) as client:
    start = time.monotonic()
    client.sendall(b"GET / HTTP/1.1\r\nHost: public.test\r\n")
    response = client.recv(1024)
    assert not response or b"408" in response, response
    assert 8 < time.monotonic() - start < 15
PY
[[ $(wc -l < /tmp/backend.log) == 10 ]]
code=$(curl -ksS --noproxy '*' --resolve public.test:443:127.0.0.1 --max-time 4 \
    -H 'Host: PUBLIC.test:443' -o /dev/null -w '%{http_code}' https://public.test/)
[[ "$code" == 204 ]]

# Stage a shared class edit. Validation must leave the live policy unchanged.
cp narrowed.conf nginx.next
cp anchors domains.next
bash activate.sh "$(cat narrowed.id)" validate
check 204 private http
bash activate.sh "$(cat narrowed.id)"
for scheme in http https; do
    check 403 private "$scheme"
    check 403 private "$scheme" / '[::1]'
    check 403 redirect "$scheme"
    check 204 public "$scheme"
done
check 200 restricted http /.well-known/acme-challenge/known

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
