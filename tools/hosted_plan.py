"""Offline Pressroom hosted preview. See contracts/hosted-plan-v1.md."""
import hashlib
import json
import re
import sys


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def fields(obj, names):
    require(isinstance(obj, dict) and obj.keys() == set(names.split()), "unexpected fields")


def number(value, minimum=0, maximum=2**53 - 1):
    require(type(value) is int and minimum <= value <= maximum, "invalid limit")
    return value


def matches(value, pattern):
    require(isinstance(value, str) and re.fullmatch(pattern, value), "invalid identifier")


def digest(value):
    raw = json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(raw.encode()).hexdigest()


def fly(target, name, image):
    fields(target, "app region")
    matches(target["app"], r"[a-z0-9][a-z0-9-]{0,61}[a-z0-9]")
    matches(target["region"], r"[a-z]{3}")
    return {
        "method": "POST", "path": f"/v1/apps/{target['app']}/machines",
        "body": {"name": name, "region": target["region"],
                 "config": {"image": image, "auto_destroy": True,
                            "restart": {"policy": "no"}}},
        "resource": "machine",
    }


def railway(target, name, image):
    fields(target, "projectId environmentId")
    for value in target.values():
        matches(value, r"[A-Za-z0-9][A-Za-z0-9-]{0,99}")
    return {
        "query": "mutation Plan($input: ServiceCreateInput!) { serviceCreate(input: $input) { id } }",
        "variables": {"input": {**target, "name": name, "source": {"image": image}}},
        "resource": "service",
    }


ADAPTERS = {"fly": fly, "railway": railway}


def plan(job, owner):
    fields(job, "version id repo kind tree params env class holder pack")
    require(job["version"] == "pressroom.job/1", "unknown job version")
    matches(job["id"], r"[A-Za-z0-9_][A-Za-z0-9_-]{0,99}")
    for key in ("repo", "kind"):
        matches(job[key], r"[a-z0-9][a-z0-9-]{0,63}")
    matches(job["tree"], r"[0-9a-f]{40}")
    matches(job["holder"], r"[ -~]{1,100}")
    require(job["class"] in ("waiting", "gate", "batch"), "unknown class")
    require(type(job["pack"]) is bool and job["params"] == {} and job["env"] == {},
            "only parameterless jobs without environment values")

    fields(owner, "repo kind data owned tree prior minutes maxMicros offers")
    require(all(job[k] == owner[k] for k in ("repo", "kind", "tree")), "recipe or tree mismatch")
    minutes = number(owner["minutes"], 1, 1440)
    limit = number(owner["maxMicros"])
    offers = owner["offers"]
    require(isinstance(offers, list) and len(offers) <= 100, "invalid offers")
    result = {"preview": True, "jobSha256": digest(job), "tree": job["tree"]}
    if owner["prior"] != "none":
        return {**result, "choice": "reconcile"}
    owned = owner["owned"]
    if owned == "ready" or (owned == "delayed" and job["class"] == "batch"):
        return {**result, "choice": "owned" if owned == "ready" else "wait"}
    if owned not in ("unavailable", "delayed") or owner["data"] != "public":
        return {**result, "choice": "blocked", "reason": "capacity unknown or data restricted"}

    best = None
    for offer in offers:
        fields(offer, "provider target image microsPerMinute remainingMicros")
        provider = offer["provider"]
        require(isinstance(provider, str) and provider in ADAPTERS, "unsupported provider")
        image = offer["image"]
        matches(image, r"[a-z0-9][a-z0-9.-]*(?:/[a-z0-9][a-z0-9._-]*)+@sha256:[0-9a-f]{64}")
        cost = minutes * number(offer["microsPerMinute"])
        budget = min(limit, number(offer["remainingMicros"]))
        attempt = digest([result["jobSha256"], provider, offer["target"], image, minutes, cost])
        name = "pr-" + attempt[:24]
        request = ADAPTERS[provider](offer["target"], name, image)
        if cost <= budget and (best is None or cost < best["estimateMicros"]):
            best = {"choice": "hosted", "provider": provider, "attempt": attempt,
                    "name": name, "minutes": minutes, "estimateMicros": cost,
                    "createPreview": request, "onUnknown": "reconcile", "cleanupRequired": True}
    if best is None:
        return {**result, "choice": "blocked", "reason": "no offer within both budgets"}
    return {**result, **best}


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate field")
    return obj


def read(stream):
    data = stream.read(65537)
    require(len(data) <= 65536, "input too large")
    return json.loads(data, object_pairs_hook=unique)


def main(args, stdin):
    if len(args) != 1:
        print("usage: hosted_plan.py OWNER.json < JOB.json", file=sys.stderr)
        return 2
    try:
        with open(args[0], "rb") as policy:
            result = plan(read(stdin), read(policy))
    except (ValueError, OSError, RecursionError):
        print("invalid job or owner file (see contracts/hosted-plan-v1.md)", file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], sys.stdin.buffer))
