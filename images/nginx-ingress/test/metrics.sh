#!/bin/bash
set -Eeuo pipefail
trap 'echo "metrics check failed at $LINENO" >&2; cat /tmp/scrape >&2 || true' ERR
mkdir -p services /etc/resty-auto-ssl/storage
chown nobody /etc/resty-auto-ssl/storage
echo 'events {} http { server { listen 80; return 200; } }' > nginx.conf
/usr/local/openresty/bin/openresty -c "$PWD/nginx.conf"
cp anchors domains.next
cp enabled nginx.next
if [[ $3 == legacy ]]; then
    if bash activate.sh "$1"; then exit 1; fi
    curl -fsS http://127.0.0.1/
    exit
fi
bash activate.sh "$1"
/usr/local/openresty/bin/resty -I /usr/local/openresty/nginx/lua -e '
local sum = require("skate_metrics").upstream_seconds
assert(sum("-") == nil and sum(nil) == nil and sum("0.000") == 0)
assert(math.abs(sum("0.100, - : 0.200") - 0.3) < 0.00001)'
url=http://127.0.0.1:9145/metrics
[[ $(curl -sS --interface 127.0.0.2 -H 'X-Forwarded-For: 127.0.0.1' -o /dev/null -w '%{http_code}' "$url") == 403 ]]
curl -fsS "$url" >/dev/null
curl -fsS http://127.0.0.1:8999/skate-generation >/dev/null
curl -sS -H 'Host: unknown.test' http://127.0.0.1/ >/dev/null
curl -sS -H 'Host: restricted.test' http://127.0.0.1/.well-known/acme-challenge/unknown >/dev/null
curl -ksS --resolve redirect.test:443:127.0.0.1 https://redirect.test/ >/dev/null
for host in redirect restricted partial; do
    curl -sS -H "Host: $host.test" http://127.0.0.1/ >/dev/null
done
# Count exact request and response bytes, including headers.
python3 - <<'PY'
import socket
received = sent = 0
for i in range(10):
    with socket.create_connection(('127.0.0.1', 80)) as s:
        path = '/metrics' if not i else f'/secret{i}?token=private'
        request = f'GET {path} HTTP/1.1\r\nHost: PUBLIC.test:80\r\nUser-Agent: agent{i}\r\nConnection: close\r\n\r\n'.encode()
        s.sendall(request)
        response = s.makefile('rb').read()
        assert response.startswith(b'HTTP/1.1 204'), response
        received += len(request)
        sent += len(response)
open('/tmp/bytes','w').write(f'{received} {sent}')
PY
for i in {1..40}; do
    curl -fsS "$url" > /tmp/scrape
    grep -q '^skate_ingress_requests_total{.*public.test.*} 10$' /tmp/scrape && break
    sleep .1
done
python3 - <<'PY'
import re
data = open('/tmp/scrape').read()
assert not any(x in data for x in ('secret','agent','token','unknown.test','127.0.0.1'))
def samples(metric):
    return [(dict(re.findall(r'(\w+)="([^"]*)"', labels)),float(value))
            for labels,value in re.findall('^skate_ingress_'+metric+r'\{(.*?)\} (.*)$',data,re.M)]
counts = samples('requests_total')
assert all(l['namespace']=='default' and l['ingress']=='foo-external' for l,v in counts)
assert {(l['host'],l['status']):v for l,v in counts} == {
 ('redirect.test','301'):1, ('redirect.test','204'):1, ('restricted.test','403'):1,
 ('partial.test','404'):1, ('public.test','204'):10}
def values(metric):
    return {l['host']:v for l,v in samples(metric)}
rx,tx = map(int,open('/tmp/bytes').read().split())
assert values('request_bytes_total')['public.test'] == rx
assert values('response_bytes_total')['public.test'] == tx
assert values('request_duration_seconds_count') == {'public.test':10,'redirect.test':2,'partial.test':1,'restricted.test':1}
assert values('upstream_duration_seconds_count') == {'public.test':10,'redirect.test':1}
PY
cat /tmp/scrape
cp disabled nginx.next
cp anchors domains.next
bash activate.sh "$2"
if curl -s --max-time 1 "$url"; then exit 1; fi
# A port collision must leave the previous generation serving applications.
sed 's/9145/18080/g' enabled > nginx.next
cp anchors domains.next
if bash activate.sh "$1"; then exit 1; fi
cmp disabled nginx.conf
curl -fsS -H 'Host: public.test' http://127.0.0.1/ >/dev/null
