"""What the demo harness takes from the shell it runs in: which darkmux, and
which environment it must not inherit.

darkmux refuses to start while a retired setting's env var is set
(`darkmux_types::config::RETIRED_SETTINGS`), and the
operator's own shell may still export one. The demo is isolated from the
ambient shell by design, so it drops them instead of failing on them.
"""
import json
import os
import re
import shutil
import subprocess
import sys

RETIRED_ENV = (
    "DARKMUX_CREW_DIR",
    "DARKMUX_NOTEBOOK_DIR",
    "DARKMUX_RADIO_ROUTER_PROFILE",
    "DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION",
    "DARKMUX_REMOTE_MAX_TOKENS_PER_STEP",
    "DARKMUX_REMOTE_STEP_BUDGET_POLICY",
    "DARKMUX_REMOTE_CONCURRENT_CAP",
)


def without_retired_env(env):
    """`env` (a dict) with every retired darkmux variable removed."""
    return {k: v for k, v in env.items() if k not in RETIRED_ENV}


def add_binary_flag(parser):
    parser.add_argument("--darkmux", default="darkmux",
                        help="the darkmux to build and serve the demo with; its version must be this checkout's "
                             "(default: the one on PATH)")


def demo_binary(binary, root):
    """(absolute path, version) of `binary`, refused unless it is `root`'s version. Why: #3807."""
    package = (root / "Cargo.toml").read_text().split("[package]", 1)[1]
    want = re.search(r'^version = "([^"]+)"', package, re.M).group(1)
    found = shutil.which(binary)
    got = _version(found) if found else None
    if got != want:
        built = root / "target" / "release" / "darkmux"
        what = f"{found} is darkmux {got}" if found else f"there is no darkmux at {binary!r}"
        sys.exit(f"{what}, and this checkout is {want}. Run `cargo build --release`, then pass --darkmux {built}")
    return os.path.abspath(found), got


def _version(binary):
    out = subprocess.run([binary, "--version"], capture_output=True, text=True).stdout.split()
    return out[1] if len(out) > 1 else None


def flow_schema(binary, env):
    """The flow schema version `binary` writes."""
    out = subprocess.run([binary, "flow", "status", "--json"], env=env, capture_output=True, text=True).stdout
    return json.loads(out)["schema_version"]
