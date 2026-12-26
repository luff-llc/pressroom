# Hosted runner preview v1

This is the offline part of [placement §5](../docs/design/placement.md).
It is a review tool, outside the daemon and the press allowlist. No network,
credentials, provider SDK, paid LUFF account or central dispatcher is involved.

Run from the repository root with Python 3.10 or later.

```sh
python3 -B tools/hosted_plan.py owner.json < request.json
python3 -B -m unittest discover -s tools -p 'test_hosted_plan.py'
```

Use a saved canonical pressroom.job/1 as emitted by src/recipe.rs request_json.
Existing place --dry-run emits one only after choosing a machine and may probe
machines. It cannot produce a request when no machine qualifies. Do not infer
permission to rent from that failure. This preview accepts parameterless jobs
without environment values only. It binds the original request including pack,
but sends no pack, tree, holder, parameters or job fields to a provider.

The second input is a separate local owner file, never read from a job tree.
The example below uses synthetic prices in integer micro-USD. An offer represents
a runner image reviewed for exactly this recipe and toolchain. Capacity and price
are declarations, not measurements. Change owned to ready, delayed or unknown
to see why a hosted option loses. Delayed means beyond the owner's wait limit.

```json
{
  "repo": "demo", "kind": "check", "data": "public", "owned": "unavailable",
  "tree": "1111111111111111111111111111111111111111", "prior": "none",
  "minutes": 10, "maxMicros": 15000,
  "offers": [
    {"provider": "fly", "target": {"app": "demo-runner", "region": "iad"},
     "image": "example.org/demo/runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
     "microsPerMinute": 1000, "remainingMicros": 20000},
    {"provider": "railway", "target": {"projectId": "demo-project", "environmentId": "demo-env"},
     "image": "example.org/demo/runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
     "microsPerMinute": 1200, "remainingMicros": 18000}
  ]
}
```

```json
{"version":"pressroom.job/1","id":"j1","repo":"demo","kind":"check","tree":"1111111111111111111111111111111111111111","class":"gate","holder":"agent:test","params":{},"env":{},"pack":false}
```

The owner pins the allowed tree. Set prior to none only after checking for
existing attempts of this job. Any other value, including unknown, requires
reconciliation before considering any provider or owned fallback. The local
file is an input for simulation, not evidence of a ledger lookup.
Only public recipes qualify. Prefer owned capacity. Batch waits for delayed
owned capacity. Unknown capacity blocks the plan. Choose the lowest eligible
estimate, breaking ties by file order. Missing prices or budgets never mean free.
A preview does not reserve money, enforce a timeout or authorize a launch.

Each adapter describes a create request and the resource to reconcile.
Fly Machines and Railway services have different lifecycles. Neither a name nor
a digest proves ownership. Before enabling execution, require the owner's scoped
grant, an atomic budget reservation and durable single-attempt record, validate
the recipe and capacity, and check the provider schema and image support.
On a lost response reconcile in the original target by recorded ID and attempt.
Never retry or switch providers on uncertainty. Verify job results against the
tree, stop on timeout, remove only the verified resource, and record confirmed
cleanup and actual cost. No part of this preview changes place or enables hosted
execution. See [Fly](https://docs.fly.io/api/machines) and
[Railway](https://docs.railway.com/integrations/api/manage-services).
