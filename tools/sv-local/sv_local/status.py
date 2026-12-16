"""Read-only terminal table of every member, from public sv-admin reads.

Each member answers query-membership (role, term, index, tx_seq and
tx_chain_hash) and the memory and checkpoint observation groups. A member
that does not answer stays in the table as unreachable. For a local
deployment root the table adds each Node process's uptime, CPU and resident
memory from /proc. Nothing is sent
that changes a member, and nothing is retried.
"""
import concurrent.futures
import dataclasses
import ipaddress
import json
import os
import pathlib
import subprocess
import sys
import time

from .cluster import Deployment
from .files import check_envelope, read

MEMBERS_FORMAT = "statevec.members"
MAX_MEMBERS = 32
ADMIN_TIMEOUT_MS = 500
MAX_REPLY_BYTES = 262_144
CPU_WINDOW_S = 1.0
WATCH_INTERVAL_S = 5.0
DASH = "—"
COLUMNS = ("Node", "Role", "Term", "Raft index", "tx_seq", "tx_chain_hash", "Uptime", "CPU",
           "Memory (RSS)", "Page memory", "Checkpoint")
LEFT = {"Node", "Role", "tx_chain_hash", "Page memory"}


@dataclasses.dataclass(frozen=True)
class Member:
    peer: int
    ip: str
    port: int
    config: pathlib.Path | None = None  # this host's Node config, to find its process in /proc

    @property
    def admin_addr(self):
        """The literal socket address sv-admin's --admin-addr takes."""
        return f"[{self.ip}]:{self.port}" if ":" in self.ip else f"{self.ip}:{self.port}"


def deployment_members(root):
    """The admin binary and the started members of a local deployment root."""
    deployment = Deployment(root, time.monotonic() + 60)
    members = []
    for peer in deployment.voters + deployment.learners:
        config_path = deployment.root / f"node-{peer}.json"
        config = read(config_path)
        host, port = config["admin_listen_addr"].rsplit(":", 1)
        members.append(Member(peer, host.strip("[]"), int(port), config_path))
    return deployment.binary("admin"), members


def admin_addr(text):
    """The IP and port of a literal `IPv4:port` or `[IPv6]:port` admin address."""
    if not isinstance(text, str) or not text.isascii():
        raise ValueError("admin_addr must be a literal IP:port string")
    host, separator, port = text.rpartition(":")
    bracketed = host.startswith("[") and host.endswith("]")
    if not separator or not port.isdigit() or "%" in host or ":" in host and not bracketed:
        raise ValueError("admin_addr must be IPv4:port or [IPv6]:port without a scope")
    ip = ipaddress.IPv6Address(host[1:-1]) if bracketed else ipaddress.IPv4Address(host)
    if not 0 < int(port) < 65536:
        raise ValueError("the admin_addr port must be 1..=65535")
    return str(ip), int(port)


def members_file(path):
    """Members from the statevec.members file that sv-admin's cluster tools read."""
    value = read(path)
    check_envelope(value, MEMBERS_FORMAT, 1, "members file")
    if value.keys() != {"format_type", "format_version", "members"}:
        raise ValueError("unknown or missing members file field")
    entries = value["members"]
    if not isinstance(entries, list) or not 0 < len(entries) <= MAX_MEMBERS:
        raise ValueError(f"members file needs 1..={MAX_MEMBERS} members")
    members = []
    for entry in entries:
        if not isinstance(entry, dict) or entry.keys() != {"peer_id", "admin_addr"}:
            raise ValueError("a member has exactly peer_id and admin_addr")
        peer = entry["peer_id"]
        if not (isinstance(peer, str) and peer.isascii() and peer.isdigit() and 0 < int(peer) < 2**64):
            raise ValueError("peer_id must be a nonzero decimal u64 string")
        ip, port = admin_addr(entry["admin_addr"])
        members.append(Member(int(peer), ip, port))
    if len({m.peer for m in members}) != len(members) or len({(m.ip, m.port) for m in members}) != len(members):
        raise ValueError("members file repeats a peer or an endpoint")
    return sorted(members, key=lambda member: member.peer)


def admin_read(admin, member, *args):
    result = subprocess.run([admin, "--admin-addr", member.admin_addr,
                             "--timeout-ms", str(ADMIN_TIMEOUT_MS), *args],
                            capture_output=True, timeout=ADMIN_TIMEOUT_MS / 1000 + 2, check=False)
    if len(result.stdout) > MAX_REPLY_BYTES:
        raise ValueError("admin reply exceeds the status bound")
    reply = json.loads(result.stdout)
    if not isinstance(reply, dict) or reply.get("version") != 1:
        raise ValueError("unsupported admin JSON")
    return reply


def available(value):
    return value.get("available") if isinstance(value, dict) else None


def observation_rows(reply):
    if reply.get("category") != "observations":
        raise ValueError(f"observations not answered: {reply.get('category')}")
    return reply["page"]["rows"]


def membership_fields(reply, peer):
    """Role, term, position and chain hash; refuses another peer's answer."""
    if reply.get("category") != "applied_membership":
        raise ValueError(f"membership not answered: {reply.get('category')}")
    if reply.get("peer_id") != str(peer):
        raise ValueError(f"peer {reply.get('peer_id')} answered for {peer}")
    role = reply.get("role")
    if role == "follower" and str(peer) in reply.get("learners", []):
        role = "learner"
    return {"role": role, "term": int(reply["observed_term"]), "applied_index": int(reply["applied_index"]),
            "tx_seq": int(reply["engine_tx_seq"]), "chain": reply.get("tx_chain_hash")}


def memory_fields(rows):
    engine = available(rows.get("engine")) or {}
    pages, page_bytes = engine.get("pages") or {}, engine.get("page_bytes")
    if not page_bytes or "allocated_pages" not in pages:
        return {}
    return {"page_used": pages["allocated_pages"] * page_bytes,
            "page_total": pages.get("total_pages", 0) * page_bytes}


def checkpoint_fields(rows):
    selected = (available(rows.get("selection")) or {}).get("selected") or {}
    return {"checkpoint_index": selected.get("raft_index")}


def member_sample(admin, member):
    sample = {"peer": member.peer}
    try:
        sample |= membership_fields(admin_read(admin, member, "query-membership"), member.peer)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        return sample | {"error": str(error) or type(error).__name__}
    for group, fields in (("memory", memory_fields), ("checkpoint", checkpoint_fields)):
        try:
            sample |= fields(observation_rows(admin_read(admin, member, "query-observations", "--group", group)))
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
            pass  # the row keeps a dash in that group's columns
    return sample


def node_processes(proc=pathlib.Path("/proc")):
    """pid -> argv of every sv-node process this host can see."""
    found = {}
    for entry in proc.iterdir():
        if entry.name.isdigit():
            try:
                argv = (entry / "cmdline").read_bytes().split(b"\0")
            except OSError:
                continue
            if argv and pathlib.Path(os.fsdecode(argv[0])).name == "sv-node":
                found[int(entry.name)] = [os.fsdecode(arg) for arg in argv[1:] if arg]
    return found


def process_for(config, processes):
    """The Node process started with this config: its exact path, otherwise the
    only process given a config of the same name (a copy in a container)."""
    exact = [pid for pid, args in processes.items() if str(config) in args]
    if len(exact) == 1:
        return exact[0]
    named = [pid for pid, args in processes.items() if any(pathlib.Path(arg).name == config.name for arg in args)]
    return named[0] if not exact and len(named) == 1 else None


def boot_time(proc=pathlib.Path("/proc")):
    for line in (proc / "stat").read_text().splitlines():
        if line.startswith("btime "):
            return int(line.split()[1])
    raise OSError("no btime in /proc/stat")


def process_stat(pid, proc=pathlib.Path("/proc")):
    """(CPU ticks used, start ticks after boot, resident bytes)."""
    fields = (proc / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    resident_pages = int((proc / str(pid) / "statm").read_text().split()[1])
    return int(fields[11]) + int(fields[12]), int(fields[19]), resident_pages * os.sysconf("SC_PAGE_SIZE")


def process_samples(members, proc=pathlib.Path("/proc")):
    """peer -> (CPU ticks, start ticks, RSS) for members with a local config and process."""
    processes = node_processes(proc)
    samples = {}
    for member in members:
        pid = process_for(member.config, processes) if member.config else None
        if pid is not None:
            try:
                samples[member.peer] = process_stat(pid, proc)
            except (OSError, ValueError, IndexError):
                pass
    return samples


def count(value):
    return DASH if value is None else f"{value:,}"


def binary_bytes(value):
    if value is None:
        return DASH
    units = ("B", "KiB", "MiB", "GiB", "TiB")
    scaled, unit = float(value), 0
    while scaled >= 1024 and unit < len(units) - 1:
        scaled, unit = scaled / 1024, unit + 1
    if unit == 0:
        return f"{int(scaled)} B"
    return f"{scaled:.0f} {units[unit]}" if scaled >= 100 else f"{scaled:.1f} {units[unit]}"


def duration(seconds):
    """The two largest units: "7h 11m", "3d 4h", "42m 10s", "8s"."""
    if seconds is None:
        return DASH
    total = max(0, int(seconds))
    parts = [(total // 86400, "d"), (total % 86400 // 3600, "h"), (total % 3600 // 60, "m"), (total % 60, "s")]
    first = next((index for index, (amount, _) in enumerate(parts) if amount), None)
    if first is None:
        return "0s"
    return " ".join(f"{amount}{unit}" for index, (amount, unit) in enumerate(parts[first:first + 2])
                    if index == 0 or amount)


def percent(value):
    return DASH if value is None else f"{value:.0f}%" if value >= 100 else f"{value:.1f}%"


def row(sample, process):
    """One table row: sample from member_sample, process with uptime_s, cpu and rss."""
    if "error" in sample:
        return (f"peer-{sample['peer']}", "unreachable", *[DASH] * (len(COLUMNS) - 2))
    name = f"{'learner' if sample['role'] == 'learner' else 'voter'}-{sample['peer']}"
    chain = sample.get("chain")
    page = (f"{binary_bytes(sample['page_used'])} / {binary_bytes(sample['page_total'])}"
            if "page_used" in sample else DASH)
    index = sample.get("checkpoint_index")
    return (name, sample["role"] or DASH, count(sample["term"]), count(sample["applied_index"]),
            count(sample["tx_seq"]), f"{chain[:6]}…{chain[-6:]} @{count(sample['applied_index'])}" if chain else DASH,
            duration(process.get("uptime_s")), percent(process.get("cpu")), binary_bytes(process.get("rss")),
            page, DASH if index is None else f"#{count(index)}")


def table(rows):
    widths = [max(len(column), *(len(cells[i]) for cells in rows)) for i, column in enumerate(COLUMNS)]

    def line(cells):
        return "  ".join(cell.ljust(width) if column in LEFT else cell.rjust(width)
                         for column, cell, width in zip(COLUMNS, cells, widths)).rstrip()

    return "\n".join([line(COLUMNS), line(["-" * width for width in widths]), *map(line, rows)])


class Status:
    """Samples every member; a watch keeps the previous CPU reading."""

    def __init__(self, admin, members, proc=pathlib.Path("/proc")):
        self.admin, self.members, self.proc = admin, members, proc
        self.clock_ticks = os.sysconf("SC_CLK_TCK")
        self.booted = boot_time(proc) if any(member.config for member in members) else None
        self.previous = None  # (monotonic time, peer -> process stat)

    def render(self):
        started = time.monotonic()
        before = self.previous or (started, process_samples(self.members, self.proc))
        with concurrent.futures.ThreadPoolExecutor(len(self.members)) as pool:
            samples = list(pool.map(lambda member: member_sample(self.admin, member), self.members))
        if self.previous is None:
            time.sleep(max(0.0, CPU_WINDOW_S - (time.monotonic() - started)))
        now = time.monotonic()
        after = process_samples(self.members, self.proc)
        self.previous = (now, after)
        rows = []
        for member, sample in zip(self.members, samples):
            rows.append(row(sample, self.process(member.peer, before, now, after)))
        header = f"Cluster status · {time.strftime('%Y-%m-%d %H:%M:%S UTC', time.gmtime())}"
        return header + "\n\n" + table(rows)

    def process(self, peer, before, now, after):
        if peer not in after:
            return {}
        ticks, start_ticks, rss = after[peer]
        result = {"uptime_s": time.time() - (self.booted + start_ticks / self.clock_ticks), "rss": rss}
        earlier_time, earlier = before
        if peer in earlier and earlier[peer][1] == start_ticks and now > earlier_time:
            result["cpu"] = (ticks - earlier[peer][0]) / self.clock_ticks / (now - earlier_time) * 100
        return result


def run(admin, members, watch):
    status = Status(admin, members)
    try:
        while True:
            output = status.render()
            if not watch:
                print(output)
                return
            sys.stdout.write("\x1b[H\x1b[2J" + output + "\n")
            sys.stdout.flush()
            time.sleep(WATCH_INTERVAL_S)
    except KeyboardInterrupt:
        pass
