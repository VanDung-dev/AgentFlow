"""Invoke the native executable shipped inside this wheel."""

import os
from pathlib import Path
import sys


def command(*arguments: str) -> list[str]:
    """Return an argument vector suitable for subprocess.run."""
    binary = Path(__file__).resolve().parent / "bin" / "agentflow"
    return [os.fspath(binary), *arguments]


def main() -> None:
    argv = command(*sys.argv[1:])
    try:
        os.execv(argv[0], argv)
    except OSError as error:
        sys.exit(f"AgentFlow executable could not start ({error.strerror}).")
