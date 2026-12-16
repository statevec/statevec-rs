# Install a StateVec cluster on Linux

Download the installation archive for the member host's architecture from this
version's release page. Ubuntu 24.04, Debian 13 and CentOS Stream 10 support
x86-64 and ARM64. Follow the archive README to verify its manifest signature
and files. Run the following commands from the verified installation directory.
Install `jq` on the operator host for manifest checks and guide commands that
read JSON. The Node service itself can run without it.

Qualification archives can lack `artifacts.json.sig` and `RELEASE-NOTES.md`.
Use the approved, signed release download and its published notes for an
installation. In the public manifest, `files` is the inventory to verify.
The staged RC2 inventory has 36 files.
Split debug symbols are separate artifacts. Build environment entries such
as `RUSTC_WRAPPER` record provenance and are not installation settings.

## Prepare the hosts

Use three voting members. Mount the prepared WAL/data and checkpoint
filesystems at `/var/lib/statevec` and `/var/lib/statevec-checkpoints`. Use
distinct filesystems with `noatime` on both. Each is XFS, or ext4 with the
`extent` feature and without `fast_commit`: after a power cut, the kernel can
refuse to mount an ext4 filesystem that has it. Create an ext4 filesystem with
`mkfs.ext4 -O ^fast_commit`. To turn the feature off on an existing one, stop
the Node, unmount it, run `e2fsck -f -p DEVICE` and
`tune2fs -O ^fast_commit DEVICE`, and mount it again; the files are kept. Use separate backing devices and an enterprise SSD with
power-loss protection for WAL. Confirm the devices behind the configured
roots with `findmnt --target ROOT` and `lsblk`. The mount helper checks the
filesystems and mount options. Synchronize clocks and provide persistent
logs. On CentOS Stream use enforcing SELinux and restore the distribution's file
labels after installation. Provide the application's verified Core package for
the member architecture and its initial Core version.

Install the service account once and install the matching binaries on each voter:

```sh
sudo useradd --system --home-dir /var/lib/statevec --no-create-home --shell /usr/sbin/nologin statevec
sudo install -d /opt/statevec/bin /opt/statevec/libexec
sudo install -m 0755 bin/sv-node bin/sv-admin bin/sv-package /opt/statevec/bin/
sudo install -m 0755 linux/check-node-mounts linux/check-node-limits /opt/statevec/libexec/
sudo /opt/statevec/libexec/check-node-mounts
sudo install -m 0644 linux/sv-node@.service linux/sv-network.service /etc/systemd/system/
sudo install -d /etc/systemd/system/sv-node@.service.d
sudo install -m 0644 linux/sv-node-network.conf /etc/systemd/system/sv-node@.service.d/network.conf
```

## Configure the members

Copy the files from `examples/profiles/three-voters/` to a writable working
directory. The `projector-learner` profile also supplies the route, configuration
and membership examples for an optional learner. Give each voter its own peer
ID, literal IP addresses, log, data and checkpoint directories. Fill in the same
unique genesis hash, initial voter IDs and application Core version on all three.
Keep each member's configuration and route file together, for example at
`/etc/statevec/PEER/node.json` and `/etc/statevec/PEER/peer-routes.json`.
Set the Node's `peer_routes` to its file's absolute path and make both files
readable by the service account. `/etc/statevec/peer-routes.json` is a sample
path. Use distinct files for independent deployments sharing a host so that
installing one deployment's table cannot replace another's. Within one
deployment, distribute the same complete table and `routes_version` to every
member, with literal Raft and snapshot endpoints. Each member's own row must
match its listeners. Keep the operator's members file consistent with the
configured Admin endpoints. Install and
[reload routes](administration.md#reload-peer-routes) on every running member
before admitting a new peer.

Replace `REPLACE_WITH_0x_…` placeholders in Node JSON with `0x` followed by
exactly 64 hex digits. This includes `genesis_config_hash`,
`core_plugin.initial_core_version` and `projector_plugin.sha256`. The local
profile's `core.initial_core_version` takes the same prefix. `sv-package`
and `sha256sum` print bare hex. Add the prefix when copying these values to
the specified JSON fields. For Admin and package CLI arguments, pass the
bare hex required by that argument, for example a 64-digit package digest
or a 32-digit join request ID.

Create the data, checkpoint, log and material-store directories at the paths
declared in each configuration, owned by `statevec`. Verify the application
package with `sv-package verify`, then run `sv-package provision STORE PACKAGE`
and `sv-package bind STORE CORE_VERSION PACKAGE_DIGEST TARGET` as that account.
Use the verified package digest, version and native target on each member.

Set the peer, operator and application addresses in a copy of
`examples/config/member-network.nft`. Review it with the host firewall
administrator and check it with `nft --check --file FILE` before installing it
at `/etc/statevec-network.nft`. Enable the network service before listeners open:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now sv-network.service
sudo -u statevec /opt/statevec/bin/sv-node inspect --deployment /etc/statevec/peer-1/node.json
```

## Bootstrap and reopen

Before a manual start, run `sudo -u statevec /opt/statevec/libexec/check-node-limits`.
The systemd unit runs the same check in the service's environment. The minimum
soft limits are 1,024 open files and 64 processes per user. A limited cgroup
also needs 64 task slots for Node. If startup is refused, read the actual limit
in the unit journal and adjust `LimitNOFILE`, `LimitNPROC` or the relevant
`TasksMax` before retrying. Size the limits for the workload and any other
members that share the service account or cgroup.

For each **initial voter with empty roots**, run `sv-node fresh --deployment
/etc/statevec/PEER/node.json` as the service account in a supervised session.
The template starts with a loopback admin endpoint. Stop the fresh process
cleanly before installing the final, firewalled admin address and handing the
same roots to `sv-node@PEER.service`. The service opens existing roots.
Use the [learner procedure](projectors.md#install-and-admit-a-projector-learner)
for a member that joins an existing history. The plain `fresh --deployment`
and `inspect --deployment` examples above are for initial voter files.
Preserve the original roots when recovering a member.

On the operator host install the matching `sv-admin`, save the members file
and create a durable, writable directory for lifecycle intents. Use
`query-membership` and `query-active-core` to check the cluster identity,
leader, initial version and package across the voters. Initialize via the
leader with one saved lifecycle intent. Use the application's initialization
input and the verified package digest. Reconcile an unknown result using the
same intent. See the [administration guide](administration.md) for the commands
and the [writer guide](cluster-client.md) for application traffic.

## Run a local trial

Get the [matching SDK tag](README.md#obtain-and-verify-the-sdk), including
`tools/sv-local`. Copy `examples/profiles/single-voter.json` or
`examples/profiles/three-voters.json` from the verified Node bundle. Set
`artifacts` to the absolute path of its `artifacts.json`, set
`core.initial_core_version` to the provisioned version, and supply the
absolute path to the provisioned and bound Core store. The local profile key
is `core.package_store_dir`. In an installed Node configuration the key is
`core_plugin.package_store_dir`.

```sh
python3 "$SDK/tools/sv-local/cli.py" init "$PROFILE" "$LOCAL_ROOT" --store-path "$CORE_STORE"
python3 "$SDK/tools/sv-local/cli.py" run "$LOCAL_ROOT" fresh
# For later starts, use the same root and the existing mode.
python3 "$SDK/tools/sv-local/cli.py" run "$LOCAL_ROOT" existing
```

Use a new `LOCAL_ROOT` for the first run and initialize the application Core
through Admin after bootstrap. Stop the running members before reopening.
The local launcher places data and checkpoints on the same filesystem.
Use the installed layout above when deploying services.

## Rebuild a shadow cluster from an upstream log

Use a new deployment when you need to replay and compare business outcomes
without reopening the original history.

1. Record the first upstream position, comparison watermark and expected
   business results. Keep the original upstream records, writer journals and
   Projector store.
2. Use separate routes and ports, empty member roots, a new
   `genesis_config_hash`, and the chosen Core package and stream count.
   Bootstrap and initialize the new cluster. If you need continuous history,
   [admit the Projector learner](projectors.md#install-and-admit-a-projector-learner)
   while the prefix from genesis is retained. Use a new consumer store.
3. Verify that the old writer cannot connect to the shadow voters and that
   the shadow writer can. Use the shadow deployment's cluster, genesis and
   lineage identities and a fresh writer journal. Replay upstream input on
   its allocated business stream. Preserve old journal batches with their
   original identity.
4. Pause the shadow replay at the watermark. Record its applied transaction
   sequence and Raft index. Compare business values and ordered effects
   against the expected result. When using a Projector, wait for its durable
   offset to reach the replay index before comparing. The two histories have
   independent Raft bindings, timestamps and consumer offsets.
