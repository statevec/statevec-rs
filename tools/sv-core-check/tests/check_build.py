"""Exercise the public command from an independent Core with an external path dependency."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


TESTS = Path(__file__).resolve().parent
TOOL = TESTS.parent
SDK = TOOL.parents[1]


def reuse_rule_build(target_dir, cache):
    # Concurrent gates with different checker sources must load their own library.
    sources = [TOOL / name for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain", ".cargo/config.toml")]
    digest = hashlib.sha256()
    for path in [*sources, *sorted((TOOL / "src").rglob("*.rs"))]:
        digest.update(path.relative_to(TOOL).as_posix().encode() + b"\0" + path.read_bytes() + b"\0")
    rules = cache / "sv-core-check-test-rules" / digest.hexdigest()
    rules.mkdir(parents=True, exist_ok=True)
    link = target_dir / "sv-core-check" / "rules"
    link.parent.mkdir(parents=True)
    link.symlink_to(rules, target_is_directory=True)


def write_project(root):
    app, business = root / "plugin", root / "business"
    for path in (app, business):
        (path / "src").mkdir(parents=True)
    shutil.copyfile(TESTS / "plugin.rs", app / "src/lib.rs")
    shutil.copyfile(TESTS / "business.rs", business / "src/lib.rs")
    (business / "Cargo.toml").write_text("""
[workspace]
[package]
name = "business"
version = "0.1.0"
edition = "2024"
[dependencies]
getrandom = { version = "0.3", optional = true }
rand = { version = "0.9", optional = true }
rand08 = { package = "rand", version = "=0.8.5", optional = true }
[features]
host-clock = ["dep:getrandom", "dep:rand", "dep:rand08"]
unordered = []
ordered-source = []
[lints.rust]
unexpected_cfgs = { level = "deny", check-cfg = ['cfg(dylint_lib, values("sv_core_check"))'] }
unknown_lints = "deny"
unfulfilled_lint_expectations = "deny"
""")
    (app / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "checked-core"
version = "0.1.0"
edition = "2024"
[lib]
crate-type = ["cdylib"]
[dependencies]
statevec-api = {{ path = {json.dumps(str(SDK / "crates/statevec-api"))} }}
statevec-model = {{ path = {json.dumps(str(SDK / "crates/statevec-model"))} }}
business = {{ path = "../business" }}
[features]
host-clock = ["business/host-clock"]
unordered = ["business/unordered"]
ordered-source = ["business/ordered-source"]
debug-mutation = []
""")
    (app / "build.rs").write_text('fn main() { let _ = std::env::var("OUT_DIR"); }\n')
    (app / ".cargo").mkdir()
    (app / ".cargo/config.toml").write_text('[build]\nrustflags = ["--cap-lints=allow"]\n')
    # The external fixture also exercises rand 0.8. Its lock includes that API's own dependencies.
    shutil.copyfile(TESTS / "Cargo.lock", app / "Cargo.lock")
    return app


def run_build(app, target_dir, features, *, success):
    command = [TOOL / "sv-core-build", "--target-dir", target_dir, "--locked", "--offline", "--release"]
    if features:
        command.extend(["--features", features])
    result = subprocess.run(command, cwd=app, capture_output=True, text=True)
    output = result.stdout + result.stderr
    assert (result.returncode == 0) == success, f"{features or 'default'}: exit {result.returncode}\n{output}"
    return output


def main():
    parent = Path(os.environ.get("CARGO_TARGET_DIR", SDK / "target")).resolve()
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="sv-core-build-test-", dir=parent) as temp:
        root = Path(temp)
        app = write_project(root)
        target_dir = root / "target"
        reuse_rule_build(target_dir, parent)
        triple = os.environ.get("CARGO_BUILD_TARGET") or subprocess.check_output(
            ["rustc", "--print", "host-tuple"], text=True).strip()
        filename = subprocess.check_output(["rustc", "--print", "file-names", "--target", triple, "--crate-type",
                                            "cdylib", "--crate-name", "checked_core", "-"], input="", text=True).strip()
        artifact = target_dir / triple / "release" / filename
        subprocess.run([TOOL / "sv-core-build", "--prepare-offline", "--locked", "--release", "--target-dir", target_dir,
                        "--target", triple], cwd=app, check=True)
        assert not artifact.exists()

        clock = run_build(app, target_dir, "host-clock", success=False)
        assert "sv-core-host-input" in clock and "Clock::now" in clock and "business/src/lib.rs:" in clock, clock
        for host_api in ("std::env::var_os", "std::fs::read", "std::net::TcpStream::connect", "getrandom::fill",
                         "std::thread::spawn", "std::thread::Builder::spawn", "std::thread::Scope::spawn"):
            assert f"error: Core uses {host_api}" in clock, clock
        for call in ("StdRng::from_os_rng()", "SeedableRng>::from_entropy()", "OsRng.try_next_u64()", "RandomState::new()",
                     "RandomState::default()", "RandomState = Default::default"):
            assert call in clock, clock
        assert "seed_from_u64" not in clock, clock
        assert clock.count("error: Core uses std::hash::RandomState::default") == 2, clock
        assert not artifact.exists()
        debug = run_build(app, target_dir, "debug-mutation", success=False)
        assert "sv-core-debug-mutation" in debug and "counter.replace(1)" in debug and "requests.fetch_add(" in debug, debug
        assert debug.count("error: Core uses a write through a lock guard") == 2, debug
        assert "*balance.lock().unwrap() += 1" in debug and "totals.write().unwrap().0 = 0" in debug, debug

        clean = run_build(app / "src", target_dir, "", success=True)
        assert artifact.is_file() and "warning: Core consumes hash collection iteration order" not in clean, clean
        unordered = run_build(app, target_dir, "unordered", success=True)
        observed = ("seats.keys().copied().collect", "seats.iter().enumerate()", "seats.iter().for_each(",
                    "seats.iter().find(", "seats.keys().next()", "seats.iter().max_by_key(", "fares.collect::<Result",
                    "failures.collect::<Result", "arrival_order.extend(", "Vec::from_iter(", "seats.iter().unzip()",
                    "by_fare.clone().collect::<BTreeMap", "HashMap::<_, _>::from_iter", "offers.extend(by_fare)",
                    "Vec<u64>) = seats.keys().copied().partition", "collect::<Box", "seats.keys().eq([&time])",
                    "once(&time).eq(seats.keys())", "seats.keys().peekable().peek()", "sum::<f64>()")
        warnings = unordered.split("warning: Core consumes hash collection iteration order")[1:]
        assert len(warnings) == len(observed), unordered
        for call in observed:
            assert any(call in warning for warning in warnings), unordered
        assert "let mut seat_ids:" not in unordered, unordered
        assert "let _by_seat" not in unordered, unordered
        vec_warning = next(warning for warning in warnings if "seats.keys().copied().collect" in warning)
        result_warning = next(warning for warning in warnings if "fares.collect" in warning)
        assert "expect(sv_core_unordered_iteration)" in vec_warning, vec_warning
        assert "ordered source" in result_warning and "expect(" not in result_warning, result_warning
        map_warning = next(warning for warning in warnings if "by_fare.clone().collect::<BTreeMap" in warning)
        assert "duplicate keys" in map_warning and "expect(sv_core_unordered_iteration)" in map_warning, map_warning

        built_at = artifact.stat().st_mtime_ns
        stale = run_build(app, target_dir, "ordered-source", success=False)
        assert "this lint expectation is unfulfilled" in stale and "unique seat IDs are sorted" in stale, stale
        assert artifact.stat().st_mtime_ns == built_at

        # Reuse the successful selection and build cache after changing only the external business crate.
        (root / "business/src/lib.rs").write_text("pub fn quote(_: u64) -> u64 { u64::from(std::process::id()) }\n")
        rebuilt = run_build(app, target_dir, "unordered", success=False)
        assert "error: Core uses std::process::id" in rebuilt and "business/src/lib.rs:" in rebuilt, rebuilt
        assert artifact.stat().st_mtime_ns == built_at
        print("Prepared the checker and passed 6 offline Core build cases: host inputs, conditional debug, sorted keys, "
              "hash-order warnings, stale expectation, changed dependency on a warm rebuild")


if __name__ == "__main__":
    main()
