#!/bin/bash
# Test the actual image startup hook with a pre-Wave 1 configuration. The
# calling test rendered the service files with the legacy skatelet data shape.
set -euo pipefail
cd /var/lib/skate/ingress
/docker_entrypoint.sh >/tmp/entrypoint.log 2>&1 &
entrypoint=$!
for _ in {1..100}; do
    if curl --noproxy '*' -fsS --max-time 1 -H 'Host: foo.example.com' http://127.0.0.1/ >/dev/null 2>&1; then
        break
    fi
    if ! kill -0 "$entrypoint" 2>/dev/null; then break; fi
    sleep 0.1
done
cat /tmp/entrypoint.log >&2
for name in nginx.conf.tmpl service.conf.tmpl; do
    cmp "$name" "/etc/nginx-ingress/legacy/$name"
done
for scheme in http https; do
    code=$(curl --noproxy '*' -ksS --max-time 4 -o /dev/null -w '%{http_code}' \
        -H 'Host: foo.example.com' "$scheme://127.0.0.1/")
    [[ "$code" == 204 ]]
done
