"""Single-machine foreground processes; Node remains the recovery authority."""
import copy
import dataclasses
import json
import ipaddress
import pathlib
import re
import secrets
import shlex
import signal
import subprocess
import time

from .files import ENVELOPE, _label, check_envelope, checked_artifacts, read, write

DEPLOYMENT_FORMAT = "statevec.deployment"
NODE_CONFIG_FORMAT = "statevec.node-config"
PEER_ROUTES_FORMAT = "statevec.peer-routes"
NODE_INSPECT_FORMAT = "statevec.inspect"
MEMBER_ROOT_FORMAT = "statevec.member-root"
CONFIG_VERSION = 1
# One local deployment provisions at most 32 members and spares (Node's
# member cap counts members present at once).
MAX_PEERS = 32
LOOPBACK = ipaddress.IPv4Address("127.0.0.1")


def _peer_ids(values):
    if not isinstance(values, list) or any(type(x) is not int or not 0 < x < 2**64 for x in values):
        raise ValueError("peer IDs must be nonzero u64 integers")
    return values


def _spares(value):
    """Provisioned but unstarted IDs by member role: (voter, learner), both possibly empty."""
    if value is None:
        return [], []
    if not isinstance(value, dict) or value.keys() - {"voter", "learner"}:
        raise ValueError("spares has only voter and learner ID lists")
    return _peer_ids(value.get("voter", [])), _peer_ids(value.get("learner", []))


def _port_range(base_port, peers):
    if type(base_port) is not int or not 1 <= peers <= MAX_PEERS or not 1024 <= base_port <= 65536 - peers*4:
        raise ValueError("local peer port range exceeds 1024..=65535")
    return range(base_port, base_port + peers*4)


def _peer_overrides(per_peer, ids, projector_peers):
    if per_peer is None:
        return {}
    if not isinstance(per_peer, dict):
        raise ValueError("per_peer must be an object keyed by provisioned peer ID")
    by_text = {str(peer): peer for peer in ids}
    overrides = {}
    for key, fields in per_peer.items():
        peer = key if type(key) is int else by_text.get(key)
        if peer not in ids:
            raise ValueError(f"per_peer names an unknown peer ID {key!r}")
        if peer in overrides:
            raise ValueError(f"duplicate per_peer override for peer {peer}")
        if not isinstance(fields, dict) or fields.keys() - {"projector_config_path", "metrics_listen_addr"}:
            raise ValueError(f"invalid per_peer fields for peer {peer}")
        if "projector_config_path" in fields and peer not in projector_peers:
            raise ValueError(f"projector_config_path for peer {peer} requires a learner with a projector")
        overrides[peer] = fields
    return overrides


def _metrics_endpoint(value):
    if not isinstance(value, str):
        raise ValueError("metrics_listen_addr must be a numeric socket address")
    host, _, port_text = value.rpartition(":")
    port = int(port_text) if port_text.isascii() and port_text.isdecimal() else 0
    if not 0 < port <= 65535:
        raise ValueError(f"metrics_listen_addr requires a fixed TCP port in 1..=65535, got {value!r}")
    if host.startswith("[") and host.endswith("]"):
        address = ipaddress.IPv6Address(host[1:-1])
        scope = address.scope_id
        if scope is not None and (not scope.isascii() or not scope.isdecimal() or int(scope) >= 2**32):
            raise ValueError(f"invalid IPv6 scope in metrics_listen_addr {value!r}")
        address = address.ipv4_mapped or ipaddress.IPv6Address(int(address))
    else:
        address = ipaddress.IPv4Address(host)
    return address, port


def _overlap(left, right):
    address, port = left
    other, other_port = right
    # Match Node's listener rule. A dual-stack IPv6 wildcard covers both families.
    return port == other_port and (
        address == other
        or (address.is_unspecified and (address.version == 6 or other.version == 4))
        or (other.is_unspecified and (other.version == 6 or address.version == 4))
    )


def _metrics_listeners(scalar, overrides, members, ports):
    configured = {peer: fields["metrics_listen_addr"] for peer, fields in overrides.items()
                  if "metrics_listen_addr" in fields}
    if scalar is not None:
        if configured:
            raise ValueError("node.metrics_listen_addr and per_peer metrics are mutually exclusive")
        if len(members) > 1:
            raise ValueError("move node.metrics_listen_addr into per_peer for a multi-member profile")
        configured[members[0]] = scalar
    listeners = {}
    checked = {}
    for peer, value in configured.items():
        if value is None:
            continue
        endpoint = _metrics_endpoint(value)
        port = endpoint[1]
        if port in ports and _overlap(endpoint, (LOOPBACK, port)):
            raise ValueError(f"metrics endpoint for peer {peer} overlaps the local peer port range")
        for other_peer, other in checked.items():
            if _overlap(endpoint, other):
                raise ValueError(f"metrics endpoint for peer {peer} overlaps peer {other_peer}'s metrics endpoint")
        checked[peer] = endpoint
        listeners[peer] = value
    return listeners


# The node configuration's log objects; each `dir` is expanded per peer.
LOG_OBJECTS = ("service_log", "core_debug_log", "projector_log")


def _log_settings(settings, name, profile_dir):
    """A profile log object, with its dir resolved; the dir is expanded per peer later."""
    if settings is None:
        return None
    if not isinstance(settings, dict):
        raise ValueError(f"{name} must be an object")
    settings = dict(settings)
    if "dir" in settings:
        path = settings["dir"]
        if not isinstance(path, str) or not path:
            raise ValueError(f"{name}.dir must name a directory")
        path = pathlib.Path(path)
        if profile_dir is not None:
            path = (profile_dir / path).resolve()
        elif not path.is_absolute():
            raise ValueError(f"{name}.dir must be absolute")
        settings["dir"] = path
    return settings


def _history_label(genesis_config_hash):
    """The log directory of one history: a reused profile never mixes two."""
    return genesis_config_hash[2:18]


def _peer_log(settings, history, peer):
    """One member's copy: every member writes under its history's own peer-ID directory."""
    if settings is None:
        return None
    if "dir" not in settings:
        return dict(settings)
    return dict(settings, dir=str(settings["dir"] / history / f"peer-{peer}"))


def _application_config(path, profile_dir):
    if not path:
        raise ValueError("Projector config_path is required for every attached learner")
    try:
        path = pathlib.Path(path)
    except TypeError as error:
        raise ValueError("Projector configuration must name a path") from error
    if profile_dir is not None:
        return str((profile_dir / path).resolve())
    if not path.is_absolute():
        raise ValueError("plugin config_path must be absolute")
    return str(path)


def initialize(root, artifacts, node, base_port, core, projector=None, *, learners=None, sdk_revision=None,
               profile=None, spares=None, per_peer=None):
    """Write new local Node configs; plugin config bytes remain application-owned.

    core is the Node package_store_dir/initial_core_version declaration. The optional
    projector contains artifact (manifest label), target and a default config_path.
    The optional per_peer map can override projector_config_path for a learner
    and set metrics_listen_addr for any provisioned ID. Node validates its own
    complete configuration on launch; this helper never repairs roots.

    The optional learners list names the members the launcher starts with the
    learner role and admits; each Node config states only its own member_role
    and listeners. Every config names one shared statevec.peer-routes document.

    The optional spares object provisions unstarted IDs: voter and learner
    lists, by member role. Each spare gets a route, its port slot after the
    members, roots and a Node config (learner spares with the learner
    role and the projector), but is never started or admitted here; a later
    membership change admits it.
    """
    spec = checked_artifacts(artifacts, sdk_revision=sdk_revision, profile=profile)
    root = pathlib.Path(root).resolve()
    node = copy.deepcopy(node)
    profile_dir = pathlib.Path(profile).resolve().parent if profile is not None else None
    # One profile serves every member, and may serve another deployment: a
    # shared log directory would have every member, and every history, write,
    # rotate and prune the same files.
    logs = {name: _log_settings(node.pop(name, None), name, profile_dir) for name in LOG_OBJECTS}
    # Each init starts a new history. Its genesis_config_hash is generated
    # here, never taken from the profile: a profile reused for a rebuild would
    # otherwise give the rebuilt cluster the old cluster's identity, so an old
    # intent could pass the new cluster's identity checks.
    if "genesis_config_hash" in node:
        raise ValueError("genesis_config_hash is generated for each new history; remove it from the node template")
    genesis_config_hash = "0x" + secrets.token_hex(32)
    node["genesis_config_hash"] = genesis_config_hash
    node.setdefault("initial_voters", [1])
    voters = _peer_ids(node["initial_voters"])
    learners = _peer_ids([] if learners is None else learners)
    spare_voters, spare_learners = _spares(spares)
    members = voters + learners
    ids = members + spare_voters + spare_learners
    if not voters or len(ids) > MAX_PEERS or len(set(ids)) != len(ids):
        raise ValueError(f"require voters and at most {MAX_PEERS} distinct local peers, spares included")
    if any(peer <= max(voters) for peer in learners) or any(
            peer <= max(members) for peer in spare_voters + spare_learners):
        raise ValueError("learners must be above the initial voters and unused spares above the started members")
    # The single-voter profile is a small local application: its only node is
    # the leader, so it serves direct client reads there unless told otherwise.
    # Every other topology keeps Node's default, client reads off.
    if len(voters) == 1 and not learners:
        node.setdefault("serve_client_reads", "always")
    ports = _port_range(base_port, len(ids))
    learner_ids = learners + spare_learners
    overrides = _peer_overrides(per_peer, ids, learner_ids if projector is not None else [])
    metrics = _metrics_listeners(node.pop("metrics_listen_addr", None), overrides, members, ports)
    reserved = {"peer_id", "member_role", "data_dir", "checkpoint_dir", "client_listen_addr", "raft_listen_addr",
                "snapshot_listen_addr", "peer_routes", "admin_socket_path", "admin_listen_addr", "core_plugin",
                "projector_plugin"}
    if reserved & node.keys():
        raise ValueError("node template contains per-node fields")
    if {"peers", "learner_only_peers"} & node.keys():
        raise ValueError("peers and learner_only_peers were removed; list learners in the profile's learners")

    core_binding = dict(core)
    required = {"package_store_dir", "initial_core_version"}
    allowed = required | {"max_load_attempts", "max_artifact_bytes"}
    if not required <= core_binding.keys() or core_binding.keys() - allowed:
        raise ValueError("core requires package_store_dir and initial_core_version; legacy artifact bindings are unsupported")
    if not pathlib.Path(core_binding["package_store_dir"]).is_absolute():
        raise ValueError("core package_store_dir must be absolute")

    projectors = {}
    if projector is not None:
        if not learner_ids:
            raise ValueError("a projector needs a learner")
        binding = dict(projector)
        artifact = spec["files"][binding.pop("artifact")]
        default_path = binding.pop("config_path", None)
        for peer in learner_ids:
            path = overrides.get(peer, {}).get("projector_config_path", default_path)
            projectors[peer] = dict(binding, path=artifact["path"], sha256="0x" + artifact["sha256"],
                                    config_path=_application_config(path, profile_dir))
        started_paths = {pathlib.Path(projectors[peer]["config_path"]).resolve() for peer in learners}
        if len(started_paths) != len(learners):
            raise ValueError("started learners require distinct Projector application config paths")
    routes = [{"peer_id": peer, "raft_addr": f"127.0.0.1:{base_port+slot*4+1}",
               "snapshot_addr": f"127.0.0.1:{base_port+slot*4+2}"} for slot, peer in enumerate(ids)]
    # No mkdir, socket or existing-root write precedes validation above. A later
    # physical write failure leaves a partial new directory for operator inspection.
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    write(root / "artifacts.json", spec)
    # The deployment keeps the history's hash; restarts and spares reuse it.
    deployment = {"format_type": DEPLOYMENT_FORMAT, "format_version": CONFIG_VERSION, "port": base_port,
                  "genesis_config_hash": genesis_config_hash, "voters": voters, "learners": learners}
    if spare_voters or spare_learners:
        deployment["spares"] = {"voter": spare_voters, "learner": spare_learners}
    write(root / "deployment.json", deployment)
    # One routes document for every member; reload-peer-routes rereads it.
    write(root / "peer-routes.json", {"format_type": PEER_ROUTES_FORMAT, "format_version": CONFIG_VERSION,
                                      "routes_version": 1, "routes": routes})
    for slot, peer in enumerate(ids):
        # Each member's checkpoint root is its own sibling of its data root,
        # never inside it; locally both may share one filesystem.
        (root / f"root-{peer}").mkdir(mode=0o700)
        (root / f"checkpoints-{peer}").mkdir(mode=0o700)
        learner = peer in learner_ids
        config = dict(node, format_type=NODE_CONFIG_FORMAT, format_version=CONFIG_VERSION, peer_id=peer,
            member_role="learner" if learner else "voter",
            data_dir=str(root / f"root-{peer}"), checkpoint_dir=str(root / f"checkpoints-{peer}"),
            client_listen_addr=f"127.0.0.1:{base_port+slot*4}",
            raft_listen_addr=routes[slot]["raft_addr"], snapshot_listen_addr=routes[slot]["snapshot_addr"],
            peer_routes=str(root / "peer-routes.json"),
            admin_listen_addr=f"127.0.0.1:{base_port+slot*4+3}", core_plugin=core_binding,
            projector_plugin=projectors.get(peer))
        if peer in metrics:
            config["metrics_listen_addr"] = metrics[peer]
        for name, settings in logs.items():
            if settings is not None:
                config[name] = _peer_log(settings, _history_label(genesis_config_hash), peer)
        # The envelope leads the document.
        config = {key: config.pop(key) for key in ENVELOPE} | config
        write(root / f"node-{peer}.json", config)


@dataclasses.dataclass
class Child:
    name: str
    process: subprocess.Popen
    signal_exit_ok: bool = False


class Deployment:
    def __init__(self, root, deadline):
        self.root = pathlib.Path(root).resolve()
        self.deadline = deadline
        self.spec = checked_artifacts(self.root / "artifacts.json")
        self.config = read(self.root / "deployment.json")
        check_envelope(self.config, DEPLOYMENT_FORMAT, CONFIG_VERSION, "local deployment")
        required = {"format_type", "format_version", "port", "voters", "learners"}
        if not required <= self.config.keys() or self.config.keys() - (required | {"spares", "genesis_config_hash"}):
            raise ValueError("unknown or missing local deployment field")
        self.port = self.config["port"]
        self.voters = _peer_ids(self.config["voters"])
        self.learners = _peer_ids(self.config["learners"])
        spare_voters, spare_learners = _spares(self.config.get("spares"))
        # Port slots: members first, then spares, exactly as initialize wrote them.
        self.slots = self.voters + self.learners + spare_voters + spare_learners
        if not self.voters or len(set(self.slots)) != len(self.slots):
            raise ValueError("invalid local deployment peer IDs")
        _port_range(self.port, len(self.slots))
        self.children = []
        self._stop_requested = False

    def binary(self, name):
        return self.spec["files"][name]["path"]

    def request_stop(self):
        # Signal handlers only latch intent. Raising between physical Popen and
        # adopt_child would strand an accepted child outside cleanup custody.
        self._stop_requested = True

    def check(self):
        if self._stop_requested:
            raise KeyboardInterrupt
        if time.monotonic() >= self.deadline:
            raise TimeoutError(f"local deployment deadline; inspect logs in {self.root}")
        for child in self.children:
            if child.process.poll() is not None:
                raise RuntimeError(f"{child.name} exited {child.process.returncode}; see {self.root / (child.name + '.log')}")

    def adopt_child(self, name, process, *, signal_exit_ok=False):
        self.children.append(Child(name, process, signal_exit_ok))

    def spawn(self, name, binary, *args, signal_exit_ok=False):
        self.check()
        _label(name)
        with (self.root / (name + ".log")).open("ab") as log:
            child = subprocess.Popen([self.binary(binary), *map(str, args)], cwd=self.root,
                stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        self.adopt_child(name, child, signal_exit_ok=signal_exit_ok)

    def admin_address(self, peer):
        return f"127.0.0.1:{self.port + self.slots.index(peer)*4 + 3}"

    def admin(self, peer, *args):
        self.check()
        expected = []
        if args[0] in {"add-member", "promote-learner", "remove-peer", "enter-joint",
                       "leave-joint", "prepare-core", "request-checkpoint"}:
            # Derive the target from our local configuration, not an answering
            # process that may have taken over this TCP endpoint.
            inspected = subprocess.run([self.binary("node"), "inspect", str(self.root / f"node-{peer}.json")],
                                       capture_output=True, check=True, timeout=min(10, self.deadline-time.monotonic()))
            report = json.loads(inspected.stdout)
            if not isinstance(report, dict) or report.get("format_type") != NODE_INSPECT_FORMAT:
                raise ValueError("unsupported Node inspection format")
            version = report.get("format_version")
            if type(version) is not int or version != CONFIG_VERSION:
                raise ValueError(f"unsupported Node inspection version: {version!r}")
            identity = report["configured_cluster_identity"]
            expected = ["--cluster-identity", identity, "--expected-peer", str(peer)]
            self.check()
        budget = 2000 if args[0] == "add-member" else 500
        budget = max(1, int(1000 * min(budget / 1000, self.deadline - time.monotonic())))
        result = subprocess.run([self.binary("admin"), "--admin-addr", self.admin_address(peer),
            "--timeout-ms", str(budget), *expected, *args], capture_output=True, timeout=budget/1000 + 0.5, check=False)
        if len(result.stdout) > 32768:
            raise ValueError("admin JSON exceeds the public output bound")
        reply = json.loads(result.stdout)
        if not isinstance(reply, dict) or reply.get("version") != 1:
            raise ValueError("unsupported admin JSON")
        return result.returncode, reply

    def root_join_id(self, peer, mode):
        """Provision from the candidate's local persisted root; the target address is checked separately by sv-admin."""
        config = str(self.root / f"node-{peer}.json")
        while True:
            self.check()
            result = subprocess.run([self.binary("node"), "inspect", "--root", config],
                                    capture_output=True, timeout=min(10, self.deadline-time.monotonic()), check=False)
            if result.returncode == 0:
                if len(result.stdout) > 4096:
                    raise ValueError("local root inspection exceeds the output bound")
                report = json.loads(result.stdout)
                if not isinstance(report, dict):
                    raise ValueError("invalid local root inspection")
                check_envelope(report, MEMBER_ROOT_FORMAT, CONFIG_VERSION, "local member root")
                join = report.get("join_request_id")
                if report.get("peer_id") != str(peer) or not isinstance(join, str) or not re.fullmatch("[0-9a-f]{32}", join):
                    raise ValueError(f"local root for peer {peer} has no matching candidate identity")
                return join
            if mode == "existing":
                result.check_returncode()
            # Fresh may still be publishing its first selector. Only an exact
            # local result authorizes contact; check() observes child exits.
            time.sleep(0.05)

    def exported_genesis(self, voter):
        """The history's genesis record from the voter's installed root, as a
        joining member imports it with `fresh --genesis-record`."""
        config = str(self.root / f"node-{voter}.json")
        while True:
            self.check()
            result = subprocess.run([self.binary("node"), "export-genesis", config],
                                    capture_output=True, timeout=min(10, self.deadline-time.monotonic()), check=False)
            if result.returncode == 0:
                record = self.root / "genesis.record"
                record.write_bytes(result.stdout)
                return record
            # Fresh may still be installing the voter's root; check() observes
            # child exits and the deployment deadline.
            time.sleep(0.05)

    def admit_learner(self, learner, mode):
        join = self.root_join_id(learner, mode)
        intent = self.root / f"member-{learner}.svmi"
        args = ("add-member", "--peer-id", str(learner), "--expected-join-request-id", join,
                "--target-admin", self.admin_address(learner), "--intent", str(intent))
        while True:
            self.check()
            for peer in self.voters:
                code, state = self.admin(peer, "query-membership")
                if code != 0 or state.get("category") != "applied_membership" or state.get("role") != "leader":
                    continue
                try:
                    code, reply = self.admin(peer, *args)
                except subprocess.TimeoutExpired as error:
                    raise RuntimeError(f"learner admission outcome for peer {learner} is unconfirmed. "
                                       f"Keep {intent} and reconcile the same intent on the current leader.") from error
                if (code == 0 and reply.get("category") == "member_admitted" and
                        reply.get("peer_id") == str(learner) and reply.get("join_request_id") == join):
                    return
                if code != 5 or reply.get("category") != "member_admission_pending":
                    raise RuntimeError(f"learner admission failed for peer {learner}: {reply}")
                reason = reply.get("reason", {})
                if reason.get("kind") == "proposal_receipt_write":
                    receipt = json.dumps(reply, separators=(",", ":"))
                    binding = reason.get("intent")
                    identity = binding.get("cluster_identity") if isinstance(binding, dict) else None
                    if not isinstance(identity, str) or not re.fullmatch("[0-9a-f]{64}", identity):
                        raise RuntimeError(f"learner admission failed for peer {learner}: {reply}")
                    command = [self.binary("admin"), "--admin-addr", self.admin_address(peer),
                               "--cluster-identity", identity, "--expected-peer", str(peer),
                               *args, "--recover-receipt", receipt]
                    raise RuntimeError(f"Repair the intent storage for peer {learner}. "
                                       f"Run the following command with the current leader's address and peer ID.\n"
                                       f"{shlex.join(command)}")
                # The next attempt uses the same intent and a newly observed
                # leader; sv-admin owns its applied-index and reissue checks.
                break
            time.sleep(0.05)

    def start(self, mode):
        if mode not in ("fresh", "existing") or self.children:
            raise ValueError("select fresh/existing once on a stopped deployment")
        for peer in self.voters:
            self.spawn(f"node-{peer}", "node", mode, self.root / f"node-{peer}.json")
        # Only an initial voter creates the history; a fresh learner joins it
        # with the record the first voter's root exports.
        joining = ("fresh", "--genesis-record", self.exported_genesis(self.voters[0])) \
            if mode == "fresh" and self.learners else (mode,)
        for peer in sorted(self.learners):
            self.spawn(f"node-{peer}", "node", *joining, self.root / f"node-{peer}.json")
            self.admit_learner(peer, mode)

    def stop(self):
        failures = []
        deadline = time.monotonic() + 5
        for child in reversed(self.children):
            signaled = child.process.poll() is None
            if signaled:
                try:
                    child.process.terminate()
                except OSError as error:
                    failures.append((child.name, "terminate", error.errno))
            try:
                code = child.process.wait(timeout=max(0.01, deadline-time.monotonic()))
            except subprocess.TimeoutExpired:
                try:
                    child.process.kill()
                    child.process.wait(timeout=1)
                    code = "stop deadline; forced SIGKILL"
                except (OSError, subprocess.TimeoutExpired) as error:
                    failures.append((child.name, "kill/reap", type(error).__name__))
                    continue
            except OSError as error:
                failures.append((child.name, "wait", error.errno))
                continue
            if code != 0 and not (child.signal_exit_ok and signaled and code == -signal.SIGTERM):
                failures.append((child.name, code))
        self.children = [child for child in self.children if child.process.poll() is None]
        if failures:
            raise RuntimeError(f"child stop failures (data retained): {failures}")


def run_foreground(deployment, mode):
    """Own the direct child processes through partial startup and all exits."""
    def stop(_signum, _frame):
        deployment.request_stop()
    previous = {kind: signal.signal(kind, stop) for kind in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    try:
        deployment.start(mode)
        deployment.check()
        deployment.deadline = float("inf")
        print(f"processes started; application readiness is separate: {deployment.root}", flush=True)
        while True:
            deployment.check()
            time.sleep(0.1)
    except KeyboardInterrupt:
        pass
    finally:
        # Repeated stop signals cannot interrupt resource retirement.
        for kind in previous:
            signal.signal(kind, signal.SIG_IGN)
        try:
            deployment.stop()
        finally:
            for kind, handler in previous.items():
                signal.signal(kind, handler)
