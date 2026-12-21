local prometheus = require "prometheus"
local json = require "cjson"
local M = {}
local registry, requests, received, sent, duration, upstream
local sites = {}

function M.init()
    registry = prometheus.init("skate_metrics")
    local labels = {"namespace", "ingress", "host"}
    local buckets = {0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60}
    requests = registry:counter("skate_ingress_requests_total", "Completed requests",
        {"namespace", "ingress", "host", "status"})
    received = registry:counter("skate_ingress_request_bytes_total", "HTTP bytes received", labels)
    sent = registry:counter("skate_ingress_response_bytes_total", "HTTP bytes sent", labels)
    duration = registry:histogram("skate_ingress_request_duration_seconds", "Request time", labels, buckets)
    upstream = registry:histogram("skate_ingress_upstream_duration_seconds", "Total upstream time", labels, buckets)
end

function M.upstream_seconds(times)
    local total
    for attempt in (times or ""):gmatch("[^,:]+") do
        local seconds = tonumber(attempt)
        if seconds then total = (total or 0) + seconds end
    end
    return total
end

-- The generated server block supplies both arguments. Neither comes from HTTP headers.
function M.record(site, host)
    if ngx.is_subrequest or ngx.ctx.skate_challenge then return end
    local identity = sites[site]
    if not identity then
        identity = json.decode(ngx.decode_base64(site))
        sites[site] = identity
    end
    local labels = {identity[1], identity[2], host}
    requests:inc(1, {identity[1], identity[2], host, ngx.var.status})
    received:inc(tonumber(ngx.var.request_length), labels)
    sent:inc(tonumber(ngx.var.bytes_sent), labels)
    duration:observe(tonumber(ngx.var.request_time), labels)
    local elapsed = M.upstream_seconds(ngx.var.upstream_response_time)
    if elapsed then upstream:observe(elapsed, labels) end
end

function M.collect()
    registry:collect()
end

return M
