# Porting Sega Dreamcast

**Port broadly, verify deeply.** Read [PLAN.md](PLAN.md) for scope and
[ROADMAP.md](ROADMAP.md) for the next subsystem. Deliver substantial,
integrated pieces of the Rust machine. A passing probe is a checkpoint,
not a reason to stop or ask for the next task.

## Commands

- `mise run check` runs the ROM-free checks. Use [quality checks](docs/quality.md)
  for release benchmarks and profiling.
- For frozen gameplay only, find suites with `mise run lab -- suite list`.
  Review trusted paths in `retroflux.local.toml`, then `mise run build:export`
  and `mise run doctor`. Use the plan's IDs for a focused replay:
  `mise run lab -- --local retroflux.local.toml suite run --suite NAME --case ID`.
  Run `mise run verify` for full acceptance.

## Conventions

- This is a source-guided port, not clean-room research. The frontend policy
  does not apply. Read the pinned Flycast implementation across the subsystem,
  including callers, timing and reset. Record revision, license, attribution
  and file-specific notices. Port behavior into idiomatic Rust; don't copy code.
- Define scope from the subsystem, not the first program's execution trace.
  Write failing tests for related behaviors, implement them together and
  integrate early. Cover the full device protocol, not just the registers
  touched by a pilot. Keep going through the agreed milestone.
- Use `retroflux-cpu` and `retroflux-dsp` for shared mechanics. Keep guest
  semantics local. Exercise the same production paths in tests, probes,
  the native SDK and libretro. No throwaway probe interpreter.
- Compare targeted workloads against pinned Flycast. Reduce the earliest
  difference to a regression test, fix the underlying behavior and rerun the
  affected probes. Report coverage, remaining gaps and measured performance.
  Check native/export parity, reset, restore and persistence separately.

## Boundaries

- Missing recordings or unstable reference output block the affected
  comparison, not subsystem work. Don't start a recording campaign by default.
  Reuse frozen inputs. For authorized new gameplay follow the [pilot guide](suites/gameplay/README.md):
  approved model player only, no scripts or offline substitute. Stop generation
  if unavailable. Review one named event and frame and confirm stable offline
  power-on self-replay before batching.
- Never special-case games, weaken comparisons or change pins to pass.
  Acceptance requires every frozen case on every agreed channel through the
  final frame. Probes, subsets and reference self-matches aren't parity.
  This holds for the interpreter, which is the reference. The recompiler may be
  loose about time, never about results: it has [checks of its own](docs/recompiler.md#what-has-to-be-right).
  Report revision, lock digest, matched/differing/blocked counts and the first
  mismatch with replay command. Missing coverage is blocked.
- Keep ROMs, saves, recordings, binaries, private paths, endpoints and
  credentials out of Git.
