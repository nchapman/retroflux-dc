# Retroflux DC

A Sega Dreamcast emulator core in Rust, ported from
[Flycast](https://github.com/flyinghead/flycast) for Retroflux and libretro.
It recompiles SH-4 code, or interprets it where that is not possible, interprets
the ARM7, draws on the GPU with Vulkan or OpenGL ES 3.1 and starts discs without BIOS files.

[Download the v0.1.0 technical preview](https://github.com/nchapman/retroflux-dc/releases/tag/v0.1.0).
Verify the ZIP against `SHA256SUMS`. Extract the library and its `.info` file
for your libretro frontend, then open your own Dreamcast CHD. The Android
library is not an APK. For complete source and offline build instructions,
use the matching `source-vendored.tar.gz` archive. Keep the GPL and notices.

Work in progress: it runs commercial games, but the interpreter still differs
from Flycast on frozen gameplay. See the [handoff](handoff.md) for speed
and known differences, the [port plan](PLAN.md) for scope and the
[roadmap](ROADMAP.md) for what comes next.

`src/system.rs` owns the machine, `src/lib.rs` adapts it to the
[Retroflux SDK](https://github.com/nchapman/retroflux-sdk/blob/98eee69f27833200c69f220af166a36c08170bc6/CORE_SDK.md),
`libretro/` exports the same implementation, and `gpu/` holds all driver calls.
The checks need no ROM or reference core, but drawing needs a Vulkan driver, or
one for OpenGL ES 3.1 on Linux.

Install mise and a C compiler/linker. On Linux also install `pkg-config`,
`libasound2-dev`, `libudev-dev` and graphics drivers such as
`mesa-vulkan-drivers`. macOS has no Vulkan of its own: `brew install
molten-vk`. Review `mise.toml`, then run:

```sh
mise trust
mise install
mise tasks
mise run check
mise run build:export
```

Run `mise run lab -- suite list` to see gameplay suites. The first Lab run
builds the pinned release with Cargo and caches it across projects. No global
install or sibling checkout is needed. For a trusted development build, set
`RETROFLUX_LAB` to its executable path.

The SDK and Lab are pinned together. Keep `Cargo.lock` under version control.
See [quality checks](docs/quality.md) for coverage, dependency audits,
advisory lints and ROM-free benchmark comparisons.
`mise run build:export` builds the locked workspace in release mode. Try the
export with the Retroflux frontend on PATH (Linux: use `.so`):

```sh
retroflux run --core target/release/libretroflux_dc_libretro.dylib --headless --frames 60
```

Exercise the built library and generate its RetroArch metadata with the
pinned Lab (Linux: use `.so`):

```sh
core=target/release/libretroflux_dc_libretro.dylib
mise run lab -- conformance --core "$core"
mise run lab -- core-info --core "$core" --metadata libretro/core-info.toml --output-dir target
```

Update the declarations as your core changes. These commands execute native
code in-process and do not qualify a release or prove RetroArch support.

Read [PLAN.md](PLAN.md) and [ROADMAP.md](ROADMAP.md) before implementing devices.
On macOS the pinned Lab wrapper selects `retroflux.macos.toml` by default.
`mise run verify` rebuilds the export and checks all 40 `shared-dc` NTSC
gameplay routes against Apple Silicon Flycast using the interpreter. These
are not neutral boots. `mise run doctor:public` checks public plans and pins,
as does CI with the explicit Mac project. Neither CI nor `check` proves parity.
Linux keeps its separate `retroflux.toml` Flycast pin and has no frozen suites.

Follow [gameplay verification](suites/gameplay/README.md) to restore the
private workspace and authorize trusted libraries in `retroflux.local.toml`.
Loading a core runs native code. To rebuild and reproduce one difference:

```sh
mise run build:export && mise run doctor &&
  mise run lab -- --local retroflux.local.toml suite run --suite shared-dc --case gunbird-2
```

Exit 1 means a replay difference; 2 means blocked. Keep binaries, firmware,
content, saves, recordings and credentials private.

## License

Retroflux DC is free software under the [GNU General Public License,
version 2 only](LICENSE) (`GPL-2.0-only`), without warranty. It is a port of
Flycast by flyinghead and contributors, derived from Reicast; see the
[port plan](PLAN.md) and `docs/` for revisions and file notices. The original
starter material retains its [MIT notice](NOTICE-Retroflux). Neither a Flycast
binary nor game content is included.
