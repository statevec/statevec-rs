import json
import pathlib
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from sv_local import status
from sv_local.__main__ import main

CHAIN = "531d31" + "0" * 52 + "a31ec7"


def membership(peer="1", role="leader", learners=("4",)):
    return {"version": 1, "category": "applied_membership", "peer_id": peer, "role": role,
            "observed_term": "1", "applied_index": "1540510", "engine_tx_seq": "144145408",
            "tx_chain_hash": CHAIN, "voters": ["1", "2", "3"], "learners": list(learners)}


def observations(rows):
    return {"version": 1, "category": "observations", "page": {"rows": rows}}


MEMORY = {"engine": {"available": {"page_bytes": 65536, "pages": {"allocated_pages": 11760, "total_pages": 32768}}}}
CHECKPOINT = {"selection": {"available": {"selected": {"raft_index": 1442888, "checkpoint_identity": [171] * 32}}}}


class Workspace(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def members(self, value, name="members.json"):
        path = self.root / name
        path.write_text(json.dumps(value) if not isinstance(value, str) else value)
        return path


class MembersFile(Workspace):
    def entry(self, peer, port):
        return {"peer_id": peer, "admin_addr": f"127.0.0.1:{port}"}

    def file(self, *entries, **fields):
        return {"format_type": "statevec.members", "format_version": 1, "members": list(entries)} | fields

    def test_reads_sv_admins_members_file_sorted_by_peer(self):
        members = status.members_file(self.members(self.file(self.entry("2", 7406), self.entry("1", 7402))))
        self.assertEqual(members, [status.Member(1, "127.0.0.1", 7402), status.Member(2, "127.0.0.1", 7406)])

    def test_reads_a_bracketed_ipv6_admin_addr(self):
        members = status.members_file(self.members(self.file({"peer_id": "1", "admin_addr": "[::1]:7402"})))
        self.assertEqual(members, [status.Member(1, "::1", 7402)])

    def test_refuses_a_malformed_or_ambiguous_file(self):
        good = self.entry("1", 7402)
        for value in (self.file(good, format_type="statevec.other"), self.file(good, format_version=2), self.file(good, extra=1),
                      self.file(), self.file(good | {"socket": "x"}), self.file(self.entry("0", 7402)),
                      self.file(self.entry("+1", 7402)), self.file(self.entry(1, 7402)),
                      self.file(self.entry("1", 0)), self.file(good | {"admin_addr": "localhost:7402"}),
                      self.file({"peer_id": "1", "admin_ip": "127.0.0.1", "admin_port": 7402}),
                      self.file(good | {"admin_addr": "127.0.0.1"}), self.file(good | {"admin_addr": "::1:7402"}),
                      self.file(good | {"admin_addr": "[::1%1]:7402"}), self.file(good | {"admin_addr": 7402}),
                      self.file(good, self.entry("1", 7406)), self.file(good, self.entry("2", 7402)),
                      self.file(*[self.entry(str(peer), 7000 + peer) for peer in range(1, 34)])):
            with self.subTest(value=value), self.assertRaises(ValueError):
                status.members_file(self.members(value))


class Replies(unittest.TestCase):
    def test_membership_names_learners_and_refuses_another_peers_answer(self):
        self.assertEqual(status.membership_fields(membership(), 1), {
            "role": "leader", "term": 1, "applied_index": 1540510, "tx_seq": 144145408, "chain": CHAIN})
        self.assertEqual(status.membership_fields(membership("4", "follower"), 4)["role"], "learner")
        self.assertEqual(status.membership_fields(membership("2", "follower"), 2)["role"], "follower")
        for reply, peer in ((membership("2"), 1), (membership() | {"category": "owner_refusal"}, 1)):
            with self.subTest(reply=reply), self.assertRaises(ValueError):
                status.membership_fields(reply, peer)

    def test_observation_groups_give_page_memory_and_the_selected_checkpoint(self):
        self.assertEqual(status.memory_fields(MEMORY), {"page_used": 11760 * 65536, "page_total": 2 << 30})
        self.assertEqual(status.memory_fields({"engine": {"unavailable": "starting"}}), {})
        self.assertEqual(status.checkpoint_fields(CHECKPOINT), {"checkpoint_index": 1442888})
        with self.assertRaises(ValueError):
            status.observation_rows({"version": 1, "category": "invalid_input"})

    def test_each_read_names_the_member_by_one_admin_addr(self):
        reply = subprocess.CompletedProcess([], 0, json.dumps(membership()).encode())
        for member, address in ((status.Member(1, "127.0.0.1", 7402), "127.0.0.1:7402"),
                                (status.Member(1, "::1", 7402), "[::1]:7402")):
            with self.subTest(address=address), patch.object(status.subprocess, "run", return_value=reply) as run:
                status.admin_read("/x/sv-admin", member, "query-membership")
                self.assertEqual(run.call_args.args[0], ["/x/sv-admin", "--admin-addr", address,
                                                         "--timeout-ms", "500", "query-membership"])

    def test_a_member_that_does_not_answer_membership_is_unreachable_and_one_without_a_group_keeps_dashes(self):
        member = status.Member(1, "127.0.0.1", 7402)
        with patch.object(status, "admin_read", side_effect=json.JSONDecodeError("empty", "", 0)):
            sample = status.member_sample("sv-admin", member)
        self.assertEqual(set(sample), {"peer", "error"})
        self.assertEqual(status.row(sample, {}), ("peer-1", "unreachable", *["—"] * 9))
        with patch.object(status, "admin_read", side_effect=[membership(), ValueError("memory"),
                                                             observations(CHECKPOINT)]):
            sample = status.member_sample("sv-admin", member)
        self.assertNotIn("page_used", sample)
        self.assertEqual(sample["checkpoint_index"], 1442888)

    def test_a_full_row(self):
        sample = status.membership_fields(membership(), 1) | status.memory_fields(MEMORY) | {
            "peer": 1, "checkpoint_index": 1442888}
        process = {"uptime_s": 7 * 3600 + 27 * 60 + 5, "cpu": 16.04, "rss": int(1.5 * 2**30)}
        self.assertEqual(status.row(sample, process), (
            "voter-1", "leader", "1", "1,540,510", "144,145,408", "531d31…a31ec7 @1,540,510", "7h 27m", "16.0%",
            "1.5 GiB", "735 MiB / 2.0 GiB", "#1,442,888"))

    def test_durations_use_their_two_largest_units(self):
        self.assertEqual([status.duration(s) for s in (0, 8, 2530, 3 * 86400 + 4 * 3600 + 59, 86430, None)],
                         ["0s", "8s", "42m 10s", "3d 4h", "1d", "—"])

    def test_the_table_aligns_numbers_right_and_text_left(self):
        rows = [status.row({"peer": 1, "error": "x"}, {}),
                status.row(status.membership_fields(membership("12", "follower"), 12) | {"peer": 12}, {})]
        lines = status.table(rows).splitlines()
        self.assertTrue(lines[0].startswith("Node      Role         Term"))
        self.assertTrue(lines[2].startswith("peer-1    unreachable     —"))
        self.assertTrue(lines[3].startswith("voter-12  follower        1"))


class Processes(Workspace):
    def process(self, pid, *argv, ticks=(300, 100), start=5000, resident=1000):
        directory = self.root / str(pid)
        directory.mkdir()
        (directory / "cmdline").write_bytes(b"\0".join(arg.encode() for arg in argv) + b"\0")
        fields = ["S"] + ["0"] * 10 + [str(ticks[0]), str(ticks[1])] + ["0"] * 6 + [str(start), "0"]
        (directory / "stat").write_text(f"{pid} (sv-node) " + " ".join(fields))
        (directory / "statm").write_text(f"9999 {resident} 0 0 0 0 0")

    def test_a_member_maps_to_its_exact_config_then_to_a_unique_copy_of_it(self):
        self.process(10, "/opt/bin/sv-node", "fresh", "/var/lib/demo/node-1.json")
        self.process(11, "/opt/bin/sv-node", "fresh", "/var/lib/demo/node-2.json")
        self.process(12, "/usr/bin/sv-node", "existing", "/data/root/node-2.json")
        self.process(13, "/usr/bin/python3", "/data/root/node-3.json")
        (self.root / "self").mkdir()
        processes = status.node_processes(self.root)
        self.assertEqual(sorted(processes), [10, 11, 12])
        self.assertEqual(status.process_for(pathlib.Path("/data/root/node-1.json"), processes), 10)
        self.assertEqual(status.process_for(pathlib.Path("/data/root/node-2.json"), processes), 12)
        self.assertIsNone(status.process_for(pathlib.Path("/other/node-2.json"), processes))
        self.assertIsNone(status.process_for(pathlib.Path("/data/root/node-3.json"), processes))

    def test_cpu_is_the_tick_rate_between_two_samples_of_the_same_start(self):
        (self.root / "stat").write_text("cpu 1 2 3\nbtime 1000\n")
        self.process(10, "/opt/bin/sv-node", "fresh", "/data/root/node-1.json", ticks=(300, 100), start=500)
        member = status.Member(1, "127.0.0.1", 7402, pathlib.Path("/data/root/node-1.json"))
        tracker = status.Status("sv-admin", [member], self.root)
        before = (10.0, status.process_samples([member], self.root))
        after = {1: (400 + 50, 500, 1000)}
        with patch("time.time", return_value=1000 + 5 + 3600):
            result = tracker.process(1, before, 12.0, after)
        self.assertEqual(result["uptime_s"], 3600)
        self.assertAlmostEqual(result["cpu"], 50 / tracker.clock_ticks / 2 * 100)
        self.assertNotIn("cpu", tracker.process(1, before, 12.0, {1: (450, 900, 1000)}))
        self.assertEqual(status.process_samples([member], self.root)[1][2], 1000 * status.os.sysconf("SC_PAGE_SIZE"))


class Command(Workspace):
    def test_status_takes_a_root_or_a_members_file_with_its_admin(self):
        members = self.members({"format_type": "statevec.members", "format_version": 1,
                                "members": [{"peer_id": "1", "admin_addr": "127.0.0.1:7402"}]})
        for argv in (["status"], ["status", str(self.root), "--members-file", str(members)],
                     ["status", "--members-file", str(members)], ["status", str(self.root), "--admin", "/x"],
                     ["status", "--members-file", str(self.members("[]", "array.json")), "--admin", "/x"]):
            with self.subTest(argv=argv), patch("sys.argv", ["sv-local", *argv]), \
                    patch("sys.stderr"), self.assertRaises(SystemExit):
                main()
        with patch("sys.argv", ["sv-local", "status", "--members-file", str(members), "--admin", "/x/sv-admin"]), \
                patch.object(status, "run") as run:
            main()
        run.assert_called_once_with("/x/sv-admin", [status.Member(1, "127.0.0.1", 7402)], False)


if __name__ == "__main__":
    unittest.main()
