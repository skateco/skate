#!/bin/bash
set -eu

# the path openresty will look for the nginx config
CONF_DIR="/var/lib/skate/ingress/"
CONF_FILE_PATH="${CONF_DIR}nginx.conf"

# Current skatelets embed their templates. Only seed missing legacy files or
# repair the exact incompatible copies installed by 1.1.0. Never replace local edits.
install_legacy_template() {
    local target="${CONF_DIR}$1" broken="$2" tmp
    if [[ -e "$target" ]]; then
        [[ "$(sha256sum "$target")" == "$broken  $target" ]] || return 0
    fi
    tmp=$(mktemp "${target}.XXXXXX")
    install -m 0644 "/etc/nginx-ingress/legacy/$1" "$tmp"
    mv -f "$tmp" "$target"
}
install_legacy_template service.conf.tmpl 20342a69b698e142ca99dc23347aaec7b2c5cf28bd68c49c9de9f1066e69d0aa
install_legacy_template nginx.conf.tmpl 32d216805cde3f41a12200623c377714cd0f31e0b5b773267bb6d37bd3dcab42

if [ ! -f "$CONF_DIR"mime.types ]; then
    cp /etc/openresty/mime.types ${CONF_DIR}mime.types
fi

if [ ! -f "$CONF_FILE_PATH" ]; then
    cp /etc/openresty/nginx.conf $CONF_FILE_PATH
fi

pidfile=/usr/local/openresty/nginx/logs/nginx.pid

ensure_self_signed() {
    domain=$1
    ssl_path="/usr/local/openresty/nginx/ssl/${domain}"
    if [ ! -d "$ssl_path" ]; then
        echo "generating self signed cert for $domain"
        mkdir -p "$ssl_path"
        country=SE
        state=Kalmar
        city=Kalmar
        # This line generates a self signed SSL certificate and key without user intervention.
        openssl req -x509 -newkey rsa:4096 -keyout "${ssl_path}/server.key" -out "${ssl_path}/server.crt" \
            -days 365 -nodes -subj "/C=$country/ST=$state/L=$city/O=Internet/OU=./CN=$domain/emailAddress=postmaster@$domain"
    fi
}

kill_child() {
    pid="$(cat $pidfile 2>/dev/null || echo '')"
    if [ -n "${pid:-}" ]; then
        echo "killing child pid $pid"
        kill -QUIT "$pid"
        wait "$pid"
    fi
}

trap 'echo kill signal received; kill_child' INT TERM QUIT

## Chown storage of ssl certs
mkdir -p /etc/resty-auto-ssl/storage
chown -R nobody /etc/resty-auto-ssl/storage

## Hopefully fix bug
rm -f auto-ssl-sockproc.pid

SYSTEM_RESOLVER=$(cat /etc/resolv.conf | grep -im 1 '^nameserver' | cut -d ' ' -f2)
export SYSTEM_RESOLVER

prepare_config() {
    # ensure self signed cert exists for base url
    domains=$(grep -R "# anchor::domain" "$CONF_DIR/services" | awk '{print $NF}' | sort -u)
    for domain in $domains; do
        ensure_self_signed "$domain"
    done

    # Format it
    echo "formatting..."
    nginxfmt -v $CONF_FILE_PATH

    # Test config
    echo "testing config..."
    if ! /usr/local/openresty/bin/openresty -c $CONF_FILE_PATH -t; then
        cat --number $CONF_FILE_PATH
        # restore prev config
        if [[ -f "${CONF_FILE_PATH}.old" ]]; then
            echo "restoring previous config"
            mv ${CONF_FILE_PATH}.old $CONF_FILE_PATH
        fi
    fi

}

# hack to wait for pid to appear
wait_file_changed() {
    tail -fn0 "$1" | head -n1 >/dev/null 2>&1
}

reload_and_wait() {
    # lock
    if {
        set -C
        : 2>/dev/null >/tmp/ingressreload.lock
    }; then
        # have lock
        pid="$(cat $pidfile 2>/dev/null || echo '')"
        if [ -z "${pid:-}" ]; then
            echo "no pid found"
            return
        fi

        prepare_config
        echo "sending HUP..."
        kill -HUP "$pid"
        # release
        rm /tmp/ingressreload.lock
        echo "waiting on $pid"
        wait "$pid"
    else
        echo "lock failed"
    fi
}

prepare_config

echo "staring daemon..."
/usr/local/openresty/bin/openresty -c $CONF_FILE_PATH -g "daemon off;" &

trap 'reload_and_wait' HUP

echo 'waiting for pid to appear...'
wait_file_changed $pidfile
pid="$(cat $pidfile)"
echo "master process pid found ($pid)"

echo "waiting on process"
wait "$pid"
