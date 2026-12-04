"""Build an external Rust consumer and exercise its session against a loopback model."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[2]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("directory", type=Path, help="new directory outside the repository")
parser.add_argument("--offline", action="store_true")
parser.add_argument("--registry", action="store_true",
                    help="use the published crates.io runtime (the default)")
args = parser.parse_args()
directory = args.directory.resolve()
if directory.exists() or ROOT in directory.parents:
    parser.error("pass a new directory outside the repository")
directory.mkdir()
app = directory / "consumer"
(app / "src").mkdir(parents=True)
flags = ["--offline"] if args.offline else []
locked = tomllib.loads((ROOT / "Cargo.lock").read_text())
registry = "registry+https://github.com/rust-lang/crates.io-index"
runtime = next(p for p in locked["package"] if p["name"] == "obf-agent-runtime" and p.get("source") == registry)
dependency = f'={runtime["version"]}'
(app / "Cargo.toml").write_text('''[package]
name = "export-consumer"
version = "0.1.0"
edition = "2021"

[dependencies]
obf-agent-runtime = "DEPENDENCY"
async-trait = "0.1"
futures = "0.3"
schemars = { version = "1", features = ["derive"] }
serde = { version = "1", features = ["derive"] }
anyhow = "1"
serde_json = "1"
tokio = { version = "1", features = ["rt", "macros", "time"] }
'''.replace('DEPENDENCY', dependency))
shutil.copyfile(ROOT / "Cargo.lock", app / "Cargo.lock")
smoke = Path(__file__).resolve().parent / "smoke"
for source in ("main.rs", "turn_handle.rs", "typed_output.rs"):
    shutil.copyfile(smoke / source, app / "src" / source)
shutil.copyfile(smoke / "run.mjs", app / "run.mjs")
env = os.environ.copy()
env["CARGO_TARGET_DIR"] = str(directory / "target")
# The child must not inherit an incremental target directory or compiler cache.
for var in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
    env.pop(var, None)
# Only the registry/toolchain may be shared with the product checkout.
def sandbox_profile(runtime=False):
    if sys.platform != "darwin":
        return []
    policy = "(version 1)(allow default)"
    policy += f"(deny file-read* file-write* (subpath {json.dumps(str(ROOT))}))"
    if runtime:
        policy += '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
    return ["sandbox-exec", "-p", policy]


def cargo(command, *argv, capture=False):
    return subprocess.run([*sandbox_profile(), "cargo", command, *flags, *argv], cwd=app,
                          env=env, check=True, stdout=subprocess.PIPE if capture else None)

cargo("metadata", "--format-version", "1", capture=True)
metadata = json.loads(cargo("metadata", "--locked", "--format-version", "1", capture=True).stdout)
for name in ("obf-agent-core", "obf-agent-providers", "obf-agent-runtime"):
    sources = [p["source"] for p in metadata["packages"] if p["name"] == name]
    if sources != [registry]:
        raise ValueError(f"expected {name} from crates.io, got {sources}")
for package in metadata["packages"]:
    if package["source"] is None and Path(package["manifest_path"]).resolve() != app / "Cargo.toml":
        raise ValueError(f"external path in consumer graph: {package['manifest_path']}")
cargo("build", "--locked")
exe = "export-consumer.exe" if os.name == "nt" else "export-consumer"
node = shutil.which("node")
if node is None:
    raise RuntimeError("Node.js is required to run the loopback fixture")
# The SDK has no product executable on PATH. Invoke only the fixture and the
# compiled consumer by absolute paths.
runtime_env = dict(env, PATH=str(directory / "empty-bin"))
(directory / "empty-bin").mkdir()
runtime_command = [
    *sandbox_profile(runtime=True), node, "run.mjs", directory / "target/debug" / exe,
]
# sandbox-exec itself must also be locatable after PATH is isolated.
if sys.platform == "darwin":
    runtime_command[0] = "/usr/bin/sandbox-exec"
subprocess.run(runtime_command, cwd=app, env=runtime_env, check=True)
