"""Run the example's filters and report loop locally with Docker and yq v4."""

import json
from pathlib import Path
import subprocess


def read(file, query):
    return subprocess.check_output(
        ["yq", "-r", query, Path(__file__).with_name(file)], text=True
    ).strip()


def config(file, key):
    return read(file, f'select(.kind == "ConfigMap") | .data."{key}"')


def run(image, script, stdin="", **env):
    cmd = ["docker", "run", "--rm", "-i", "--network", "none", "--entrypoint", "sh"]
    for key, value in env.items():
        cmd.extend(["-e", f"{key}={value}"])
    result = subprocess.run(
        [*cmd, image, "-ec", script], input=stdin, text=True, capture_output=True
    )
    if result.returncode:
        raise RuntimeError(result.stderr)
    return result.stdout


def test_filter():
    agent = "vector-agent.yaml"
    vector = read(
        agent, 'select(.kind == "DaemonSet") | .spec.template.spec.containers[0].image'
    )
    for manifest in (agent, "goaccess.yaml"):
        run(
            vector,
            "cat >/tmp/vector.yaml; vector validate --no-environment /tmp/vector.yaml",
            config(manifest, "vector.yaml"),
        )
    entry = dict(
        nginx_access=True, timestamp="2026-12-20T01:00:00+02:00", host="www.example.test",
        request="GET /page?key=private HTTP/1.1", response_status=200, server_port="443",
        remote_addr="192.0.2.55", body_bytes_sent=45, request_time=0.1,
        http_referrer="https://user:pass@search.example.org/secret?key=private",
        http_user_agent="Browser",
    )

    def event(container="dms-nginx-ingress-abcd1234.skate-nginx", **changes):
        return dict(CONTAINER_NAME=container, message=json.dumps({**entry, **changes}))

    events = [
        {}, {"message": "other"}, {**event(), "message": "not json"},
        event("other"), event(nginx_access=False), event(host="other.test"),
        event(request="invalid"), event(request="FOO /page HTTP/1.1"), event(remote_addr="invalid"), event(timestamp="invalid"),
        event(host="analytics.example.test"), event(server_port="8999"),
        event(request="GET /.well-known/acme-challenge/token HTTP/1.1"),
        event(server_port="80", response_status=301), event(),
        event("dms-nginx-ingress-12345678.skate-nginx",
              remote_addr="2001:db8:1234:abcd::1", http_referrer="broken"),
        event(http_referrer=None, server_port="80"),
    ]
    transform = subprocess.check_output(
        ["yq", "-o=json", ".transforms", "-"], text=True, input=config(agent, "vector.yaml")
    )
    pipeline = dict(
        sources={"journal": dict(type="stdin", decoding={"codec": "json"})},
        transforms=json.loads(transform),
        sinks={"out": dict(type="console", inputs=["traffic"], encoding={"codec": "json"})},
    )
    output = run(
        vector, 'printf %s "$CONFIG" >/tmp/test.json; exec vector -c /tmp/test.json',
        "".join(json.dumps(e) + "\n" for e in events), CONFIG=json.dumps(pipeline),
    )
    records = [json.loads(line) for line in output.splitlines()]
    expected = dict(
        host="www.example.test", time="2026-12-19T23:00:00+0000", client="192.0.2.0",
        method="GET", path="/page", referer="https://search.example.org/", status=200,
        bytes=45, duration=0.1, agent="Browser",
    )
    assert records == [expected, dict(expected, client="2001:db8:1234::", referer="-"),
                       dict(expected, referer="-")], records


def test_report():
    central = "goaccess.yaml"
    image = read(
        central,
        'select(.kind == "Deployment") | .spec.template.spec.containers[] '
        '| select(.name == "report") | .image',
    )
    # Run the actual loop body in a disposable container. Backdate closed
    # files so the test exercises the grace period without sleeping.
    script = r"""
mkdir -p /data /config
cd /data
printf '%s\n' "$CONF" >/config/goaccess.conf
printf '%s\n' "$LOOP" >/config/report.sh
export INPUT_DAYS=1 HISTORY_DAYS=90
refresh() { sh /config/report.sh once; }
snapshot() { refresh; cat index.html; }
refresh
test ! -e index.html
old=incoming/2000-01-01.json
today=incoming/$(date -u +%F).json
echo "$FIRST" >"$old"
sed 's/www\./other./' "$old" >>"$today"
sed 's/page/app.js/' "$old" >>"$today"
sed 's/page/bot/;s/Browser/Googlebot\/2.1 (+http:\/\/www.google.com\/bot.html)/' "$old" >>"$today"
snapshot
test -s "$old"
inode=$(stat -c %i "$old")
touch -t 200001020000 "$old"
snapshot
test ! -e "$old"
test "$inode" = "$(stat -c %i expired/2000-01-01.json)"
test ! -s expired/2000-01-01.json
# Interrupted after rename, before truncation.
echo unfinished >expired/1999-12-31.json
late=incoming/2000-01-02.json
echo "$FIRST" | sed 's/20T/19T/;s/page/late1/' >"$late"
test "$inode" != "$(stat -c %i "$late")"
snapshot
test ! -s expired/1999-12-31.json
printf '%s' "$FIRST" | sed 's/20T/19T/;s/page/late2/' | tr -d '\n' >>"$late"
touch -t 200001030000 "$late"
snapshot
test -s "$late"
echo >>"$late"
snapshot
snapshot
cp index.html saved
mv /config/goaccess.conf /config/disabled
if refresh; then exit 1; fi
cmp saved index.html
mv /config/disabled /config/goaccess.conf
# An invalid line is logged and skipped. It must not block later refreshes.
echo broken >incoming/2000-01-03.json
echo "$FIRST" | sed 's/GET/FOO/' >>incoming/2000-01-03.json
touch -t 200001040000 incoming/2000-01-03.json
refresh 2>err
grep -q "skipped 2 invalid" err
test ! -e incoming/2000-01-03.json
export HISTORY_DAYS=2
echo "$FIRST" | sed 's/20T/21T/;s/page/new/' >>"$today"
snapshot
"""
    first = dict(
        host="www.example.test", time="2026-12-20T00:00:00+0000", client="192.0.2.0",
        method="GET", path="/page", referer="https://search.example.org/", status=200,
        bytes=45, duration=0.1, agent="Browser",
    )
    output = run(
        image, script, FIRST=json.dumps(first),
        CONF=config(central, "goaccess.conf"), LOOP=config(central, "report.sh"),
    )
    reports = [json.JSONDecoder().raw_decode(s)[0] for s in output.split("var json_data=")[1:]]
    counts = [{r["data"]: r["hits"]["count"] for r in report["visitors"]["data"]}
              for report in reports]
    initial = {"20261220": 3}
    one_late = {**initial, "20261219": 1}
    both_late = {**initial, "20261219": 2}
    assert counts == [
        initial, initial, one_late, one_late, both_late, both_late,
        {"20261220": 3, "20261221": 1},
    ], counts
    first_report = reports[0]
    assert first_report["general"]["unique_visitors"] == 1
    assert "hosts" not in first_report
    assert {r["data"] for r in first_report["requests"]["data"]} == {
        "www.example.test/page", "other.example.test/page"
    }
    assert first_report["static_requests"]["data"][0]["data"] == "www.example.test/app.js"
    assert first_report["referring_sites"]["data"][0]["data"] == "search.example.org"


if __name__ == "__main__":
    test_filter()
    test_report()
    print("Agent and report checks passed")
