import hashlib
import io
import json
import pathlib
import platform
import re
import selectors
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import MagicMock, patch

from sv_local import Deployment, checked_artifacts, initialize, read, record_artifacts, run_foreground, write
from sv_local import cluster
from sv_local.__main__ import LOCAL_PROFILE_FORMAT, main


@unittest.skipUnless(sys.platform == "linux", "release bundles target native Linux GNU")
class ReleaseBundle(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.workspace = pathlib.Path(temporary.name)
        self.bundle = self.workspace / "original"
        self.bundle.mkdir()
        (self.bundle / "bin").mkdir()
        (self.bundle / "profiles").mkdir()
        paths = {"node": "bin/sv-node", "admin": "bin/sv-admin", "sdk": "sdk.tar"}
        for name, path in paths.items():
            (self.bundle / path).write_text(name)
        write(self.bundle / "profiles/local.json", {
            "format_type": LOCAL_PROFILE_FORMAT, "format_version": cluster.CONFIG_VERSION,
            "artifacts": "../artifacts.json", "sdk_revision": "2"*40, "base_port": 24100,
            "node": {"cluster_name": "bank"}, "core": {"initial_core_version": "0x" + "a"*64},
        })
        files = {name: hashlib.sha256((self.bundle / name).read_bytes()).hexdigest()
                 for name in (*paths.values(), "profiles/local.json")}
        self.manifest = {"format_type": "statevec.release-manifest", "format_version": 1, "release_version": "1.0.0-rc.1",
                         "source_revision": "1"*40, "sdk_commit": "2"*40,
                         "target": f"{platform.machine()}-unknown-linux-gnu", "artifacts": paths,
                         "files": files, "digests": {label: files[path] for label, path in paths.items()}}
        write(self.bundle / "artifacts.json", self.manifest)

    def initialize_from_profile(self, bundle, root):
        with patch("sys.argv", ["sv-local", "init", str(bundle / "profiles/local.json"), str(root),
                                "--store-path", str(self.workspace / "materials")]):
            main()

    def test_moved_bundle_selects_the_shipped_node_and_a_fresh_genesis(self):
        moved = self.bundle.rename(self.workspace / "moved")
        roots = [self.workspace / name for name in ("first", "rebuilt")]
        genesis = []
        for root in roots:
            self.initialize_from_profile(moved, root)
            deployment = Deployment(root, time.monotonic() + 1)
            self.assertEqual(deployment.binary("node"), str(moved / "bin/sv-node"))
            self.assertEqual(deployment.spec["sdk_revision"], "2"*40)
            genesis.append(read(root / "node-1.json")["genesis_config_hash"])
            self.assertEqual(read(root / "deployment.json")["genesis_config_hash"], genesis[-1])
        self.assertTrue(all(re.fullmatch(r"0x[0-9a-f]{64}", value) for value in genesis), genesis)
        self.assertNotEqual(*genesis)

    def test_changed_bundle_file_is_refused_before_creating_a_root(self):
        (self.bundle / "bin/sv-node").write_text("a different build")
        root = self.workspace / "cluster"
        with self.assertRaisesRegex(ValueError, "path/digest mismatch: bin/sv-node"):
            self.initialize_from_profile(self.bundle, root)
        self.assertFalse(root.exists())

    def test_rc2_manifest_selects_the_node_without_an_sdk_archive(self):
        package = self.bundle / "bin/sv-package"
        (self.bundle / "sdk.tar").rename(package)
        manifest = self.manifest
        manifest["release_version"] = "1.0.0-rc.2"
        del manifest["artifacts"]["sdk"]
        manifest["artifacts"]["package"] = "bin/sv-package"
        manifest["files"]["bin/sv-package"] = manifest["files"].pop("sdk.tar")
        manifest["digests"]["package"] = manifest["digests"].pop("sdk")
        write(self.bundle / "artifacts.json", manifest)
        root = self.workspace / "rc2-cluster"
        self.initialize_from_profile(self.bundle, root)
        deployment = Deployment(root, time.monotonic() + 1)
        self.assertEqual(deployment.binary("node"), str(self.bundle / "bin/sv-node"))

    def test_profile_refuses_another_sdk_commit_even_if_all_hashes_match(self):
        self.manifest["sdk_commit"] = "3"*40
        write(self.bundle / "artifacts.json", self.manifest)
        root = self.workspace / "cluster"
        with self.assertRaisesRegex(ValueError, "same SDK revision"):
            self.initialize_from_profile(self.bundle, root)
        self.assertFalse(root.exists())

    def test_wrong_linux_target_is_refused_before_creating_a_root(self):
        self.manifest["target"] = "different-unknown-linux-gnu"
        write(self.bundle / "artifacts.json", self.manifest)
        root = self.workspace / "cluster"
        with self.assertRaisesRegex(ValueError, "matching Linux GNU target"):
            self.initialize_from_profile(self.bundle, root)
        self.assertFalse(root.exists())


class Files(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = pathlib.Path(self.temporary.name)
        self.file = self.directory / "artifact"
        self.file.write_bytes(b"local build")
        self.manifest = self.directory / "artifacts.json"
        self.files = {name: self.file for name in ("node", "admin", "core")}
        record_artifacts(self.manifest, self.files, "1"*40, "2"*40)
        self.core = {"package_store_dir": str(self.directory / "materials"), "initial_core_version": "0x" + "a"*64}

    def test_digest_checks_actual_bytes_and_pair(self):
        self.assertEqual(checked_artifacts(self.manifest, sdk_revision="2"*40)["host_revision"], "1"*40)
        with self.assertRaisesRegex(ValueError, "SDK revision"):
            checked_artifacts(self.manifest, sdk_revision="3"*40)
        self.file.write_bytes(b"different build")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            checked_artifacts(self.manifest)

    def test_manifest_does_not_overwrite(self):
        before = self.manifest.read_bytes()
        with self.assertRaises(FileExistsError):
            record_artifacts(self.manifest, self.files, "1"*40, "2"*40)
        self.assertEqual(self.manifest.read_bytes(), before)

    def test_json_objects_reject_duplicates_arrays_and_oversize(self):
        for value in ('{"x":1,"x":2}', '[]', '{"x":"' + "x"*1_048_576 + '"}'):
            with self.subTest(length=len(value)):
                self.file.write_text(value)
                with self.assertRaises(ValueError):
                    read(self.file)

    def test_init_keeps_application_binding_and_arbitrary_peer_ids(self):
        root = self.directory / "cluster"
        initialize(root, self.manifest, {"cluster_name": "bank", "initial_voters": [9],
            "execution_mode": "cmd_only"}, 24100,
            dict(self.core, max_load_attempts=7, max_artifact_bytes=1048576), learners=[20])
        first, second = read(root / "node-9.json"), read(root / "node-20.json")
        self.assertEqual(first["client_listen_addr"], "127.0.0.1:24100")
        self.assertEqual(second["client_listen_addr"], "127.0.0.1:24104")
        self.assertEqual(first["admin_listen_addr"], "127.0.0.1:24103")
        self.assertEqual(second["admin_listen_addr"], "127.0.0.1:24107")
        self.assertEqual(read(root / "deployment.json")["format_type"], cluster.DEPLOYMENT_FORMAT)
        self.assertEqual(read(root / "deployment.json")["format_version"], cluster.CONFIG_VERSION)
        self.assertEqual(first["initial_voters"], [9])
        # Each config states only its own role and listeners; the profile's
        # learner list is a launcher input, never a Node field.
        self.assertEqual((first["member_role"], second["member_role"]), ("voter", "learner"))
        self.assertEqual((second["raft_listen_addr"], second["snapshot_listen_addr"]),
                         ("127.0.0.1:24105", "127.0.0.1:24106"))
        self.assertNotIn("learner_only_peers", second)
        self.assertNotIn("peers", second)
        self.assertEqual(first["peer_routes"], second["peer_routes"])
        self.assertEqual(first["peer_routes"], str(root.resolve() / "peer-routes.json"))
        self.assertEqual(first["core_plugin"], dict(self.core, max_load_attempts=7, max_artifact_bytes=1048576))
        self.assertIsNone(second["projector_plugin"])
        # Each member's checkpoint root is its own sibling of its data root.
        for peer, config in ((9, first), (20, second)):
            self.assertEqual(config["data_dir"], str(root.resolve() / f"root-{peer}"))
            self.assertEqual(config["checkpoint_dir"], str(root.resolve() / f"checkpoints-{peer}"))
            self.assertTrue(pathlib.Path(config["checkpoint_dir"]).is_dir())
            self.assertEqual(pathlib.Path(config["checkpoint_dir"]).stat().st_mode & 0o777, 0o700)
        with self.assertRaises(FileExistsError):
            initialize(root, self.manifest, {"initial_voters": [9]}, 24100,
                self.core)
        self.assertEqual(read(root / "node-9.json"), first)

    def test_cli_defaults_to_one_voter_and_resolves_store_from_profile(self):
        profile = self.directory / "profile.json"
        root = self.directory / "cluster"
        write(profile, {"format_type": LOCAL_PROFILE_FORMAT, "format_version": cluster.CONFIG_VERSION,
                        "artifacts": "artifacts.json", "base_port": 24100,
                        "node": {"cluster_name": "local", "execution_mode": "cross_check"},
                        "core": dict(self.core, package_store_dir="materials")})
        with patch("sys.argv", ["sv-local", "init", str(profile), str(root)]):
            main()
        node = read(root / "node-1.json")
        self.assertEqual(node["core_plugin"], self.core)
        self.assertEqual(node["initial_voters"], [1])
        routes = read(pathlib.Path(node["peer_routes"]))
        self.assertEqual([route["peer_id"] for route in routes["routes"]], [1])
        self.assertEqual(routes["routes"][0], {"peer_id": 1, "raft_addr": node["raft_listen_addr"],
                                               "snapshot_addr": node["snapshot_listen_addr"]})
        self.assertIsNone(node["projector_plugin"])
        self.assertEqual(read(root / "deployment.json")["learners"], [])
        self.assertEqual(node["serve_client_reads"], "always", "its only node is the leader")

    def test_only_the_single_voter_profile_enables_client_reads_unless_the_profile_sets_them(self):
        for name, template, learners, expected in (
                ("three_voters", {"initial_voters": [1, 2, 3]}, None, None),
                ("voter_and_learner", {"initial_voters": [1]}, [2], None),
                ("explicit_off", {"serve_client_reads": "off"}, None, "off"),
                ("explicit_followers", {"initial_voters": [1, 2, 3], "serve_client_reads": "follower_only"}, None,
                 "follower_only")):
            with self.subTest(name):
                root = self.directory / name
                initialize(root, self.manifest, template, 24100, self.core, learners=learners)
                for config in root.glob("node-*.json"):
                    self.assertEqual(read(config).get("serve_client_reads"), expected, config.name)

    def test_every_member_of_a_new_history_shares_one_generated_genesis_hash(self):
        root = self.directory / "cluster"
        initialize(root, self.manifest, {"initial_voters": [1, 2, 3]}, 24100, self.core,
                   spares={"voter": [4], "learner": []})
        stored = read(root / "deployment.json")["genesis_config_hash"]
        self.assertRegex(stored, r"^0x[0-9a-f]{64}$")
        self.assertEqual({read(config)["genesis_config_hash"] for config in root.glob("node-*.json")}, {stored})

    def test_a_profile_hash_is_refused_without_creating_root(self):
        root = self.directory / "cluster"
        with self.assertRaisesRegex(ValueError, "generated for each new history"):
            initialize(root, self.manifest, {"genesis_config_hash": "0x" + "00"*32}, 24100, self.core)
        self.assertFalse(root.exists())

    def test_legacy_core_and_relative_store_refuse_without_creating_root(self):
        root = self.directory / "cluster"
        for core in ({"artifact": "core", "config_path": str(self.file)},
                     dict(self.core, package_store_dir="relative"),
                     dict(self.core, path=str(self.file))):
            with self.subTest(core=core), self.assertRaises(ValueError):
                initialize(root, self.manifest, {"initial_voters": [1]}, 24100, core)
            self.assertFalse(root.exists())

    def test_a_template_checkpoint_root_refuses_before_creating_root(self):
        # One shared value would give every member the same checkpoint root.
        root = self.directory / "cluster"
        with self.assertRaisesRegex(ValueError, "per-node fields"):
            initialize(root, self.manifest, {"checkpoint_dir": str(self.directory / "shared")}, 24100, self.core)
        self.assertFalse(root.exists())

    def test_per_node_route_fields_in_a_template_refuse_before_creating_root(self):
        root = self.directory / "cluster"
        for field, value in (("member_role", "learner"), ("raft_listen_addr", "127.0.0.1:24101"),
                             ("snapshot_listen_addr", "127.0.0.1:24102"), ("peer_routes", "routes.json")):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, "per-node fields"):
                initialize(root, self.manifest, {field: value}, 24100, self.core)
            self.assertFalse(root.exists())

    def test_removed_member_lists_in_a_template_refuse_before_creating_root(self):
        root = self.directory / "cluster"
        for field, value in (("learner_only_peers", [2]),
                             ("peers", [{"peer_id": 1, "control_addr": "127.0.0.1:24101"}])):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, "were removed"):
                initialize(root, self.manifest, {field: value}, 24100, self.core)
            self.assertFalse(root.exists())

    def test_cli_profile_learners_start_with_the_learner_role(self):
        profile = self.directory / "profile.json"
        root = self.directory / "cluster"
        write(profile, {"format_type": LOCAL_PROFILE_FORMAT, "format_version": cluster.CONFIG_VERSION,
                        "artifacts": "artifacts.json", "base_port": 24100, "learners": [2],
                        "node": {"cluster_name": "local", "execution_mode": "cross_check"},
                        "core": dict(self.core, package_store_dir="materials")})
        with patch("sys.argv", ["sv-local", "init", str(profile), str(root)]):
            main()
        self.assertEqual(read(root / "deployment.json")["learners"], [2])
        voter, learner = read(root / "node-1.json"), read(root / "node-2.json")
        self.assertEqual((voter["member_role"], learner["member_role"]), ("voter", "learner"))
        self.assertEqual((voter["initial_voters"], learner["initial_voters"]), ([1], [1]))
        routes = read(pathlib.Path(learner["peer_routes"]))
        self.assertEqual([route["peer_id"] for route in routes["routes"]], [1, 2])

    def test_spares_are_routed_with_their_roles_but_never_started(self):
        root = self.directory / "spares"
        projector = self.directory / "projector.json"
        files = dict(self.files, projector=self.file)
        manifest = self.directory / "with-projector.json"
        record_artifacts(manifest, files, "1"*40, "2"*40)
        initialize(root, manifest, {"initial_voters": [1, 2, 3]}, 24000, self.core,
                   {"artifact": "projector", "target": "x", "config_path": str(projector)},
                   learners=[4], spares={"voter": [9, 10], "learner": [5, 7]})
        member, spare = read(root / "node-1.json"), read(root / "node-5.json")
        # One routes document for every node: members' slots first, then spares.
        self.assertEqual(member["peer_routes"], spare["peer_routes"])
        routes = read(root / "peer-routes.json")
        self.assertEqual((routes["format_type"], routes["format_version"], routes["routes_version"]),
                         (cluster.PEER_ROUTES_FORMAT, cluster.CONFIG_VERSION, 1))
        self.assertEqual([route["peer_id"] for route in routes["routes"]], [1, 2, 3, 4, 9, 10, 5, 7])
        self.assertEqual(routes["routes"][6], {"peer_id": 5, "raft_addr": "127.0.0.1:24025",
                                               "snapshot_addr": "127.0.0.1:24026"})
        self.assertEqual((spare["raft_listen_addr"], spare["snapshot_listen_addr"]),
                         ("127.0.0.1:24025", "127.0.0.1:24026"))
        roles = {peer: read(root / f"node-{peer}.json")["member_role"] for peer in (1, 2, 3, 4, 9, 10, 5, 7)}
        self.assertEqual(roles, {1: "voter", 2: "voter", 3: "voter", 4: "learner", 9: "voter", 10: "voter",
                                 5: "learner", 7: "learner"})
        self.assertEqual(member["initial_voters"], [1, 2, 3])
        self.assertEqual((spare["client_listen_addr"], spare["admin_listen_addr"]), ("127.0.0.1:24024", "127.0.0.1:24027"))
        self.assertIsNone(member["projector_plugin"])
        self.assertIsNone(read(root / "node-9.json")["projector_plugin"])
        self.assertEqual(spare["projector_plugin"], read(root / "node-4.json")["projector_plugin"])
        self.assertTrue((root / "root-7").is_dir() and (root / "checkpoints-7").is_dir())
        self.assertEqual(read(root / "deployment.json")["spares"],
                         {"voter": [9, 10], "learner": [5, 7]})
        deployment = Deployment(root, time.monotonic() + 5)
        self.assertEqual(deployment.slots, [1, 2, 3, 4, 9, 10, 5, 7])
        record = root / "genesis.record"
        with patch.object(Deployment, "admit_learner") as admit, patch.object(Deployment, "spawn") as spawn, \
                patch.object(Deployment, "exported_genesis", return_value=record) as exported:
            deployment.start("fresh")
        self.assertEqual([call.args[0] for call in spawn.call_args_list], ["node-1", "node-2", "node-3", "node-4"])
        exported.assert_called_once_with(1)
        self.assertEqual(spawn.call_args_list[3].args[1:],
                         ("node", "fresh", "--genesis-record", record, root / "node-4.json"))
        admit.assert_called_once_with(4, "fresh")
        # Thirty-two provisioned IDs fit; a spare may not repeat a member or exceed the cap.
        initialize(self.directory / "full", self.manifest, {"initial_voters": [1, 2, 3]}, 24000, self.core,
                   spares={"voter": list(range(4, 20)), "learner": list(range(20, 33))})
        self.assertEqual(len(read(self.directory / "full" / "peer-routes.json")["routes"]), 32)
        for spares in ({"voter": [1]}, {"learner": list(range(4, 34))}, {"learner_only": [5]},
                       {"voter": [0]}, [5]):
            with self.subTest(spares=spares):
                bad = self.directory / "bad"
                with self.assertRaises(ValueError):
                    initialize(bad, self.manifest, {"initial_voters": [1, 2, 3]}, 24000, self.core, spares=spares)
                self.assertFalse(bad.exists())

    def test_bad_init_refuses_before_creating_root(self):
        root = self.directory / "cluster"
        for voters, learners, port in (([1], [1], 24100), ([0], [], 24100), ([True], [], 24100),
                                       ([1], [], 65534), ([], [4], 24100)):
            with self.subTest(voters=voters, learners=learners, port=port):
                with self.assertRaises(ValueError):
                    initialize(root, self.manifest, {"initial_voters": voters}, port, self.core, learners=learners)
                self.assertFalse(root.exists())

    def test_admin_port_range_and_metrics_overlap_refuse_before_writing(self):
        for port in (1023, 65533):
            root = self.directory / str(port)
            with self.assertRaisesRegex(ValueError, "port range"):
                initialize(root, self.manifest, {}, port, self.core)
            self.assertFalse(root.exists())
        for host in ("127.0.0.1", "0.0.0.0", "[::]", "[::ffff:127.0.0.1]"):
            root = self.directory / "overlap"
            with self.assertRaisesRegex(ValueError, "overlaps"):
                initialize(root, self.manifest, {"metrics_listen_addr": f"{host}:24103"}, 24100, self.core)
            self.assertFalse(root.exists())
        root = self.directory / "last-range"
        initialize(root, self.manifest, {}, 65532, self.core)
        self.assertEqual(read(root / "node-1.json")["admin_listen_addr"], "127.0.0.1:65535")

    def test_multi_member_scalar_metrics_requires_per_peer_addresses(self):
        root = self.directory / "no-repeated-metrics"
        with self.assertRaisesRegex(ValueError, "move.*metrics_listen_addr.*per_peer"):
            initialize(root, self.manifest, {"initial_voters": [1, 2, 3],
                "metrics_listen_addr": "127.0.0.1:9460"}, 24100, self.core)
        self.assertFalse(root.exists())

    def test_multiple_started_projectors_cannot_share_an_application_config(self):
        root = self.directory / "no-repeated-projector"
        projector = {"artifact": "core", "target": "x", "config_path": str(self.directory / "history.json")}
        with self.assertRaisesRegex(ValueError, "distinct.*Projector.*config"):
            initialize(root, self.manifest, {"initial_voters": [1, 2, 3]}, 24100, self.core,
                       projector, learners=[4, 5])
        self.assertFalse(root.exists())

    def test_per_peer_connections_and_projector_paths_are_local_to_each_provisioned_member(self):
        root = self.directory / "independent"
        shared = str(self.directory / "first.json")
        separate = self.directory / "second.json"
        projector = {"artifact": "core", "target": "x", "config_path": shared,
                     "id": "history", "projector_id": "logical-history", "recovery_mode": "continuous-history"}
        initialize(root, self.manifest, {"initial_voters": [1, 2, 3], "metrics_listen_addr": None}, 24100, self.core,
                   projector, learners=[4, 5], spares={"learner": [6]}, per_peer={
                       1: {"metrics_listen_addr": "127.0.0.1:9461"},
                       "5": {"projector_config_path": separate, "metrics_listen_addr": "127.0.0.2:9461"},
                       6: {"metrics_listen_addr": "[::1]:9461"},
                   })
        nodes = {peer: read(root / f"node-{peer}.json") for peer in range(1, 7)}
        self.assertEqual({peer: node.get("metrics_listen_addr") for peer, node in nodes.items()}, {
            1: "127.0.0.1:9461", 2: None, 3: None, 4: None, 5: "127.0.0.2:9461", 6: "[::1]:9461",
        })
        first, second, cold = (nodes[peer]["projector_plugin"] for peer in (4, 5, 6))
        self.assertEqual((first["config_path"], second["config_path"]), (shared, str(separate)))
        self.assertEqual(second, dict(first, config_path=str(separate)))
        self.assertEqual(cold, first)
        self.assertIsNone(nodes[1]["projector_plugin"])
        self.assertEqual(projector["config_path"], shared)

    def test_a_profile_service_log_dir_gives_every_member_its_own_directory(self):
        root = self.directory / "logs"
        projector = {"artifact": "core", "target": "x", "config_path": str(self.directory / "history.json"),
                     "id": "history", "projector_id": "logical-history", "recovery_mode": "continuous-history"}
        shared = self.directory / "service-logs"
        initialize(root, self.manifest, {"initial_voters": [1, 2, 3],
                                         "service_log": {"dir": str(shared), "level": "warn", "archives": 4}},
                   24100, self.core, projector, learners=[4, 5], per_peer={
                       5: {"projector_config_path": str(self.directory / "history-5.json")}})
        logs = {peer: read(root / f"node-{peer}.json")["service_log"] for peer in range(1, 6)}
        history = read(root / "deployment.json")["genesis_config_hash"][2:18]
        self.assertEqual(logs, {peer: {"dir": str(shared / history / f"peer-{peer}"), "level": "warn",
                                       "archives": 4} for peer in range(1, 6)})

        # The same profile for a second deployment, possibly running beside
        # the first: its history writes elsewhere.
        again = self.directory / "logs-again"
        initialize(again, self.manifest, {"initial_voters": [1], "service_log": {"dir": str(shared)}},
                   24200, self.core)
        other = read(again / "node-1.json")["service_log"]["dir"]
        self.assertNotEqual(other, logs[1]["dir"])
        self.assertEqual(pathlib.Path(other).parent.parent, shared)

        without_dir = self.directory / "level-only"
        initialize(without_dir, self.manifest, {"initial_voters": [1, 2], "service_log": {"level": "off"}},
                   24100, self.core)
        for peer in (1, 2):
            self.assertEqual(read(without_dir / f"node-{peer}.json")["service_log"], {"level": "off"})

    def test_every_member_logs_to_its_own_service_debug_and_projector_paths(self):
        projector = {"artifact": "core", "target": "x", "config_path": str(self.directory / "history.json"),
                     "id": "history", "projector_id": "logical-history", "recovery_mode": "continuous-history"}
        per_peer = {5: {"projector_config_path": str(self.directory / "history-5.json")}}
        service = self.directory / "service"
        debug, projection = self.directory / "debug", self.directory / "projection"
        profiles = {
            "service": {"service_log": {"dir": str(service)}},
            "explicit": {"core_debug_log": {"dir": str(debug), "enabled": True},
                         "projector_log": {"dir": str(projection), "level": "debug"}},
        }
        for name, logs in profiles.items():
            root = self.directory / name
            initialize(root, self.manifest, {"initial_voters": [1, 2, 3], **logs}, 24100, self.core, projector,
                       learners=[4, 5], per_peer=per_peer)
            paths = []
            for peer in range(1, 6):
                node = read(root / f"node-{peer}.json")
                # The node's defaults: both plugin logs under the service log's directory.
                service_dir = node.get("service_log", {}).get("dir")
                for key, default in (("core_debug_log", "sv_debug"), ("projector_log", "projector")):
                    configured = node.get(key, {}).get("dir")
                    paths.append(configured or str(pathlib.Path(service_dir) / default))
                if service_dir is not None:
                    paths.append(str(pathlib.Path(service_dir) / "node.log"))
            with self.subTest(name):
                self.assertEqual(len(paths), len(set(paths)), paths)
                self.assertEqual(len(paths), 15 if name == "service" else 10)
            if name == "explicit":
                history = read(root / "deployment.json")["genesis_config_hash"][2:18]
                self.assertEqual(read(root / "node-2.json")["core_debug_log"],
                                 {"dir": str(debug / history / "peer-2"), "enabled": True})
                self.assertEqual(read(root / "node-5.json")["projector_log"],
                                 {"dir": str(projection / history / "peer-5"), "level": "debug"})

    def test_a_relative_service_log_dir_without_a_profile_refuses_before_writing(self):
        root = self.directory / "relative-log"
        with self.assertRaisesRegex(ValueError, "service_log.dir must be absolute"):
            initialize(root, self.manifest, {"initial_voters": [1], "service_log": {"dir": "logs"}}, 24100, self.core)
        self.assertFalse(root.exists())

    def test_scalar_metrics_only_configures_the_single_started_member(self):
        root = self.directory / "single-with-spares"
        metrics = "127.0.0.1:9461"
        initialize(root, self.manifest, {"initial_voters": [1], "metrics_listen_addr": metrics}, 24100, self.core,
                   spares={"voter": [2], "learner": [3]})
        self.assertEqual(read(root / "node-1.json")["metrics_listen_addr"], metrics)
        for peer in (2, 3):
            self.assertIsNone(read(root / f"node-{peer}.json").get("metrics_listen_addr"))

    def test_per_peer_errors_refuse_before_creating_the_deployment(self):
        root = self.directory / "bad-per-peer"
        projector = {"artifact": "core", "target": "x", "config_path": str(self.directory / "history.json")}
        for name, node, per_peer, reason in (
                ("mixed", {"metrics_listen_addr": "127.0.0.1:9461"}, {2: {"metrics_listen_addr": "127.0.0.1:9462"}},
                 "mutually exclusive"),
                ("unknown", {}, {"9": {"metrics_listen_addr": "127.0.0.1:9461"}}, "unknown peer ID"),
                ("duplicate", {}, {2: {}, "2": {}}, "duplicate per_peer"),
                ("unexpected_field", {}, {2: {"port": 9461}}, "invalid per_peer fields"),
                ("voter_config", {}, {1: {"projector_config_path": str(self.file)}}, "requires a learner"),
                ("spare_slot", {}, {2: {"metrics_listen_addr": "[::ffff:127.0.0.1]:24111"}}, "peer port range"),
                ("zero_port", {}, {1: {"metrics_listen_addr": "127.0.0.1:0"}}, "fixed TCP port"),
                ("mapped_collision", {}, {1: {"metrics_listen_addr": "127.0.0.1:9461"},
                                          3: {"metrics_listen_addr": "[::ffff:127.0.0.1]:9461"}}, "overlaps peer"),
                ("v4_wildcard", {}, {1: {"metrics_listen_addr": "0.0.0.0:9461"},
                                      2: {"metrics_listen_addr": "127.0.0.2:9461"}}, "overlaps peer"),
                ("v6_wildcard", {}, {1: {"metrics_listen_addr": "[::]:9461"},
                                      3: {"metrics_listen_addr": "127.0.0.1:9461"}}, "overlaps peer")):
            with self.subTest(name):
                with self.assertRaisesRegex(ValueError, reason):
                    initialize(root, self.manifest, node, 24100, self.core, projector,
                               learners=[2], spares={"voter": [3]}, per_peer=per_peer)
                self.assertFalse(root.exists())

    def test_projector_config_path_aliases_collide_after_resolution(self):
        root = self.directory / "duplicate-projector"
        config = self.directory / "history.json"
        config.write_text("{}")
        alias = self.directory / "alias.json"
        alias.symlink_to(config)
        with self.assertRaisesRegex(ValueError, "distinct.*Projector.*config"):
            initialize(root, self.manifest, {}, 24100, self.core, {"artifact": "core", "target": "x"},
                       learners=[2, 3], per_peer={2: {"projector_config_path": config},
                                                   3: {"projector_config_path": alias}})
        self.assertFalse(root.exists())

    def test_profile_resolves_per_peer_paths_and_accepts_a_cli_override_for_one_projector(self):
        profile_dir = self.directory / "profiles"
        profile_dir.mkdir()
        profile = profile_dir / "local.json"
        value = {"format_type": LOCAL_PROFILE_FORMAT, "format_version": cluster.CONFIG_VERSION,
                 "artifacts": "../artifacts.json", "base_port": 24100, "node": {"initial_voters": [1]},
                 "core": self.core, "learners": [2, 3], "projector": {"artifact": "core", "target": "x"},
                 "per_peer": {"2": {"projector_config_path": "first.json", "metrics_listen_addr": "127.0.0.1:9462"},
                              "3": {"projector_config_path": "second.json"}}}
        write(profile, value)
        root = self.directory / "from-profile"
        with patch("sys.argv", ["sv-local", "init", str(profile), str(root)]):
            main()
        self.assertEqual(read(root / "node-2.json")["projector_plugin"]["config_path"], str(profile_dir / "first.json"))
        self.assertEqual(read(root / "node-3.json")["projector_plugin"]["config_path"], str(profile_dir / "second.json"))
        self.assertEqual(read(root / "node-2.json")["metrics_listen_addr"], "127.0.0.1:9462")

        override = self.directory / "override.json"
        rejected = self.directory / "rejected-override"
        with patch("sys.argv", ["sv-local", "init", str(profile), str(rejected),
                                "--projector-config", str(override)]), patch("sys.stderr", new_callable=io.StringIO) as err:
            with self.assertRaises(SystemExit) as failure:
                main()
            self.assertEqual(failure.exception.code, 2)
            self.assertIn("ambiguous for multiple started Projectors", err.getvalue())
        self.assertFalse(rejected.exists())

        value["learners"] = [2]
        del value["per_peer"]["3"]
        write(profile, value)
        single = self.directory / "single-override"
        with patch("sys.argv", ["sv-local", "init", str(profile), str(single), "--projector-config", str(override)]):
            main()
        self.assertEqual(read(single / "node-2.json")["projector_plugin"]["config_path"], str(override))

    def test_old_deployment_layout_refuses_before_any_process_launch(self):
        root = self.directory / "old"
        initialize(root, self.manifest, {}, 24100, self.core)
        metadata = read(root / "deployment.json")
        del metadata["format_type"]
        (root / "deployment.json").write_text(json.dumps(metadata))
        with patch.object(cluster.subprocess, "Popen") as launch:
            with self.assertRaisesRegex(ValueError, "deployment format"):
                Deployment(root, time.monotonic() + 5)
            launch.assert_not_called()

    def test_new_peer_ids_must_remain_eligible_after_initial_admissions(self):
        for voters, learners, spares in [
            ([1, 7], [4], None),
            ([1], [7], {"learner": [4]}),
        ]:
            with self.subTest(voters=voters, learners=learners, spares=spares):
                root = self.directory / "unusable-ids"
                with self.assertRaisesRegex(ValueError, "above"):
                    initialize(root, self.manifest, {"initial_voters": voters}, 24000, self.core,
                               learners=learners, spares=spares)
                self.assertFalse(root.exists())

    def test_pre_rename_envelope_refuses_with_the_rename(self):
        root = self.directory / "renamed"
        initialize(root, self.manifest, {}, 24100, self.core)
        node = read(root / "node-1.json")
        self.assertEqual(list(node)[:2], ["format_type", "format_version"])
        metadata = read(root / "deployment.json")
        self.assertEqual(list(metadata)[:2], ["format_type", "format_version"])
        renamed = {"format": metadata.pop("format_type"), "version": metadata.pop("format_version"), **metadata}
        (root / "deployment.json").write_text(json.dumps(renamed))
        with patch.object(cluster.subprocess, "Popen") as launch:
            with self.assertRaisesRegex(ValueError, "renamed keys format/version"):
                Deployment(root, time.monotonic() + 5)
            launch.assert_not_called()

    def test_cli_duplicate_artifact_label_refuses_without_output(self):
        output = self.directory / "new.json"
        with patch("sys.argv", ["sv-local", "artifacts", str(output), "--node", str(self.file),
            "--admin", str(self.file), "--host-revision", "1"*40, "--sdk-revision", "2"*40,
            "--file", "node=other"]), self.assertRaises(SystemExit):
            main()
        self.assertFalse(output.exists())


class Membership(unittest.TestCase):
    def test_mutation_uses_local_config_identity_and_refuses_failed_inspection(self):
        instance = object.__new__(Deployment)
        instance.root = pathlib.Path("/fixture")
        instance.port, instance.voters, instance.learners = 24000, [1, 2, 3], []
        instance.slots = [1, 2, 3]
        instance.deadline = time.monotonic() + 5
        instance.check = lambda: None
        instance.binary = lambda name: f"/bin/{name}"
        inspected = subprocess.CompletedProcess([], 0, json.dumps({
            "format_type": "statevec.inspect", "format_version": 1, "configured_cluster_identity": "a"*64
        }))
        answered = subprocess.CompletedProcess([], 4, json.dumps({"version": 1, "category": "target_mismatch"}))
        with patch.object(cluster.subprocess, "run", side_effect=[inspected, answered]) as run:
            code, reply = instance.admin(2, "remove-peer", "--peer-id", "4")
        self.assertEqual((code, reply["category"]), (4, "target_mismatch"))
        self.assertEqual(run.call_args_list[0].args[0], ["/bin/node", "inspect", "/fixture/node-2.json"])
        self.assertEqual(run.call_args_list[1].args[0], ["/bin/admin", "--admin-addr", "127.0.0.1:24007",
            "--timeout-ms", "500", "--cluster-identity", "a"*64, "--expected-peer", "2",
            "remove-peer", "--peer-id", "4"])
        with patch.object(cluster.subprocess, "run", side_effect=subprocess.CalledProcessError(2, "inspect")) as run:
            with self.assertRaises(subprocess.CalledProcessError):
                instance.admin(2, "remove-peer", "--peer-id", "4")
            self.assertEqual(run.call_count, 1, "failed local inspection cannot send a mutation")

    def deployment(self, admin):
        instance = object.__new__(Deployment)
        instance.root = pathlib.Path("/fixture")
        instance.voters, instance.slots, instance.port = [1, 2, 3], [1, 2, 3, 4], 24000
        instance.deadline = time.monotonic() + 5
        instance.binary = lambda name: f"/bin/{name}"
        instance.check = lambda: None
        instance.admin = admin
        return instance

    def test_local_inspection_supplies_the_pin_and_waits_for_fresh_publication(self):
        instance = self.deployment(MagicMock())
        missing = subprocess.CompletedProcess([], 4, b"")
        document = {"format_type":"statevec.member-root","format_version":1,
                    "peer_id":"4","join_request_id":"12"*16}
        published = subprocess.CompletedProcess([], 0, json.dumps(document))
        with patch.object(cluster.subprocess, "run", side_effect=[missing,published]) as run, patch.object(cluster.time,"sleep"):
            self.assertEqual(instance.root_join_id(4,"fresh"),"12"*16)
        self.assertEqual(run.call_args_list[0].args[0], ["/bin/node","inspect","--root","/fixture/node-4.json"])
        for bad in (dict(document,peer_id="5"),dict(document,join_request_id=None),dict(document,join_request_id="0"*31)):
            with self.subTest(bad=bad), patch.object(cluster.subprocess,"run",return_value=subprocess.CompletedProcess([],0,json.dumps(bad))):
                with self.assertRaisesRegex(ValueError,"candidate identity"):
                    instance.root_join_id(4,"existing")
        with patch.object(cluster.subprocess,"run",return_value=missing) as failed:
            with self.assertRaises(subprocess.CalledProcessError):
                instance.root_join_id(4,"existing")
            self.assertEqual(failed.call_count,1)
        instance.admin.assert_not_called()

    def test_a_pending_intent_is_reconciled_on_the_new_leader_using_the_same_local_pin(self):
        calls=[]
        leader=1
        def admin(peer,command,*args):
            nonlocal leader
            if command == "query-membership":
                return 0, {"category":"applied_membership","role":"leader" if peer==leader else "follower","learners":["4"]}
            calls.append((peer,command,*args))
            if len(calls)==1:
                leader=2
                return 5, {"category":"member_admission_pending"}
            return 0, {"category":"member_admitted","peer_id":"4","join_request_id":"12"*16}
        instance=self.deployment(admin)
        with patch.object(instance,"root_join_id",return_value="12"*16) as inspect, patch.object(cluster.time,"sleep"):
            instance.admit_learner(4,"existing")
        expected=("add-member","--peer-id","4","--expected-join-request-id","12"*16,
                  "--target-admin","127.0.0.1:24015","--intent","/fixture/member-4.svmi")
        self.assertEqual(calls,[(1,*expected),(2,*expected)])
        inspect.assert_called_once_with(4,"existing")

    def test_id_only_observation_preack_and_wrong_root_cannot_confirm(self):
        for code,reply in [(4,{"category":"member_admission_refused","reason":{"kind":"different_applied_root"}}),
                           (0,{"category":"proposal_accepted","term":"1","index":"2"}),
                           (0,{"category":"member_admitted","peer_id":"4","join_request_id":"56"*16})]:
            with self.subTest(reply=reply):
                admin=MagicMock(side_effect=[(0,{"category":"applied_membership","role":"leader","learners":["4"]}),(code,reply)])
                instance=self.deployment(admin)
                with patch.object(instance,"root_join_id",return_value="12"*16), self.assertRaisesRegex(RuntimeError,"admission failed"):
                    instance.admit_learner(4,"existing")
                self.assertEqual(admin.call_count,2)

    def test_learners_start_before_admission_in_increasing_id_order(self):
        instance=self.deployment(MagicMock())
        instance.learners=[8,4]
        instance.children=[]
        calls=[]
        instance.spawn=lambda name, binary, *args: calls.append(("spawn",name,*args[:-1]))
        instance.admit_learner=lambda peer,mode: calls.append(("admit",peer,mode))
        record=pathlib.Path("/fixture/genesis.record")
        instance.exported_genesis=lambda voter: calls.append(("export",voter)) or record
        instance.start("fresh")
        # Only the initial voters create the history; each learner imports its record.
        joining=("fresh","--genesis-record",record)
        self.assertEqual(calls,[("spawn","node-1","fresh"),("spawn","node-2","fresh"),("spawn","node-3","fresh"),
                                ("export",1),("spawn","node-4",*joining),("admit",4,"fresh"),
                                ("spawn","node-8",*joining),("admit",8,"fresh")])
        calls.clear()
        instance.start("existing")
        self.assertEqual(calls,[("spawn","node-1","existing"),("spawn","node-2","existing"),
                                ("spawn","node-3","existing"),("spawn","node-4","existing"),("admit",4,"existing"),
                                ("spawn","node-8","existing"),("admit",8,"existing")])

    def test_the_genesis_record_is_exported_once_the_voter_installed_its_root(self):
        with tempfile.TemporaryDirectory() as directory:
            instance=self.deployment(MagicMock())
            instance.root=pathlib.Path(directory)
            uninstalled=subprocess.CompletedProcess([],5,b"")
            installed=subprocess.CompletedProcess([],0,b"record bytes")
            with patch.object(cluster.subprocess,"run",side_effect=[uninstalled,installed]) as run, \
                    patch.object(cluster.time,"sleep"):
                record=instance.exported_genesis(1)
            self.assertEqual(run.call_args_list[0].args[0],["/bin/node","export-genesis",f"{directory}/node-1.json"])
            self.assertEqual(run.call_count,2)
            self.assertEqual(record,pathlib.Path(directory)/"genesis.record")
            self.assertEqual(record.read_bytes(),b"record bytes")

    def test_malformed_cli_output_is_surfaced_without_reissuing(self):
        admin = MagicMock(side_effect=[
            (0, {"category": "applied_membership", "role": "leader"}),
            json.JSONDecodeError("truncated CLI output", "", 0),
        ])
        instance = self.deployment(admin)
        with patch.object(instance, "root_join_id", return_value="12"*16), self.assertRaises(json.JSONDecodeError):
            instance.admit_learner(4, "existing")
        self.assertEqual(admin.call_count, 2)

    def test_failed_receipt_write_preserves_the_known_proposal_without_retry(self):
        receipt = {"term": "5", "index": "41", "entry_digest": "ab"*32}
        report = {"version": 1, "category": "member_admission_pending", "peer_id": "4",
                  "join_request_id": "12"*16, "minimum_applied_index": "41", "reason": {
            "kind": "proposal_receipt_write", "cause": {"kind": "io", "io_kind": "NotFound", "os_code": 2},
            "proposal": receipt, "minimum_applied_index": "41",
            "intent": {"cluster_identity": "ab"*32, "genesis_identity": "cd"*32, "execution_lineage": "ef"*32,
                       "peer_id": "4", "join_request_id": "12"*16, "role": "learner"},
        }}
        admin = MagicMock(side_effect=[
            (0, {"category": "applied_membership", "role": "leader"}),
            (5, report),
        ])
        instance = self.deployment(admin)
        instance.root = pathlib.Path("/fixture/operator's intent")
        instance.binary = lambda _name: "/release/test cluster/sv-admin"
        with patch.object(instance, "root_join_id", return_value="12"*16), self.assertRaises(RuntimeError) as stopped:
            instance.admit_learner(4, "existing")
        command = shlex.split(str(stopped.exception).splitlines()[-1])
        self.assertEqual(command[:-1], [
            "/release/test cluster/sv-admin", "--admin-addr", "127.0.0.1:24003",
            "--cluster-identity", "ab"*32, "--expected-peer", "1", "add-member",
            "--peer-id", "4", "--expected-join-request-id", "12"*16,
            "--target-admin", "127.0.0.1:24015", "--intent",
            "/fixture/operator's intent/member-4.svmi", "--recover-receipt",
        ])
        self.assertEqual(json.loads(command[-1]), report)
        self.assertEqual(admin.call_count, 2)

    def test_timed_out_admission_stops_with_the_original_intent(self):
        admin = MagicMock(side_effect=[
            (0, {"category": "applied_membership", "role": "leader"}),
            subprocess.TimeoutExpired(["sv-admin", "add-member"], 2.5),
        ])
        instance = self.deployment(admin)
        with tempfile.TemporaryDirectory() as directory:
            instance.root = pathlib.Path(directory)
            intent = instance.root / "member-4.svmi"
            intent.write_bytes(b"original provisioned intent")
            with patch.object(instance, "root_join_id", return_value="12"*16), self.assertRaises(RuntimeError) as stopped:
                instance.admit_learner(4, "existing")
            self.assertIn("admission outcome for peer 4 is unconfirmed", str(stopped.exception))
            self.assertIn(str(intent), str(stopped.exception))
            self.assertEqual(intent.read_bytes(), b"original provisioned intent")
        self.assertEqual(admin.call_count, 2)


class Processes(unittest.TestCase):
    def test_stop_between_spawn_and_adoption_reaps_the_child_and_starts_no_next_peer(self):
        real_popen = subprocess.Popen
        for kind in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            with self.subTest(signal=kind), tempfile.TemporaryDirectory() as directory:
                root = pathlib.Path(directory)
                manifest = root / "artifacts.json"
                record_artifacts(manifest, {name: sys.executable for name in ("node", "admin", "core")},
                                 "1" * 40, "2" * 40)
                initialize(root / "cluster", manifest, {"initial_voters": [1, 2]}, 24100,
                           {"package_store_dir": str(root / "materials"), "initial_core_version": "0x" + "a"*64})
                deployment = Deployment(root / "cluster", time.monotonic() + 5)
                created = []

                def spawn_then_stop(_args, **kwargs):
                    # Change only the child executable at the physical spawn seam.
                    # Production spawn/adopt/stop and actual signal delivery remain.
                    kwargs["stdout"] = subprocess.PIPE
                    child = real_popen([sys.executable, "-c",
                        "import signal,sys; signal.signal(signal.SIGTERM, lambda *_: sys.exit(0)); "
                        "print('ready',flush=True); signal.pause()"], **kwargs)
                    created.append(child)
                    with selectors.DefaultSelector() as selector:
                        selector.register(child.stdout, selectors.EVENT_READ)
                        self.assertTrue(selector.select(timeout=2), "child must install its stop handler")
                        self.assertEqual(child.stdout.readline(), b"ready\n")
                    signal.raise_signal(kind)
                    return child

                try:
                    with patch.object(cluster.subprocess, "Popen", side_effect=spawn_then_stop):
                        run_foreground(deployment, "fresh")
                    self.assertEqual(len(created), 1, "stop must prevent the next voter from starting")
                    self.assertEqual(created[0].returncode, 0, "the accepted child must be stopped and joined")
                    self.assertEqual(deployment.children, [])
                    self.assertTrue((deployment.root / "node-1.json").exists(), "stop must preserve config/data")
                finally:
                    for child in created:
                        if child.poll() is None:
                            child.kill()
                        child.wait(timeout=2)
                        child.stdout.close()

    def test_partial_start_failure_retires_and_preserves_original_error(self):
        deployment = MagicMock()
        deployment.start.side_effect = FileNotFoundError("second executable")
        with self.assertRaisesRegex(FileNotFoundError, "second executable"):
            run_foreground(deployment, "fresh")
        deployment.stop.assert_called_once()

    def test_hangup_uses_cleanup_and_restores_handlers(self):
        deployment = MagicMock()
        deployment.start.side_effect = KeyboardInterrupt
        before = {kind: signal.getsignal(kind) for kind in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
        run_foreground(deployment, "existing")
        deployment.stop.assert_called_once()
        self.assertEqual({kind: signal.getsignal(kind) for kind in before}, before)

    def test_real_child_is_reaped_and_data_is_not_deleted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            data = root / "persistent"
            data.write_text("do not reset")
            child = subprocess.Popen([sys.executable, "-c",
                "import signal,sys; signal.signal(signal.SIGTERM, lambda *_: sys.exit(0)); print('ready',flush=True); signal.pause()"],
                stdout=subprocess.PIPE, text=True)
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(child.stdout, selectors.EVENT_READ)
                    self.assertTrue(selector.select(timeout=2), "physical child must become ready")
                    self.assertEqual(child.stdout.readline(), "ready\n")
                deployment = object.__new__(Deployment)
                deployment.children = []
                deployment.adopt_child("node-1", child)
                deployment.stop()
                self.assertEqual(child.returncode, 0)
                self.assertEqual(deployment.children, [])
                self.assertEqual(data.read_text(), "do not reset")
            finally:
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=2)
                child.stdout.close()

    def test_node_error_is_not_normalized_to_success(self):
        child = subprocess.Popen([sys.executable, "-c", "raise SystemExit(5)"])
        child.wait(timeout=2)
        deployment = object.__new__(Deployment)
        deployment.children = []
        deployment.adopt_child("node-1", child)
        with self.assertRaisesRegex(RuntimeError, "node-1.*5"):
            deployment.stop()
        self.assertEqual(deployment.children, [])

    def test_one_stop_error_does_not_skip_other_children(self):
        deployment = object.__new__(Deployment)
        deployment.children = []
        first, second = MagicMock(), MagicMock()
        for process in (first, second):
            process.poll.side_effect = [None, 0]
            process.wait.return_value = 0
        second.terminate.side_effect = OSError(5, "physical failure")
        deployment.adopt_child("first", first)
        deployment.adopt_child("second", second)
        with self.assertRaisesRegex(RuntimeError, "terminate.*5"):
            deployment.stop()
        first.terminate.assert_called_once()
        first.wait.assert_called_once()
        second.wait.assert_called_once()
        self.assertEqual(deployment.children, [])


if __name__ == "__main__":
    unittest.main()
