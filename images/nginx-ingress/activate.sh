#!/bin/bash
# Invoked inside the running ingress container by skatelet, including on upgrade
# from images whose entrypoint does not report failed reloads.
set -euo pipefail
cd /var/lib/skate/ingress
generation=$1
nginx=/usr/local/openresty/bin/openresty
active() {
    [[ "$(curl --noproxy '*' -fsS --max-time 0.2 http://127.0.0.1:8999/skate-generation 2>/dev/null)" == "$generation" ]]
}

# During a graceful reload, the new worker can answer the generation probe
# before the old workers stop accepting requests on shared listeners.
accepting() {
    local title
    IFS= read -r -d '' title 2>/dev/null < "/proc/$1/cmdline" || return 1
    [[ "$title" == "nginx: worker process" ]]
}

old_workers_draining() {
    local pid
    for pid in "${old_workers[@]}"; do
        if accepting "$pid"; then return 1; fi
    done
    return 0
}

# The legacy entrypoint scans services recursively for certificate anchors.
# Keep the files until rollback no longer needs the previous includes.
cleanup_legacy() {
    local dir
    for dir in services/*; do
        [[ -d "$dir" && ! -L "$dir" ]] || continue
        [[ -f "$dir/80.conf" || -f "$dir/443.conf" ]] || continue
        rm -f -- "$dir/80.conf" "$dir/443.conf"
        rmdir --ignore-fail-on-non-empty -- "$dir"
    done
}

if [[ ${2:-} != validate ]] && cmp -s nginx.next nginx.conf && active; then
    rm nginx.next domains.next
    cleanup_legacy
    exit 0
fi

# Match the image's certificate paths. Its startup hook also reads these
# anchors after a container replacement, when the certificate directory is new.
while read -r _ _ domain; do
    [[ -n "$domain" ]] || continue
    dir="/usr/local/openresty/nginx/ssl/$domain"
    if [[ ! -s "$dir/server.crt" || ! -s "$dir/server.key" ]]; then
        mkdir -p "$dir"
        openssl req -x509 -newkey rsa:4096 -nodes -days 365 -subj "/CN=${domain:0:64}" \
            -keyout "$dir/server.key" -out "$dir/server.crt"
    fi
done < domains.next

"$nginx" -t -c "$PWD/nginx.next"
if [[ ${2:-} == validate ]]; then exit 0; fi
master=$(cat /usr/local/openresty/nginx/logs/nginx.pid)
children=$(cat "/proc/$master/task/$master/children")
old_workers=()
for pid in $children; do
    if accepting "$pid"; then old_workers+=("$pid"); fi
done
cp nginx.conf nginx.previous
mkdir -p services
if [[ -f services/active-domains ]]; then
    cp services/active-domains domains.previous
fi
mv domains.next services/active-domains
mv nginx.next nginx.conf
if "$nginx" -c "$PWD/nginx.conf" -s reload; then
    for _ in {1..50}; do
        if old_workers_draining && active; then
            rm -f nginx.previous domains.previous
            cleanup_legacy
            exit 0
        fi
        sleep 0.1
    done
fi
mv nginx.previous nginx.conf
if [[ -f domains.previous ]]; then
    mv domains.previous services/active-domains
else
    rm -f services/active-domains
fi
"$nginx" -c "$PWD/nginx.conf" -s reload
echo "ingress generation $generation did not activate" >&2
exit 1
