#!/usr/bin/env python3
"""Package locally built release binaries without network access or installation hooks."""

import argparse
import base64
import csv
from hashlib import sha256
import io
import json
from pathlib import Path
import shutil
import struct
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = {
    "aarch64-apple-darwin": ("darwin", "arm64", "macosx_11_0_arm64"),
    "aarch64-unknown-linux-musl": ("linux", "arm64", "linux_aarch64"),
    "x86_64-unknown-linux-musl": ("linux", "x64", "linux_x86_64"),
}


def read_binary(target, path):
    data = path.read_bytes()
    if target == "aarch64-apple-darwin":
        if data[:12] != struct.pack("<III", 0xFEEDFACF, 0x0100000C, 0) or len(data) < 32:
            raise ValueError(f"{path} is not a thin macOS ARM64 executable")
        _, _, _, kind, commands, size, *_ = struct.unpack_from("<8I", data)
        if kind != 2 or size > len(data) - 32:
            raise ValueError(f"{path} has invalid Mach-O executable metadata")
        position = 32
        for _ in range(commands):
            cmd, length = struct.unpack_from("<II", data, position)
            if length < 8 or position + length > 32 + size:
                raise ValueError(f"{path} has invalid Mach-O load commands")
            if cmd == 0x32 and length >= 24:
                os_id, minimum = struct.unpack_from("<II", data, position + 8)
                if os_id == 1 and minimum <= 0x000B0000:
                    return data
            position += length
        raise ValueError(f"{path} must target macOS 11.0 or earlier")

    machine = 183 if target.startswith("aarch64-") else 62
    if len(data) < 64 or data[:7] != b"\x7fELF\x02\x01\x01":
        raise ValueError(f"{path} is not a little-endian ELF64 executable")
    kind, actual = struct.unpack_from("<HH", data, 16)
    start = struct.unpack_from("<Q", data, 32)[0]
    width, count = struct.unpack_from("<HH", data, 54)
    if actual != machine or kind not in (2, 3) or width != 56 or not count or start + count * width > len(data):
        raise ValueError(f"{path} has the wrong Linux CPU or invalid ELF headers")
    for offset in range(start, start + count * width, width):
        if struct.unpack_from("<I", data, offset)[0] == 3:  # PT_INTERP
            raise ValueError(f"{path} requires a dynamic Linux loader")
    return data


def native_archive(out, target, version, binary, license_text):
    name = f"agentflow-{version}-{target}"
    with tarfile.open(out / f"{name}.tar.gz", "x:gz") as archive:
        for filename, contents, mode in [("agentflow", binary, 0o755), ("LICENSE", license_text, 0o644)]:
            info = tarfile.TarInfo(f"{name}/{filename}")
            info.mode = mode
            info.size = len(contents)
            archive.addfile(info, io.BytesIO(contents))


def npm_package(out, platform, cpu, version, binary, license_text):
    base = ROOT / "packages/npm/package.json"
    metadata = json.loads(base.read_bytes())
    metadata.update(name=f"@agentflow-runtime/cli-{platform}-{cpu}", version=version, os=[platform], cpu=[cpu])
    with tempfile.TemporaryDirectory() as staging:
        stage = Path(staging)
        (stage / "bin").mkdir()
        (stage / "bin/agentflow").write_bytes(binary)
        (stage / "bin/agentflow").chmod(0o755)
        (stage / "package.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
        (stage / "LICENSE").write_bytes(license_text)
        global_config = stage / "global.npmrc"
        global_config.touch()
        subprocess.run([
            "npm", "pack", str(stage), "--offline", "--ignore-scripts", "--pack-destination", str(out),
            "--userconfig", "/dev/null", "--globalconfig", str(global_config), "--cache", str(stage / ".cache"),
        ], check=True, cwd=stage)


def python_wheel(out, platform, version, binary, license_text):
    name = f"agentflow_runtime-{version}"
    tag = f"py3-none-{platform}"
    dist = f"{name}.dist-info"
    files = {
        "agentflow_runtime/__init__.py": (ROOT / "packages/python/agentflow_runtime/__init__.py").read_bytes(),
        "agentflow_runtime/bin/agentflow": binary,
        f"{dist}/WHEEL": f"Wheel-Version: 1.0\nGenerator: agentflow\nRoot-Is-Purelib: false\nTag: {tag}\n".encode(),
        f"{dist}/METADATA": (
            f"Metadata-Version: 2.4\nName: agentflow-runtime\nVersion: {version}\n"
            "Summary: AgentFlow native executable and Python launcher\nRequires-Python: >=3.9\n"
            "License-Expression: MIT\nLicense-File: LICENSE\n\n"
        ).encode(),
        f"{dist}/entry_points.txt": b"[console_scripts]\nagentflow = agentflow_runtime:main\n",
        f"{dist}/licenses/LICENSE": license_text,
    }
    records = io.StringIO(newline="")
    writer = csv.writer(records)
    for path, value in files.items():
        digest = base64.urlsafe_b64encode(sha256(value).digest()).rstrip(b"=").decode("ascii")
        writer.writerow((path, f"sha256={digest}", len(value)))
    writer.writerow((f"{dist}/RECORD", "", ""))
    files[f"{dist}/RECORD"] = records.getvalue().encode()
    with zipfile.ZipFile(out / f"{name}-{tag}.whl", "x", zipfile.ZIP_DEFLATED) as wheel:
        for path, contents in files.items():
            info = zipfile.ZipInfo(path)
            info.create_system = 3
            info.external_attr = (0o100755 if path.endswith("/bin/agentflow") else 0o100644) << 16
            wheel.writestr(info, contents, zipfile.ZIP_DEFLATED)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target", help="Cargo target output directory")
    parser.add_argument("--out", type=Path, required=True, help="New directory for release artifacts")
    parser.add_argument("targets", choices=PLATFORMS, nargs="+")
    args = parser.parse_args()
    if len(set(args.targets)) != len(args.targets):
        parser.error("each target must be selected at most once")
    if shutil.which("npm") is None:
        parser.error("npm is required to assemble the npm tarballs")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    license_text = (ROOT / "LICENSE").read_bytes()
    try:
        binaries = {target: read_binary(target, args.target_dir / target / "release/agentflow") for target in args.targets}
        out = args.out.resolve()
        out.mkdir()
        for target, binary in binaries.items():
            platform, cpu, wheel_platform = PLATFORMS[target]
            native_archive(out, target, version, binary, license_text)
            npm_package(out, platform, cpu, version, binary, license_text)
            python_wheel(out, wheel_platform, version, binary, license_text)
        sums = [f"{sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in sorted(out.iterdir())]
        (out / "SHA256SUMS").write_text("".join(sums), encoding="ascii")
    except (OSError, ValueError, struct.error, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
