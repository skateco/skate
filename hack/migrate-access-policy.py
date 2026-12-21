#!/usr/bin/env python3
"""Export one cluster's legacy policy as proposed Namespace manifests.

Install with python3 -m pip install ruamel.yaml in a virtual environment.
Run hack/migrate-access-policy.py --context production --discover > namespaces.yaml
Only --discover contacts nodes. It uses read-only skate get commands with the
legacy CLI on PATH. Without --discover, output covers local policy entries and
names supplied by --namespace. Skate provisions the system namespace itself.

Compare the proposed manifests with each node's installed grants before removing
the legacy policy key. Use the upgraded CLI and skatelets to apply the reviewed
manifests with admin credentials. See UPGRADING.md for the full procedure.
"""
import argparse
import io
import json
import re
import subprocess
import sys
from pathlib import Path

try:
    from ruamel.yaml import YAML, YAMLError
    from ruamel.yaml.scalarstring import LiteralScalarString
except ImportError:
    sys.exit("Install ruamel.yaml with python3 -m pip install ruamel.yaml")


def select_cluster(config, context):
    clusters = config.get("clusters") if isinstance(config, dict) else None
    if not isinstance(clusters, list) or not clusters:
        raise ValueError("expected a nonempty clusters list")
    if any(not isinstance(c, dict) or not isinstance(c.get("name"), str) for c in clusters):
        raise ValueError("each cluster needs a name")
    if context is None:
        context = config.get("current-context") or clusters[0]["name"]
    matches = [c for c in clusters if c["name"] == context]
    if len(matches) != 1:
        raise ValueError(f"expected exactly one cluster named {context!r}")
    return matches[0]


STALE_COPY = re.compile(r"WARNING: \S+: resource on \S+ has generation \d+ when latest is \d+")


def discover(cluster, path):
    # get all excludes Pods and implicit PVCs. Include the default namespace
    # even on a cluster where nothing has been deployed there yet.
    names = {"default"}
    for kind in ("all", "pod", "pvc"):
        command = ["skate", "get", kind, "-A", "-o", "json",
                   "--skateconfig", str(path), "--context", cluster["name"]]
        if kind == "all":
            command.append("--neat")
        result = subprocess.run(command, capture_output=True, text=True)
        # Skate can return success when only some nodes could be reached.
        for line in result.stderr.splitlines():
            if not line.strip() or line.startswith("warning: Secret values are redacted;"):
                continue
            if line.startswith("warning: node ") and " has no pinned SSH host key," in line:
                print(line, file=sys.stderr)
                continue
            # An older copy on one node still lists the resource, so no namespace is lost.
            if STALE_COPY.fullmatch(line):
                print(line, file=sys.stderr)
                continue
            raise ValueError(f"possibly incomplete skate get {kind}: {line}")
        if result.returncode:
            raise ValueError(f"skate get {kind} failed (exit {result.returncode})")
        if result.stdout.strip() == "No resources found":
            continue
        data = json.loads(result.stdout)
        if not isinstance(data, dict) or data.get("kind") != "List" or not isinstance(data.get("items"), list):
            raise ValueError(f"expected a List from skate get {kind}")
        for item in data["items"]:
            if not isinstance(item, dict) or not isinstance(item.get("metadata"), dict):
                raise ValueError(f"missing metadata in skate get {kind}")
            if item.get("kind") in ("StorageClass", "ClusterIssuer", "IngressClass"):
                continue
            meta = item["metadata"]
            name = meta.get("name" if item.get("kind") == "Namespace" else "namespace")
            if not isinstance(name, str) or not name:
                raise ValueError(f"missing namespace in skate get {kind}")
            if name != "skate":
                names.add(name)
    return names


def export(cluster, names):
    policy = cluster.get("policy")
    if policy is None:
        policy = {}
    if not isinstance(policy, dict):
        raise ValueError("expected a policy map keyed by namespace")
    if "defaults" in policy:
        raise ValueError("defaults is reserved in the legacy policy")

    names = names.union(policy)
    for name in names:
        if (not isinstance(name, str) or name == "skate"
                or not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", name)):
            raise ValueError(f"reserved or invalid namespace {name!r}")

    yaml = YAML()
    yaml.explicit_start = True
    output = io.StringIO()
    for name in sorted(names):
        metadata = {"name": name}
        if name in policy:
            grants = policy[name]
            if not isinstance(grants, dict):
                raise ValueError(f"expected a grant map for {name!r}")
            block = io.StringIO()
            YAML().dump(grants, block)
            metadata["annotations"] = {
                "admission.skate.io/grants": LiteralScalarString(block.getvalue())
            }
        yaml.dump({"apiVersion": "v1", "kind": "Namespace", "metadata": metadata}, output)
    return output.getvalue()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--skateconfig", type=Path, default=Path("~/.skate/config.yaml"))
    parser.add_argument("--context", help="defaults to current-context, then the first cluster")
    parser.add_argument("--discover", action="store_true",
                        help="include default and namespaces found via skate get")
    parser.add_argument("--namespace", action="append", default=[],
                        help="include an additional namespace, repeatable for empty namespaces")
    args = parser.parse_args()
    try:
        config = YAML(typ="safe", pure=True).load(args.skateconfig.expanduser())
        cluster = select_cluster(config, args.context)
        names = set(args.namespace)
        if args.discover:
            names.update(discover(cluster, args.skateconfig.expanduser()))
        manifests = export(cluster, names)
    except YAMLError as error:
        parser.error(f"invalid or duplicate YAML in {args.skateconfig}: {getattr(error, 'problem', 'invalid input')}")
    except (OSError, ValueError) as error:
        parser.error(str(error))
    print(f"Cluster {cluster['name']!r}: " + (
        "review namespaces and grants before applying with admin credentials"
        if manifests else "no namespaces selected"
    ), file=sys.stderr)
    sys.stdout.write(manifests)


if __name__ == "__main__":
    main()
