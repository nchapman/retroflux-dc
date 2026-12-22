# Porting Sega Dreamcast

**Emulator ports are NOT clean-room reimplementations.** Read the pinned
upstream emulator source and use it to port behavior into idiomatic Rust.
The frontend research policy does not apply to emulator cores. Record the
revision, license and attribution; respect file-specific terms and notices.
Do not copy reference code.

Start implementing a working power-on path early. Use targeted probes and
frozen replay to check the implementation, not as a prerequisite to understanding
every device. Reuse existing pilots; don't wait for a full recording campaign.

Read [PLAN.md](PLAN.md) for scope and [ROADMAP.md](ROADMAP.md) for the next
milestone. Keep one Rust machine behind the native SDK and libretro export.
The starter bar and tone test the wiring, not the target hardware.

## Start with Retroflux Lab

- Run `mise run check` for ROM-free checks and `mise run lab -- suite list` to
  find existing suites. Reuse frozen inputs; replay needs no AI or saves.
- If there’s no baseline, follow [gameplay verification](suites/gameplay/README.md).
  Pin one trusted reference build and mode. Use `suite generate` with the
  approved AI playtester (`--player model`). Project trials need `--endpoint`;
  standalone plans can use `--env-file .env`. If unavailable, stop. Don’t
  substitute scripts or the offline default. Put startup hints in the goal.
- Inspect and watch one pilot before batching. Label a gameplay event and
  frame, freeze it and confirm the reference matches itself offline.

## Port one behavior at a time

Build the candidate at the path in `retroflux.local.toml` before comparing.
With trusted local paths and a frozen suite, run:

```sh
mise run lab -- --local retroflux.local.toml doctor
mise run lab -- --local retroflux.local.toml suite run --suite NAME --case ID
```

Use the suite and case IDs from the plan. Start at power-on. Find the first
difference, add a failing test, fix the machine behavior and replay. Never
special-case a game, weaken comparisons or change pins to make a test pass.

## Done for the declared scope

- `mise run check` passes. Check native/export parity and required reset,
  state and save behavior separately.
- `mise run lab -- --local retroflux.local.toml verify` matches **every** frozen
  acceptance case on every agreed channel through the final frame. A fast
  subset or reference self-match is not candidate parity.
- Report revision, lock digest and matched/differing/blocked counts. Give the
  first mismatch and replay command for failures. Missing coverage is blocked.

Keep ROMs, saves, recordings, binaries, private paths, endpoints and
credentials out of Git.
