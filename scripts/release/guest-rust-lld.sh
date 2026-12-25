# shellcheck shell=bash
#
# Sourced inside the guest by the power-cut and reboot lanes
# (qualify-storage-power-cut.sh, qualify-oci-reboot.sh and
# qualify-discovery-reboot.sh), from the checkout, before their build.
#
# On arm64 Linux it links the build with rustup's bundled rust-lld. GNU ld
# needs more memory to link `bun` than the 6 GiB guest and its 6 GiB of swap
# have: the kernel killed it before the first power cut (#3198). rust-lld
# links the same binary in far less, and it's the linker `make test-linux`
# already uses there (#2928). Every other host is left alone, and so are
# flags already in the environment and a toolchain without rust-lld. It
# prints which linker the build gets, so the lane's log says.
reliaburger_guest_rust_lld() {
    local variable=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS sysroot gcc_ld
    [[ $(uname -s)/$(uname -m) == Linux/aarch64 ]] || return 0
    if [[ -n ${!variable+set} ]]; then
        echo "linker: $variable is already set to '${!variable}'; left alone"
        return 0
    fi
    sysroot=$(rustc --print sysroot 2> /dev/null) || sysroot=
    gcc_ld=$sysroot/lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld
    if [[ -z $sysroot || ! -x $gcc_ld/ld.lld ]]; then
        echo "linker: no rust-lld in the toolchain ($gcc_ld/ld.lld); the default linker links this build"
        return 0
    fi
    export "$variable=-Clink-arg=-B$gcc_ld -Clink-arg=-fuse-ld=lld"
    echo "linker: $gcc_ld/ld.lld ($("$gcc_ld/ld.lld" --version 2> /dev/null | head -n 1))"
}
reliaburger_guest_rust_lld
unset -f reliaburger_guest_rust_lld
