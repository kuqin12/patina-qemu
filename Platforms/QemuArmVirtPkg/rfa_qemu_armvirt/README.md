# RF-A BL31 for QEMU Arm Virt

This crate builds the EL3 firmware (`bl31.bin`) for QEMU Arm Virt. It does not assemble the firmware image or run QEMU.

## Setup

Install [rustup](https://rustup.rs/) and the Cargo tools, then change to this directory from the repository root:

```sh
cargo +stable install --locked cargo-make cargo-binutils
cd Platforms/QemuArmVirtPkg/rfa_qemu_armvirt
```

[rust-toolchain.toml](rust-toolchain.toml) pins RF-A's nightly with `rust-src` and `llvm-tools`. Nightly is needed
to rebuild the Rust core libraries with PAC and BTI branch protection. [Cargo configuration](.cargo/config.toml)
selects `aarch64-unknown-none-softfloat`, so run the commands below from this directory without `--target`.

## Commands

| Command | Result |
| --- | --- |
| `cargo make` or `cargo make build` | Build and package the development image. |
| `cargo make -p release build` | Build and package the release image. |
| `cargo make check` | Check the development build without linking or packaging. |
| `cargo make -p release check` | Check the release build without linking or packaging. |
| `cargo build` | Build just the development ELF in Cargo's target-specific directory. |

Both profiles use the [default features](Cargo.toml): S-EL2, transfer-list handoff, pointer authentication, and
info-level logging.

## Outputs

The build task writes `bl31.bin` (raw firmware), `bl31.elf` (symbols for debugging), `bl31.map` (linker map), and
`bl31.dump` (disassembly) directly under `target/`. A later build replaces these four files. To keep separate images
or supply a platform build directory, set `CARGO_TARGET_DIR`:

```sh
CARGO_TARGET_DIR="$PWD/target/production" cargo make -p release build
```

Pass the resulting `bl31.bin` to TF-A as `BL31`.
