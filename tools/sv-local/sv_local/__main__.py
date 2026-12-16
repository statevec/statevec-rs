"""Standard local lifecycle; application bootstrap and services stay outside."""
import argparse
import pathlib
import time

from . import Deployment, check_envelope, initialize, read, record_artifacts, run_foreground, status
from .cluster import CONFIG_VERSION, _peer_ids

LOCAL_PROFILE_FORMAT = "statevec.local-profile"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    artifacts = sub.add_parser("artifacts", help="record explicitly supplied local files; no download/build")
    artifacts.add_argument("output", type=pathlib.Path)
    artifacts.add_argument("--node", type=pathlib.Path, required=True)
    artifacts.add_argument("--admin", type=pathlib.Path, required=True)
    artifacts.add_argument("--host-revision", required=True)
    artifacts.add_argument("--sdk-revision", required=True)
    artifacts.add_argument("--file", action="append", default=[], metavar="LABEL=PATH")
    init = sub.add_parser("init", help="generate local Node configs (one voter by default; no Core initialization)")
    init.add_argument("profile", type=pathlib.Path)
    init.add_argument("root", type=pathlib.Path)
    init.add_argument("--store-path", type=pathlib.Path, help="override the provisioned Core store path")
    init.add_argument("--projector-config", type=pathlib.Path, help="override one started Projector's application config")
    init.add_argument("--base-port", type=int, help="override the first peer's ingress port")
    run = sub.add_parser("run", help="foreground official nodes; Ctrl-C stops and joins children")
    run.add_argument("root", type=pathlib.Path)
    run.add_argument("mode", choices=("fresh", "existing"))
    show = sub.add_parser("status", help="read-only table of every member: role, term, index, tx_seq, chain hash, "
                                         "process, page memory and checkpoint")
    show.add_argument("root", type=pathlib.Path, nargs="?", help="a local deployment root")
    show.add_argument("--members-file", type=pathlib.Path,
                      help="any cluster: a statevec.members file, as for sv-admin check-restart")
    show.add_argument("--admin", type=pathlib.Path, help="the sv-admin binary (with --members-file)")
    show.add_argument("--watch", action="store_true", help="redraw every 5 s until interrupted")
    args = parser.parse_args()
    if args.command == "artifacts":
        files = {"node": args.node, "admin": args.admin}
        for item in args.file:
            name, separator, path = item.partition("=")
            if not separator or name in files:
                parser.error("--file requires a distinct LABEL=PATH")
            files[name] = pathlib.Path(path)
        record_artifacts(args.output, files, args.host_revision, args.sdk_revision)
    elif args.command == "init":
        profile = read(args.profile)
        try:
            check_envelope(profile, LOCAL_PROFILE_FORMAT, CONFIG_VERSION, "local profile")
        except ValueError as error:
            parser.error(str(error))
        required = {"format_type", "format_version", "artifacts", "node", "base_port", "core"}
        if not required <= profile.keys() or profile.keys() - (required | {"learners", "projector", "sdk_revision", "spares", "per_peer"}):
            parser.error("unknown or missing local profile field")
        def resolve(path):
            return str((args.profile.resolve().parent / path).resolve())
        core = profile["core"]
        if args.store_path is not None:
            core["package_store_dir"] = str(args.store_path.resolve())
        elif "package_store_dir" in core:
            core["package_store_dir"] = resolve(core["package_store_dir"])
        else:
            parser.error("core requires package_store_dir in the profile or --store-path")
        projector = profile.get("projector")
        learners = profile.get("learners")
        per_peer = profile.get("per_peer")
        if args.projector_config is not None:
            if projector is None:
                parser.error("--projector-config requires a projector profile")
            started = _peer_ids([] if learners is None else learners)
            if len(started) > 1:
                parser.error("--projector-config is ambiguous for multiple started Projectors. Use per_peer.")
            override = str(args.projector_config.resolve())
            projector["config_path"] = override
            if started and isinstance(per_peer, dict):
                fields = per_peer.get(str(started[0]))
                if isinstance(fields, dict):
                    fields["projector_config_path"] = override
        base_port = profile["base_port"] if args.base_port is None else args.base_port
        initialize(args.root, resolve(profile["artifacts"]), profile["node"], base_port, core, projector,
                   learners=learners, sdk_revision=profile.get("sdk_revision"), profile=args.profile,
                   spares=profile.get("spares"), per_peer=per_peer)
    elif args.command == "status":
        if (args.root is None) == (args.members_file is None):
            parser.error("status takes either a deployment root or --members-file")
        if (args.members_file is None) != (args.admin is None):
            parser.error("--admin goes with --members-file; a root names its own sv-admin")
        try:
            if args.root is not None:
                admin, members = status.deployment_members(args.root)
            else:
                admin, members = str(args.admin.resolve()), status.members_file(args.members_file)
        except (OSError, ValueError, KeyError) as error:
            parser.error(f"status cannot read its members: {error}")
        status.run(admin, members, args.watch)
    else:
        run_foreground(Deployment(args.root, time.monotonic()+60), args.mode)


if __name__ == "__main__":
    main()
