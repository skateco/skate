# Preserve the file-based renderer contract for pre-embedded skatelets.
FROM ghcr.io/skateco/nginx-ingress:1.0.6@sha256:ce379a407db13c4789f00d260371556dee7aa186ee0f3b94396fee01ee6dfff1 AS legacy
FROM openresty/openresty:1.31.9.1-2-bookworm-fat

ENV RESTY_ROOT=/usr/local/openresty

# OpenResty links its own OpenSSL. Debian's CLI can be an older version.
RUN "$RESTY_ROOT/openssl3/bin/openssl" list -tls-groups | grep -qw X25519MLKEM768 && \
    apt-get update -qq && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates build-essential curl unzip make python3 bsdmainutils && \
    rm -rf /var/lib/apt/lists/* && \
    luarocks install lua-resty-auto-ssl 0.13.1-1 && \
    opm get ledgetech/lua-resty-http && \
    opm get bungle/lua-resty-template && \
    mkdir /etc/resty-auto-ssl && \
    chown nobody /etc/resty-auto-ssl && \
    curl -fLsS https://raw.githubusercontent.com/slomkowski/nginx-config-formatter/master/nginxfmt.py > /usr/local/bin/nginxfmt && \
    chmod +x /usr/local/bin/nginxfmt && \
    curl -fLsS https://raw.githubusercontent.com/dehydrated-io/dehydrated/v0.7.2/dehydrated > /usr/local/openresty/luajit/bin/resty-auto-ssl/dehydrated && \
    chmod +x /usr/local/openresty/luajit/bin/resty-auto-ssl/dehydrated && \
    mkdir -p /etc/dehydrated && \
    echo "OCSP_MUST_STAPLE=\"no\"" > /etc/dehydrated/config

# nginx-lua-prometheus 0.20260912
RUN curl -fsSL https://codeload.github.com/knyar/nginx-lua-prometheus/tar.gz/8e21d52772c1363716f9c417fd14290d1c274f04 -o /tmp/prometheus.tgz && \
    echo "cf29aeda9422f4cbddfb7e87d67dbcda608961f6cbd35bf2e473aa46851516ea  /tmp/prometheus.tgz" | sha256sum -c - && \
    tar -xzf /tmp/prometheus.tgz --strip-components=1 -C "$RESTY_ROOT/lualib" \
        --wildcards '*/prometheus.lua' '*/prometheus_keys.lua' '*/prometheus_resty_counter.lua' && \
    rm /tmp/prometheus.tgz && \
    "$RESTY_ROOT/bin/resty" -e 'assert(require("prometheus").init)'

COPY docker_entrypoint.sh /docker_entrypoint.sh

COPY error.html tls-groups.conf /etc/nginx-ingress/
COPY --from=legacy /etc/nginx-ingress/*.conf.tmpl /etc/nginx-ingress/legacy/


COPY lua $RESTY_ROOT/nginx/lua


ENTRYPOINT ["/docker_entrypoint.sh"]
