#!/usr/bin/env python3
"""Check AMD64 release artifacts on Linux. Native backing requires separate runner evidence."""

import argparse
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import re
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import uuid


class ValidationError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise ValidationError(message)


def is_amd64_elf(header):
    return header[:7] == b"\x7fELF\x02\x01\x01" and header[18:20] == b"\x3e\x00"


def runner_evidence(label):
    require(platform.system() == "Linux" and platform.machine() == "x86_64",
            "Use a Linux x86_64 runner for this validation.")
    # A translator can report x86_64 from uname. Inspect the interpreter the
    # kernel exposes and look for ARM CPU identification independent of uname.
    with Path(f"/proc/{os.getpid()}/exe").open("rb") as executable:
        require(is_amd64_elf(executable.read(20)), "The kernel exposes a non-AMD64 interpreter.")
    cpuinfo = Path("/proc/cpuinfo").read_text(encoding="utf-8")
    fields = {}
    for line in cpuinfo.splitlines():
        key, _, value = line.partition(":")
        fields.setdefault(key.strip(), value.strip())
    require(not {"CPU architecture", "CPU implementer", "CPU part"}.intersection(fields)
            and not any(Path("/sys/devices/system/cpu").glob("cpu[0-9]*/regs/identification/midr_el1")),
            "The kernel exposes ARM CPU identification. This runner is ineligible for native AMD64 validation.")
    require(fields.get("vendor_id") and "lm" in fields.get("flags", "").split(),
            "The kernel did not expose x86-64 CPU details. Check runner architecture and translation settings.")
    return {
        "label": label,
        "kernel": platform.release(),
        "machine": platform.machine(),
        "interpreter_elf": "x86_64",
        "cpu_vendor": fields["vendor_id"],
        "cpu_model": fields.get("model name"),
    }


def stage_verified_artifacts(directory, names, staging):
    checksums = {}
    for line in (directory / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        digest, separator, name = line.partition("  ")
        require(separator and re.fullmatch(r"[a-f0-9]{64}", digest) and name not in checksums,
                "SHA256SUMS contains a malformed or duplicate entry.")
        checksums[name] = digest
    verified = {}
    for name in names:
        require(name in checksums, f"SHA256SUMS is missing {name}.")
        contents = (directory / name).read_bytes()
        require(sha256(contents).hexdigest() == checksums[name], f"SHA-256 mismatch for {name}.")
        # The installers must consume the exact bytes that were checked.
        (staging / name).write_bytes(contents)
        verified[name] = checksums[name]
    return verified


class Fixture:
    def __init__(self, root):
        self.root = root
        home = root / "home"
        home.mkdir(mode=0o700)
        self.env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": str(home),
            "TMPDIR": str(root),
            "LC_ALL": "C",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
        }

    def command(self, *args):
        return subprocess.run(args, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                              text=True, capture_output=True, timeout=120)

    def run(self, *args, code=0):
        result = self.command(*args)
        require(result.returncode == code,
                f"{args[0]} returned {result.returncode}, expected {code}.\n"
                f"{result.stdout}{result.stderr}".rstrip())
        return result.stdout.strip()

    def git(self, path, *args, code=0):
        return self.run("git", "-C", path, "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
                        "-c", "user.name=Release validation fixture", "-c", "user.email=fixture@example.invalid",
                        *args, code=code)


def validate_recovery(fixture, cli):
    primary = fixture.root / "primary"
    workers = fixture.root / "workers"
    state = fixture.root / "state"
    primary.mkdir()
    workers.mkdir()
    policy = fixture.root / "policy.toml"
    policy.write_text(f"[docker]\nenabled=false\n[execution]\nstate_dir={json.dumps(str(state))}\n",
                      encoding="utf-8")

    def agentflow(*args, code=0):
        return json.loads(fixture.run(cli, "--config", policy, "--json", *args, code=code))

    git = fixture.git
    git(primary, "init", "-qb", "main")
    (primary / "value").write_bytes(b"base\n")
    git(primary, "add", "value")
    git(primary, "commit", "-qm", "base")
    base = git(primary, "rev-parse", "HEAD")
    session = agentflow("--repo", primary, "worktree", "create", "--count", "5", "--root", workers)
    manifest = Path(session["manifest"])
    session_id = session["session_id"]
    pristine, dirty, left, right, missing = [Path(tree["path"]) for tree in session["worktrees"]]

    (dirty / "value").write_bytes(b"staged\n")
    git(dirty, "add", "value")
    (dirty / "value").write_bytes(b"unstaged\n")
    (dirty / "untracked").write_bytes(b"keep\n")
    for checkout, value in ((left, b"left\n"), (right, b"right\n")):
        (checkout / "value").write_bytes(value)
        git(checkout, "commit", "-qam", "change independently")
    left_head = git(left, "rev-parse", "HEAD")
    right_head = git(right, "rev-parse", "HEAD")
    git(left, "merge", "--no-edit", right_head, code=1)
    conflict = (left / "value").read_bytes()
    conflict_index = git(left, "ls-files", "-u")
    require(conflict_index, "The fixture failed to create an unresolved merge.")
    relocated = fixture.root / "relocated"
    missing.rename(relocated)

    # Simulate a stale journal for both a complete checkout and one with edits.
    content = json.loads(manifest.read_text(encoding="utf-8"))
    for item in content["worktrees"][:2]:
        item["state"] = "planned"
    manifest.write_text(json.dumps(content), encoding="utf-8")
    args = ("recover", "--manifest", manifest)
    expected = ["ready_to_adopt", "changes_preserved", "conflicted", "commits_preserved", "missing_checkout"]
    preview = agentflow(*args, code=1)
    require([w["state"] for w in preview["worktrees"][0]["workspaces"]] == expected,
            "The preview did not classify the five worktrees as expected.")
    require(json.loads(manifest.read_text(encoding="utf-8")) == content,
            "Preview changed the worktree journal.")

    run_id = str(uuid.uuid4())
    with closing(sqlite3.connect(state / "registry.sqlite3")) as db:
        seed_interruption(db, primary, base, manifest, session_id, pristine, run_id,
                          git(pristine, "branch", "--show-current"))
        preview = agentflow(*args, code=1)
        require(preview["orchestration"][0]["interrupted_tasks"] == ["expired"],
                "Preview did not report the interrupted task.")
        require(db.execute("SELECT state FROM orchestration_tasks").fetchone() == ("building",)
                and db.execute("SELECT state FROM runs").fetchone() == ("running",),
                "Preview changed the registry.")

        applied = agentflow(*args, "--apply", code=1)
        entries = applied["worktrees"][0]["workspaces"]
        require(entries[0]["manifest_reconciled"] and not entries[1]["manifest_reconciled"],
                "Recovery must adopt the pristine checkout and leave the dirty checkout journal untouched.")
        require(db.execute("SELECT state FROM orchestration_tasks").fetchone() == ("crashed",),
                "Recovery did not mark the task as crashed.")
        require(db.execute("SELECT finished_at IS NULL, interrupted_at IS NOT NULL FROM quality_assessments")
                .fetchone() == (1, 1), "Recovery did not mark the assessment as interrupted without finishing it.")
        require(db.execute("SELECT state FROM runs").fetchone() == ("interrupted",),
                "Recovery did not mark the Docker run as interrupted.")
        require(applied["docker"]["runs"][0]["resources"][0]["action"] == "engine_unavailable"
                and agentflow("status")["reserved"]["workloads"] == 1,
                "Recovery did not retain the reservation for the unavailable Engine.")

        repeated = agentflow(*args, "--apply", code=1)
        require(not repeated["worktrees"][0]["workspaces"][0]["manifest_reconciled"]
                and db.execute("SELECT count(*) FROM orchestration_events").fetchone() == (1,),
                "Applying recovery twice changed the reconciled state.")

    require(git(primary, "rev-parse", "HEAD") == base and not git(primary, "status", "--porcelain"),
            "Recovery changed the primary checkout.")
    require(git(pristine, "rev-parse", "HEAD") == base and git(dirty, "show", ":value") == "staged"
            and (dirty / "value").read_bytes() == b"unstaged\n"
            and (dirty / "untracked").read_bytes() == b"keep\n", "Recovery changed local worker edits.")
    require(git(left, "rev-parse", "HEAD") == left_head and git(right, "rev-parse", "HEAD") == right_head
            and git(left, "rev-parse", "MERGE_HEAD") == right_head and git(left, "ls-files", "-u") == conflict_index
            and (left / "value").read_bytes() == conflict, "Recovery changed worker commits or the merge conflict.")
    require((relocated / "value").read_bytes() == b"base\n", "Recovery changed the relocated checkout.")
    return {"preview_exit": 1, "apply_exit": 1, "repeat_exit": 1,
            "git_preserved": True, "interrupted_state_reconciled": True,
            "unavailable_reservation_retained": True, "idempotent": True}


def seed_interruption(db, primary, base, manifest, session_id, pristine, run_id, branch):
    # These records represent an abrupt exit in a registry created by the installed binary.
    with db:
        db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES (?,?,?,?)",
                   (session_id, str(manifest), "release-validation", "codex"))
        db.execute("INSERT INTO orchestration_tasks(session,id,worker,state,priority,cancel_requested) VALUES (?,?,?,?,?,?)",
                   (session_id, "expired", "worker-01", "building", 50, 0))
        db.execute("INSERT INTO quality_sessions VALUES (?,?,?,?,?)",
                   (session_id, str(manifest), str(primary / ".git"), base, "release-validation"))
        db.execute("INSERT INTO quality_assessments(id,session,subject,revision,protected_paths,gates) VALUES (?,?,?,?,?,?)",
                   (str(uuid.uuid4()), session_id, "worker-01", base, "[]", "[]"))
        db.execute("INSERT INTO projects VALUES (?,?)", ("fixture", str(primary / ".git")))
        db.execute("INSERT INTO sessions(id,project,repo,base,manifest) VALUES (?,?,?,?,?)",
                   (session_id, "fixture", str(primary), base, str(manifest)))
        db.execute("INSERT INTO workers VALUES (?,?,?,?)", (session_id, "worker-01", str(pristine), branch))
        db.execute('''INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state)
                      VALUES (?,?,?,?,?,?,?,?,?,?,?,?)''',
                   (run_id, "unavailable-engine", "fixture", session_id, "worker-01", base, "", "", "{}",
                    "build.sh", "test.sh", "running"))
        db.execute("INSERT INTO resources(run,role,kind,name,state) VALUES (?,?,?,?,?)",
                   (run_id, "build", "container", "fixture-build", "planned"))
        db.execute("INSERT INTO reservations(run,priority,cpu_millis,memory_bytes,storage_bytes) VALUES (?,50,250,134217728,0)",
                   (run_id,))


def run_case(kind, fixture, version, native, npm_file, wheel, incompatible):
    prefix = fixture.root / "install"
    cli = prefix / "bin/agentflow"
    wrong_architecture = "not applicable" if kind == "archive" else "not supplied"
    if kind == "archive":
        cli.parent.mkdir(parents=True)
        cli.write_bytes(native)
        cli.chmod(0o755)
        payload = cli
        installer = "native archive"
    elif kind == "npm":
        global_config = fixture.root / "global.npmrc"
        global_config.touch()
        options = ("npm", "install", "--global", "--offline", "--ignore-scripts", "--no-fund", "--no-audit",
                   "--cache", fixture.root / "npm-cache", "--userconfig", os.devnull,
                   "--globalconfig", global_config, "--prefix")
        fixture.run(*options, prefix, npm_file)
        if incompatible:
            denied = fixture.command(*options, fixture.root / "wrong-architecture", incompatible)
            require(denied.returncode != 0 and "EBADPLATFORM" in denied.stderr,
                    "npm did not reject the ARM64 package for a platform mismatch.")
            wrong_architecture = "rejected"
        payload = cli.resolve(strict=True)
        installer = f"npm {fixture.run('npm', '--version')} ({fixture.run('node', '--version')})"
    else:
        fixture.run(sys.executable, "-m", "venv", prefix)
        python = prefix / "bin/python"
        pip = (python, "-m", "pip", "--isolated", "--disable-pip-version-check")
        options = (*pip, "install", "--no-index", "--no-deps")
        fixture.run(*options, wheel)
        fixture.run(*pip, "check")
        if incompatible:
            denied = fixture.command(*options, incompatible)
            require(denied.returncode != 0 and "not a supported wheel" in denied.stderr,
                    "pip did not reject the ARM64 wheel for a platform mismatch.")
            wrong_architecture = "rejected"
        payload = Path(fixture.run(python, "-c", 'from agentflow_runtime import command; print(command("--version")[0])'))
        installer = f"{fixture.run(*pip, '--version').split(' from ')[0]} ({fixture.run(python, '--version')})"

    require(payload.resolve(strict=True).is_relative_to(prefix) and os.access(payload, os.X_OK),
            f"{kind} did not install an executable in its own prefix.")
    require(payload.read_bytes() == native, f"{kind} binary differs from the verified native archive.")
    require(fixture.run(cli, "--version") == f"agentflow {version}", f"{kind} reported an unexpected version.")
    return {"channel": kind, "installer": installer, "wrong_architecture_package": wrong_architecture,
            "recovery": validate_recovery(fixture, cli)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path, required=True, help="Directory containing release artifacts and SHA256SUMS")
    parser.add_argument("--version", required=True, help="AgentFlow candidate version, for example 0.1.0")
    parser.add_argument("--runner", required=True, help="Runner label to correlate with independent hardware evidence")
    args = parser.parse_args()
    try:
        require(args.runner.strip(), "Supply a runner label that can be matched to the hardware evidence.")
        require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?(?:\+[A-Za-z0-9.-]+)?", args.version),
                "Supply a valid release version.")
        evidence = runner_evidence(args.runner)
        artifacts_dir = args.artifacts.resolve(strict=True)
        stem = f"agentflow-{args.version}-x86_64-unknown-linux-musl"
        archive = f"{stem}.tar.gz"
        npm_file = f"agentflow-runtime-cli-linux-x64-{args.version}.tgz"
        wheel = f"agentflow_runtime-{args.version}-py3-none-linux_x86_64.whl"
        other = {
            "npm": f"agentflow-runtime-cli-linux-arm64-{args.version}.tgz",
            "python": f"agentflow_runtime-{args.version}-py3-none-linux_aarch64.whl",
        }
        artifacts = [archive, npm_file, wheel, *(name for name in other.values() if (artifacts_dir / name).is_file())]

        with tempfile.TemporaryDirectory(prefix="agentflow-amd64-") as scratch:
            root = Path(scratch).resolve()
            staging = root / "artifacts"
            staging.mkdir(mode=0o700)
            verified = stage_verified_artifacts(artifacts_dir, artifacts, staging)
            with tarfile.open(staging / archive, "r:gz") as package:
                member = package.getmember(f"{stem}/agentflow")
                require(member.isfile() and member.mode & 0o111, "The native archive lacks a regular executable.")
                with package.extractfile(member) as binary:
                    native = binary.read()
            require(is_amd64_elf(native), "The native archive is not a little-endian x86-64 ELF executable.")

            cases = []
            for kind in ("archive", "npm", "python"):
                directory = root / kind
                directory.mkdir(mode=0o700)
                fixture = Fixture(directory)
                wrong = other.get(kind)
                cases.append(run_case(kind, fixture, args.version, native, staging / npm_file, staging / wheel,
                                      staging / wrong if wrong in verified else None))
            git_version = fixture.run("git", "--version")
        print(json.dumps({
            "schema_version": 1,
            "runtime_checks": "passed",
            "native_amd64_validation": "requires_independent_runner_evidence",
            "agentflow_version": args.version,
            "runner": evidence,
            "git": git_version,
            "artifacts_sha256": verified,
            "binary_sha256": sha256(native).hexdigest(),
            "checks": cases,
        }, indent=2))
    except (ValidationError, OSError, ValueError, KeyError, IndexError, tarfile.TarError,
            sqlite3.Error, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"Validation failed: {error}\n")


if __name__ == "__main__":
    main()
