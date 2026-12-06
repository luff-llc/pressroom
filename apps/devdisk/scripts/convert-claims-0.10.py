#!/usr/bin/env python3
# Run once per machine after upgrading to devdisk 0.10 (and pressroom 0.2): turns the claims
# devdisk 0.9 kept in ~/.local/state/devdisk/leases.json into Pressroom leases with `devdisk claim`,
# keeping each claim's owner, scope and remaining time. Expired claims and missing paths are skipped.
import json, os, subprocess, sys, datetime
path = os.path.expanduser("~/.local/state/devdisk/leases.json")
now = datetime.datetime.now(datetime.timezone.utc)
def ts(v):
    if isinstance(v, (int, float)):  # Swift Date default: seconds since 2001
        return datetime.datetime(2001,1,1,tzinfo=datetime.timezone.utc) + datetime.timedelta(seconds=v)
    return datetime.datetime.fromisoformat(v.replace("Z","+00:00"))
def version(text):
    try: return tuple(int(x) for x in text.split()[1].split("."))
    except Exception: return None
# Order matters: pressroom 0.2 or later installed, its daemon restarted onto it, then devdisk 0.10.
cli = subprocess.run(["pressroom", "version"], capture_output=True, text=True)
if cli.returncode != 0 or (version(cli.stdout) or (0,)) < (0, 2, 2):
    sys.exit("pressroom on PATH is older than 0.2.2: brew upgrade luff-llc/tap/pressroom, then run this again")
st = subprocess.run(["pressroom", "status", "--json"], capture_output=True, text=True)
if st.returncode != 0:
    sys.exit("no pressroom daemon answers: start it (pressroom service restart), then run this again")
daemon = json.loads(st.stdout).get("version")
if not daemon or (version("pressroom " + daemon) or (0,)) < (0, 2, 2):
    sys.exit(f"the running pressroom daemon is {daemon or 'older than 0.2.2'}: run `pressroom service restart`, then run this again")
dd = subprocess.run(["devdisk", "--version"], capture_output=True, text=True)
if (version("devdisk " + dd.stdout.strip()) or (0,)) < (0, 10):
    sys.exit("devdisk is older than 0.10: brew upgrade luff-llc/tap/devdisk, then run this again")
done = kept = 0
for l in json.load(open(path)):
    if not l["kind"].startswith("claim:"): continue
    left = int((ts(l["expiresAt"]) - now).total_seconds())
    if left <= 60 or not os.path.exists(l["id"]): continue
    args = ["devdisk","claim",l["id"],"--kind",l["kind"][6:],"--owner",l["owner"],"--ttl",f"{left}s"]
    if l.get("scope"): args += ["--scope", l["scope"]]
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode == 0: done += 1
    else: kept += 1; print("FAILED", l["id"], r.stdout.strip(), r.stderr.strip(), file=sys.stderr)
print(f"converted {done}, failed {kept}")
