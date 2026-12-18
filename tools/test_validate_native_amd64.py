"""Test the release verifier without installing packages or accessing a runner."""

from contextlib import redirect_stdout
from hashlib import sha256
import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import validate_native_amd64 as validation


AMD64_ELF = b"\x7fELF\x02\x01\x01" + b"\x00" * 11 + b"\x3e\x00"
ARM64_ELF = AMD64_ELF[:-2] + b"\xb7\x00"


class NativeValidationTests(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        self.root = Path(fixture.name)

    def probe_fixture(self, executable=AMD64_ELF, cpuinfo="vendor_id: GenuineIntel\nflags: lm\n", arm_register=False):
        proc = self.root / "proc"
        process = proc / str(os.getpid())
        process.mkdir(parents=True)
        (process / "exe").write_bytes(executable)
        (proc / "cpuinfo").write_text(cpuinfo, encoding="ascii")
        if arm_register:
            registers = self.root / "sys/devices/system/cpu/cpu0/regs/identification"
            registers.mkdir(parents=True)
            (registers / "midr_el1").write_text("0x1\n", encoding="ascii")

        with patch.object(validation.platform, "system", return_value="Linux"), \
             patch.object(validation.platform, "machine", return_value="x86_64"), \
             patch.object(validation, "Path", side_effect=lambda path: self.root / path.lstrip("/")):
            return validation.runner_evidence("fixture-runner")

    def test_x86_uname_with_arm_interpreter_is_rejected(self):
        with self.assertRaisesRegex(validation.ValidationError, "non-AMD64 interpreter"):
            self.probe_fixture(executable=ARM64_ELF)

    def test_x86_uname_with_arm_cpu_metadata_is_rejected(self):
        with self.assertRaisesRegex(validation.ValidationError, "ARM CPU identification"):
            self.probe_fixture(cpuinfo="vendor_id: GenuineIntel\nflags: lm\nCPU implementer: 0x41\n")

    def test_x86_uname_with_arm_kernel_register_is_rejected(self):
        with self.assertRaisesRegex(validation.ValidationError, "ARM CPU identification"):
            self.probe_fixture(arm_register=True)

    def test_matching_runtime_metadata_does_not_attest_hardware(self):
        evidence = self.probe_fixture()
        self.assertEqual(evidence["interpreter_elf"], "x86_64")
        stem = "agentflow-0.1.0-x86_64-unknown-linux-musl"
        archive = self.root / f"{stem}.tar.gz"
        with tarfile.open(archive, "w:gz") as package:
            member = tarfile.TarInfo(f"{stem}/agentflow")
            member.size = len(AMD64_ELF)
            member.mode = 0o755
            package.addfile(member, io.BytesIO(AMD64_ELF))
        npm_file = self.root / "agentflow-runtime-cli-linux-x64-0.1.0.tgz"
        wheel = self.root / "agentflow_runtime-0.1.0-py3-none-linux_x86_64.whl"
        npm_file.write_bytes(b"npm fixture")
        wheel.write_bytes(b"wheel fixture")
        sums = "".join(f"{sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in (archive, npm_file, wheel))
        (self.root / "SHA256SUMS").write_text(sums, encoding="ascii")

        def check_case(kind, fixture, version, native, staged_npm, staged_wheel, incompatible):
            self.assertEqual(staged_npm.read_bytes(), b"npm fixture")
            self.assertEqual(staged_wheel.read_bytes(), b"wheel fixture")
            # A change in the supplied artifact directory must not change an install's verified input.
            npm_file.write_bytes(b"replacement")
            return {"channel": kind}

        args = ["validate", "--artifacts", str(self.root), "--version", "0.1.0", "--runner", "fixture-runner"]
        stdout = io.StringIO()
        with patch.object(validation.sys, "argv", args), \
             patch.object(validation, "runner_evidence", return_value=evidence), \
             patch.object(validation, "Fixture"), \
             patch.object(validation, "run_case", side_effect=check_case), redirect_stdout(stdout):
            # Tool version collection is also simulated in this evidence-format test.
            validation.Fixture.return_value.run.return_value = "git fixture"
            validation.main()
        report = json.loads(stdout.getvalue())
        self.assertEqual(report["runtime_checks"], "passed")
        self.assertEqual(report["native_amd64_validation"], "requires_independent_runner_evidence")
        self.assertEqual([check["channel"] for check in report["checks"]], ["archive", "npm", "python"])

    def test_checksum_mismatch_prevents_staging(self):
        (self.root / "package").write_bytes(b"modified")
        (self.root / "SHA256SUMS").write_text(f"{'0' * 64}  package\n", encoding="ascii")
        staging = self.root / "staging"
        staging.mkdir()
        with self.assertRaisesRegex(validation.ValidationError, "SHA-256 mismatch"):
            validation.stage_verified_artifacts(self.root, ["package"], staging)
        self.assertEqual(list(staging.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
