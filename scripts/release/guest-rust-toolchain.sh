# shellcheck shell=bash
#
# Sourced inside the guest by the power-cut and reboot lanes
# (qualify-storage-power-cut.sh, qualify-oci-reboot.sh and
# qualify-discovery-reboot.sh), from the checkout, before guest-rust-lld.sh
# and their build.
#
# It builds the candidate with the compiler release builds pin (`toolchain:`
# in build.yml's build-binaries job; "Compiler baseline" in
# docs/releasing.md). The VM used to build with rustup's `stable`, whatever
# that was on the day, so the gate tested a compiler the release never used
# (#3201). This is the one place that names the guest's compiler:
# power-cut-vm.yaml installs the same version, and test_power_cut_reboot.py
# fails when either differs from build.yml.
#
# It exports RUSTUP_TOOLCHAIN, so every later `rustc` and `cargo` in the lane
# is the pinned one, and installs that toolchain when the VM hasn't got it (a
# VM made before a baseline bump). A RUSTUP_TOOLCHAIN already in the
# environment is left alone. Either way it prints the compiler's and cargo's
# versions, so the lane's log says what built the candidate.
reliaburger_guest_rust_toolchain() {
    local pinned=1.98.0
    local rustc_version cargo_version
    if [[ -n ${RUSTUP_TOOLCHAIN:-} ]]; then
        echo "compiler: RUSTUP_TOOLCHAIN is already set to '$RUSTUP_TOOLCHAIN'; left alone"
    else
        export RUSTUP_TOOLCHAIN=$pinned
        if ! rustup run "$pinned" rustc --version > /dev/null 2>&1; then
            echo "compiler: installing Rust $pinned"
            rustup toolchain install "$pinned" --profile minimal
        fi
    fi
    rustc_version=$(rustc --version)
    cargo_version=$(cargo --version)
    echo "compiler: $rustc_version, $cargo_version"
}
reliaburger_guest_rust_toolchain
unset -f reliaburger_guest_rust_toolchain
