#!/bin/sh
set -eu

# Cargo and cc-rs invoke this file as the target compiler after the setup below.
if [ -n "${AGENTFLOW_ZIG_TARGET:-}" ]; then
    exec zig cc -target "$AGENTFLOW_ZIG_TARGET" "$@"
fi

case "${1:-}" in
    aarch64-unknown-linux-musl)
        AGENTFLOW_ZIG_TARGET=aarch64-linux-musl
        ;;
    x86_64-unknown-linux-musl)
        AGENTFLOW_ZIG_TARGET=x86_64-linux-musl
        ;;
    *)
        printf '%s\n' 'Usage: tools/build-musl.sh {aarch64-unknown-linux-musl|x86_64-unknown-linux-musl}' >&2
        exit 2
        ;;
esac

script=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)/build-musl.sh
host=$(rustc -vV | sed -n 's/^host: //p')
linker=$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld
if [ ! -x "$linker" ]; then
    printf '%s\n' 'The selected Rust toolchain does not provide rust-lld for this host.' >&2
    exit 1
fi
export AGENTFLOW_ZIG_TARGET
export CRATE_CC_NO_DEFAULTS=1
# rust-lld links the Rust target's CRT, so C objects need no separate Zig runtime.
sqlite_flags='-O2 -fPIC -fno-sanitize=all'
case "$1" in
    aarch64-unknown-linux-musl)
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$linker"
        export CC_aarch64_unknown_linux_musl="$script"
        export AR_aarch64_unknown_linux_musl='zig ar'
        export CFLAGS_aarch64_unknown_linux_musl="$sqlite_flags"
        ;;
    x86_64-unknown-linux-musl)
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$linker"
        export CC_x86_64_unknown_linux_musl="$script"
        export AR_x86_64_unknown_linux_musl='zig ar'
        export CFLAGS_x86_64_unknown_linux_musl="$sqlite_flags"
        ;;
esac
export CC_SHELL_ESCAPED_FLAGS=1
exec cargo rustc --release --locked --offline -p agentflow --target "$1" -- -C linker-flavor=ld.lld
