# Local configured-host launcher

`sv-local` starts a local single-voter cluster by default. It uses
Python 3.11+ and the standard library. Supply the paths of the official
`sv-node` and `sv-admin` binaries. The launcher runs these binaries
as foreground child processes on Linux. A single voter provides local
persistence and recovery, but no machine-failure availability.

Run from this public checkout without installing anything:

```sh
python3 tools/sv-local/cli.py --help
PYTHONPATH=tools/sv-local python3 -m unittest discover -s tools/sv-local/tests -v
```

Alternatively install this directory with `pip install ./tools/sv-local`
and invoke `sv-local`. Applications may import `sv_local` instead of
copying its process management. With a source checkout, add this directory to
`PYTHONPATH`; do not copy the SDK into an application.

## Artifact selection and initialization

For a release bundle, use the local JSON profiles in `examples/profiles/` and follow its `README.md`. RC1 kept these profiles under `profiles/`.
The profiles point to the shared `statevec.release-manifest` in
`artifacts.json`. The launcher checks the native target, SDK revision and
file digests, and resolves asset paths relative to the bundle. A shipped
profile with no genesis hash gets a fresh one on `init`; reopen retains the
generated Node configs. Use `--store-path` for the provisioned Core store,
`--projector-config` for the application's history configuration and
`--base-port` to override the profile's port range.

For explicit local builds, record the binary paths below before `init`.

`artifacts OUTPUT --node PATH --admin PATH --host-revision SHA --sdk-revision SHA
[--file projector=PATH]` records absolute paths and SHA256 hashes
of explicitly supplied files. Other application labels are allowed. OUTPUT must
not exist. All files and revisions are operator inputs: a manifest is not build
provenance or release qualification. This tool downloads nothing, builds nothing
and does not imply official releases are available. Keep the matched host/SDK
pair and the application's plugin build fixed together.

For example, select the two host binaries explicitly:

```sh
sv-local artifacts artifacts.json \
  --node /absolute/path/to/sv-node \
  --admin /absolute/path/to/sv-admin \
  --host-revision "$HOST_REV" --sdk-revision "$SDK_REV"
```

Both revision variables must contain full, lowercase, 40-character Git SHAs.
The saved paths select the binaries for all subsequent `run` commands.

Prepare the Core package store with the matching host's `sv-package`:

```sh
/absolute/path/to/sv-package provision /absolute/path/to/materials core.svtar
/absolute/path/to/sv-package bind /absolute/path/to/materials V0 PACKAGE_DIGEST x86_64-unknown-linux-gnu
```

Replace `V0` and `PACKAGE_DIGEST` with the values from the provision result,
and the target with the host's own (`aarch64-unknown-linux-gnu` on aarch64).
The Core package contains its configuration and artifact. The launcher passes
the store selection to Node; Node checks and loads it. Store provisioning and
binding remain explicit operations, separate from startup and reopen.

`init PROFILE ROOT` reads a JSON object with `format_type`, `format_version`, `artifacts` (manifest
path), `base_port`, `node` (shared official Node configuration), `core` and an
optional `learners`, `projector`, `spares` and `per_peer`. The CLI resolves
profile paths from the directory containing PROFILE.
Omitting `node.initial_voters` selects `[1]`; omitting `learners` selects
no learners. Its only node is the leader, so with one voter and no learners
the launcher also enables direct client reads there, leader reads included
(`"serve_client_reads": "always"`), unless the profile's
`node` sets `serve_client_reads` itself. Every other topology keeps Node's default,
client reads off; enable them explicitly where wanted. Each `init` starts a
new history: it generates that history's `genesis_config_hash` and stores it
in `deployment.json` and every node file, so restarts and spares reuse it.
A profile whose `node` sets `genesis_config_hash` is refused, since a
rebuilt cluster with an old hash would take the old cluster's identity.
This single-voter profile is the default local setup:

```json
{
  "format_type": "statevec.local-profile",
  "format_version": 1,
  "artifacts": "artifacts.json",
  "base_port": 24100,
  "node": {
    "cluster_name": "application-demo",
    "execution_mode": "cross_check",
    "raft_tick_ms": 10,
    "wal_retention": "after_checkpoint",
    "checkpoint_every_entries": 1000,
    "checkpoint_min_hold_ms": 3600000
  },
  "core": {
    "package_store_dir": "materials",
    "initial_core_version": "REPLACE_WITH_0x_V0_FROM_PROVISION"
  }
}
```

Replace both placeholders with the application's actual values. The Core
declaration also accepts Node's optional `max_load_attempts` and
`max_artifact_bytes` limits. Old Core `artifact/path/sha256/config_path` fields
are rejected; update the profile explicitly to use its provisioned store.
The Python `initialize` API requires an absolute `package_store_dir`; the CLI resolves
relative paths against PROFILE.

The TCP launcher assigns four consecutive loopback ports per peer. For slot
`s`, ingress is `base_port + 4*s`, Raft is `+1`, snapshot is `+2`, and admin
is `+3`. The slot order is voters, learners, then spares. Each node file
states its own `member_role` and listen addresses and names the shared
`peer-routes.json` (`statevec.peer-routes`, `routes_version` 1), which routes
every slot. Validate
`1024 <= base_port` and `base_port + 4*N - 1 <= 65535` before creating files.
The generated `deployment.json` uses `statevec.deployment` and version 1.
Its `port` field is the base. `run` checks the format and version before
starting a child.
The launcher supplies the per-node admin fields; shared templates cannot set
them. It also gives each peer its own `checkpoint_dir`, the sibling
`checkpoints-<peer>` of its `root-<peer>` data root; a template that sets
`checkpoint_dir` is refused, since one value would be shared by every peer.
Both roots share the local filesystem, which does not qualify installed I/O
behavior. Metrics is optional and separate from this four-port layout.

`init` fixes the slots and their ports; `run` never edits the routes document.
To change a route after `init`, write `peer-routes.json` with
`routes_version` one higher and run `sv-admin --admin-addr ADDR
reload-peer-routes` on every running node. The reply lists the added,
changed and removed peer IDs. A lower version, or the same version with
different content, is refused with exit 4 and changes nothing. A stopped
node reads the current file when it starts. Routes never admit a member.

Explicit multi-peer profiles remain available, with at most 32 provisioned
IDs, spares included. The profile's top-level `learners` lists the members
the launcher starts with the `learner` role and admits; it is not written to
any node file. Every node file carries the same `initial_voters` and states
only its own `member_role` (`voter` for initial voters, `learner` for the
listed learners). A `node` template that still sets `learner_only_peers` or
`peers` is refused before any file is written: both fields were removed.

Provision unstarted members with the optional `spares` object (Python
`initialize(..., spares=...)`): `{"voter": [IDS], "learner": [IDS]}`, by member
role, the groups `sv-admin remaining-spares` reports. The routes document lists
each spare with its slot's Raft and snapshot addresses; `voter` spares get
`member_role: voter` and `learner` spares `learner`. Each spare also gets its
roots and a Node config (learner spares with the projector binding), and
`deployment.json` records it under `spares`. `run` never starts or admits a
spare: start it and admit it with the membership procedure when it is needed.
A Projector requires a learner. To start one with the profile, list it in
`learners` and use `operator_cleanup` WAL retention. Supply a shared
`projector` object with `artifact`, `target`, `id`, `projector_id` and
`recovery_mode`. The artifact path and digest come from the manifest. Its
optional `config_path` provides the default application config for all
attached learners.

### Per-peer Projector configuration and metrics

`per_peer` is an optional map keyed by provisioned peer ID. Learners can
override `projector_config_path`, and every peer can set
`metrics_listen_addr`. For two started history learners, the relevant
profile fields look like this on an x86-64 Linux host.

```json
{
  "learners": [4, 5],
  "projector": {
    "artifact": "history",
    "target": "x86_64-unknown-linux-gnu",
    "id": "history",
    "projector_id": "application-history",
    "recovery_mode": "continuous-history"
  },
  "per_peer": {
    "4": {"projector_config_path": "history-4/config.json", "metrics_listen_addr": "127.0.0.1:9464"},
    "5": {"projector_config_path": "history-5/config.json", "metrics_listen_addr": "127.0.0.1:9465"}
  }
}
```

The Python `initialize(..., per_peer=...)` API accepts integer peer IDs
or their decimal strings. It takes absolute application config paths when
called without a profile. Each started Projector needs a distinct resolved
config path. Keep the same logical `projector_id` and configure independent
application state and offset stores in those files. Two config files can
still name the same store. The SDK's `FileOffsetStore::open` acquires a
sidecar writer lock and reports `OffsetStoreError::WriterInUse` to a second
writer on that offset path. Custom stores and sinks enforce their own
writer policy.

For a single started Projector, `--projector-config` supplies its application
config path. With multiple started Projectors, assign the paths in the
profile. An unassigned cold replacement learner can share the default
`projector.config_path` for exclusive use. Give it its own config and store
before starting it alongside the original learner.

For a profile that starts two or more members, move a scalar
`node.metrics_listen_addr` into `per_peer` and give each enabled listener
its own endpoint. With a single started member, a scalar configures that
member alone. Use one of the scalar or per-peer forms. Unassigned peers have
metrics disabled. The launcher checks the enabled endpoints against each
other and the four-port slots of all provisioned peers, including cold
spares.

A profile `node.service_log` object is copied into every member's
configuration, with its `dir` expanded to `<dir>/<history>/peer-<id>/` per
member, so each member writes, rotates and prunes its own `node.log`.
`<history>` is the first 16 hex digits of the deployment's generated
`genesis_config_hash`: two deployments made from one profile, running
together or one after the other, never share a file. A relative `dir`
resolves against the profile's directory; the Python API without a profile
takes an absolute one. `per_peer` has no log field: the expansion already
keeps the directories distinct. Without a `dir`, each member logs to its
`node-<id>.log` beside the deployment, as before.

Node validates the complete configuration and decides admission and recovery.
If `sv-local` reports a proposal receipt write failure, retain its output.
The printed `sv-admin add-member` command includes the original intent
and the complete report as `--recover-receipt`. Repair the intent directory
and use the current leader's address and peer ID when running this command.
The receipt can be restored while the deployment is stopped. A
`leader_unavailable` result means the local write succeeded and the
command reached its first live check. Resolve any local file error before
`sv-local run ROOT existing`. Keep the original intent file. If the
admission process itself times out, retain the reported intent path and
reconcile the same intent on the current leader.
Before adding a configured learner, the launcher derives the expected cluster
and receiving peer from local Node inspection and passes them to the admin
command. It never learns the intended identity from an answering TCP endpoint.
`init` only creates deployment files. It does not execute `InitializeCore`.
ROOT must not exist. A physical initialization failure may leave a partial new
directory; it is retained, never deleted or automatically reused.

Use a new deployment root for this format. `existing` reopens a deployment
written in the same format. Shared-host isolation for loopback admin uses
deployment controls such as a network namespace.

A deployment made before checkpoint roots existed cannot be reopened. Node
refuses a data root that still holds `checkpoints/`, and an existing root
never gains the checkpoint root's binding marker; moving the files does not
help. Create a new deployment with `init` and fresh roots, as the paired
host repository's `docs/cluster-next/deployment.md` describes.

## Run and stop

```sh
sv-local init profile.json /absolute/path/cluster
sv-local run /absolute/path/cluster fresh
# After stopping, reopen the exact same files:
sv-local run /absolute/path/cluster existing
```

With learners configured, the launcher starts each candidate before requesting
admission. Only an initial voter creates the history with plain `fresh`: on a
`fresh` run the launcher saves the record the first voter's root exports
(`sv-node export-genesis`) as `genesis.record` in the deployment directory, and
starts each learner with `fresh --genesis-record` on it. A spare joins the same
way. The launcher reads the join request ID from that node's local root using
`sv-node inspect --root`. It supplies the provisioned ID and the candidate
admin address to `sv-admin add-member`. Each learner has an operator intent
at `member-PEER.svmi` in the deployment directory. Retain it across restarts
and leader changes. Startup completes after the leader confirms the same peer
and join request ID. Local learners are admitted in ascending ID order above
the highest initial voter. Allocate unused spares above all started members.

After the node becomes leader, initialize the Core explicitly from another
terminal with the same admin binary. Read the generated node configuration's
`admin_listen_addr`; replace the illustrative port 7401 below
with its actual port. The launcher assigns a dedicated loopback admin port
per node, separate from ingress and both peer transports.

```sh
cat > /absolute/path/prepared-members.json <<'JSON'
{"format_type":"statevec.members","format_version":1,"members":[{"peer_id":"1","admin_addr":"127.0.0.1:7401"}]}
JSON
/absolute/path/to/sv-admin --admin-addr 127.0.0.1:7401 \
  query-active-core
```

For this single-node profile, verify `local.package.core_version` equals
`lifecycle.initial_version` in the answer and copy its
`local.package.package_digest` as `V0_PACKAGE_DIGEST` below. Multi-member
profiles must list every applied voter and learner's admin address and prepare the
same V0 package on each before submitting.

```sh
/absolute/path/to/sv-admin --admin-addr 127.0.0.1:7401 \
  create-lifecycle-intent --intent /absolute/path/initialize.svi0 --initialize-core
/absolute/path/to/sv-admin --admin-addr 127.0.0.1:7401 \
  submit-lifecycle --intent /absolute/path/initialize.svi0 \
  --prepared-members /absolute/path/prepared-members.json \
  --package-digest V0_PACKAGE_DIGEST
```

Keep the intent file. Follow the [admin guide](../../docs/user-guide/administration.md)
to reconcile an unknown result. `existing` reuses the data root and does not
create another initialization intent. Process startup alone does not establish
that the Core or application is ready.

Voters start first. Learners are admitted through the official admin CLI and
start after applied membership includes them. Proposal acceptance is not applied
membership. Unknown/missing/malformed write replies never authorize another
proposal; an in-process unknown result is followed only by membership queries.
After interruption or a failed run, reconcile membership before starting again.
Explicit transient non-admission can be retried; permanent refusals stop startup.
No journal, root, offset or checkpoint is reset. There is no automatic restart.

The foreground launcher owns and reaps its direct child processes on partial
startup, failure, Ctrl-C, SIGTERM and SIGHUP. A five-second stop budget escalates
to SIGKILL and reports failure; it is never called graceful retirement. Startup
signals latch stop rather than raising inside physical process construction:
an accepted child is registered before cleanup, and the next checked spawn is
refused. Application startup/service loops must call `check()` at bounded
intervals (the built-in admin calls are bounded); stop does not interrupt
arbitrary blocking application code. Node startup may wait for an already
accepted blocking construction. SIGKILL of the
launcher itself cannot guarantee child cleanup; service managers should use
process-group/cgroup containment. Node must exit zero. Applications can explicitly
permit SIGTERM exit for their own non-Node processes through `spawn`.

Application code may subclass `Deployment` to add its services and readiness
after `super().start(mode)`, using `spawn`/`adopt_child` for the same teardown.
Business initialization, REST/WS routes, credentials, market feeds and trade
smoke workloads stay in the application. Child startup is not application-ready.

## Cluster status

`status` prints one read-only table of every member, from the same public
admin reads an operator would run by hand:

```sh
sv-local status /absolute/path/cluster            # a local deployment root
sv-local status /absolute/path/cluster --watch    # redraw every 5 s
sv-local status --members-file /absolute/members.json --admin /absolute/path/to/sv-admin
```

```text
Node       Role         Term  Raft index       tx_seq  tx_chain_hash             Uptime    CPU  Memory (RSS)  Page memory        Checkpoint
---------  -----------  ----  ----------  -----------  ------------------------  ------  -----  ------------  -----------------  ----------
voter-1    leader          1   1,540,510  144,145,408  531d31…a31ec7 @1,540,510  7h 27m  16.0%       1.5 GiB  735 MiB / 2.0 GiB  #1,442,888
learner-4  learner         1   1,540,510  144,145,408  531d31…a31ec7 @1,540,510  1h 52m  30.0%       4.9 GiB  735 MiB / 2.0 GiB  #1,370,777
peer-5     unreachable     —           —            —  —                              —      —             —  —                           —
```

- **Members.** A root lists its started voters and learners and reads each
  admin address from its Node config; spares are not shown. Any other
  cluster is named by the `statevec.members` file that `check-restart`,
  `transfer-leader` and `cleanup-wal --members-file` read, with the
  `sv-admin` binary to use.
- **Per member.** `query-membership` gives the role, term, applied index,
  tx_seq and `tx_chain_hash`, all from one answer, so the hash is shown
  with the index it belongs to; members at the same index hold the same
  hash. The `memory` and `checkpoint` observation groups give the engine's
  allocated page memory and the selected checkpoint's Raft index. Members are read in
  parallel, each read bounded by 500 ms, and nothing is retried.
- **Unreachable.** A member that does not answer `query-membership`, or
  answers as another peer, stays in the table as `unreachable`. A group that
  does not answer leaves its columns as `—`.
- **Process columns.** With a root, uptime, CPU (percent of one core) and
  resident memory come from this host's `/proc`, for the `sv-node` process
  started with that member's config path, or otherwise the only one given a
  config of that file name (a copy inside a container). A members file
  names no config, so those columns show `—`.
- **Scope.** The table is for people; scripts read `sv-admin` JSON. It
  compares nothing with a threshold and does not certify quorum or
  consistency. Each member is read at a slightly different moment, so
  indexes can differ by a few entries on a busy cluster.
