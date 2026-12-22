# Record one Dreamcast pilot

The [NTSC preset](presets/ntsc.json) is a proposal, not a recording.
The [Linux probe](https://github.com/nchapman/retroflux/blob/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032/docs/clean-room.md#linux-hardware-playback)
reached the VMU screen, not gameplay. It did not test these exact options.

## macOS handoff

The Mac path has passed synthetic OpenGL readback and Lab checks, not a
Flycast pilot. **Stop after one reviewed self-replay.** No game emulation
work or batch generation is needed for this handoff.

Use a trusted sibling SDK checkout at `ba259c18b45d70130eb466f9e8d1089bd0a406c7`
with the Mac loader. From the port root in Bash:

```bash
(cd ../retroflux && cargo build --locked --release -p retroflux -p retroflux-lab)
export RETROFLUX_LAB="$PWD/../retroflux/target/release/retroflux-lab"
export PATH="$PWD/../retroflux/target/release:$PATH"
mise run build:export
mise run lab -- conformance --core target/release/libretroflux_dc_libretro.dylib
```

Obtain a trusted Apple Silicon Flycast libretro build and authorized US CHD.
Copy `retroflux.toml` to ignored `retroflux.macos.toml` once. In the copy,
set the real Mac source revision and binary SHA-256, and add
`workspace = ".retroflux/macos"` under `[project]`. Verify the preset options
against that revision. Use the local paths from step 3 below with `.dylib`
instead of `.so`. For the commands below, replace the `lab` function with
`lab() { mise run lab -- --project retroflux.macos.toml --local retroflux.local.toml "$@"; }`
and use `trial=.retroflux/macos/trials/drive-01`. Set `CORE` to the same Mac
library. Use standard GL Core, not order-independent transparency (GL 4.3).
Record the OS, GPU and observed API. Do not change the Linux pin.

## Linux recording host

1. Use Linux x86-64 with surfaceless Mesa EGL 1.5 and desktop GL Core
   (3.3 or newer; prior probe: Intel Mesa 26.3.2, GL 4.6). Lab uses automatic
   API negotiation, preferring GL. Log the actual API, GPU, driver, core
   package and settings with the trial. Do not silently mix renderers.
   The pinned Lab revision predates macOS OpenGL support.
2. Get the independently trusted Flycast libretro library identified in
   [retroflux.toml](../../retroflux.toml). Compare its SHA-256 before use.
   If unavailable, review a replacement build and its matching source before
   changing the pin. A build from the same source need not hash identically.
3. Copy [the example](../../retroflux.local.example.toml) to
   `retroflux.local.toml`. Point content at a private directory containing
   an authorized `Crazy Taxi 2 (USA).chd`. Keep it intact: Flycast requests
   a full path. Use built-in REIOS and an empty system/save environment.
   Confirm A1 has a fresh VMU. Assign A through D explicitly, not just
   `single_pad`: the last assignment triggers expansion discovery.
4. Review the options against the pinned `shell/libretro/libretro_core_options.h`
   and `option.cpp`. The preset disables threaded rendering and frame skip,
   requests vblank pacing, and maps digital R2 to throttle. Verify these
   settings on the actual core; source defaults are not replay evidence.

## Generate, inspect and watch

Use only an approved decision service authorized to see game screenshots.
Set the private decision URL in the shell. Do not use an offline player.

```sh
lab() { mise run lab -- --local retroflux.local.toml "$@"; }
lab suite generate --mode ntsc --trial drive-01 --case crazy-taxi-2 \
  --player model --endpoint "${DECISION_URL:?approved endpoint required}"
lab suite inspect --trial drive-01
```

Watch in a graphical session on the recording host with the same trusted library (`CORE`)
and Retroflux frontend. The recording carries the pad layout, not options.
Run from the project root in Bash:

```bash
trial=.retroflux/trials/drive-01
opts=() self=()
while IFS= read -r option; do
  opts+=(--set-option "$option")
  self+=(--candidate-option "$option")
done < <(
  python3 -c 'import json,sys; print(*json.load(open(sys.argv[1]))["reference_options"], sep="\n")' "$trial/plan.json"
)
retroflux run --core "$CORE" "${opts[@]}" \
  --replay-input "$trial/recordings/crazy-taxi-2.rfr" \
  "$trial/roms/Crazy Taxi 2 (USA).chd"
```

Require visible player-controlled acceleration and steering after the driver
selection. Record the observed event and step. Title screens, attract mode and
VMU prompts do not count. Retry a failed pilot in a fresh trial. If fresh
replays differ in video, audio or timing, save the first difference and stop;
check VMU state, clock, rendering and frame pacing before changing scope.

Only after review, run in the same shell. Both controller layouts are pinned
in the recording; the second Flycast instance needs its own option overrides.

```bash
lab suite freeze --trial drive-01
mise run lab -- suite run "$trial/lock.json" --reference "$CORE" \
  --candidate "$CORE" "${self[@]}" --verbose-core-logs
```

Hand off the trial identity, exact revisions, digests, event step, channel
results and replay command. Stop here. For later promotion, follow the
[project guide](https://github.com/nchapman/retroflux/blob/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032/docs/projects.md#prepare-a-new-trial)
to promote it separately. Self-replay is not candidate parity. Keep private
inputs, binaries, credentials, saves and trial files out of Git.
