# Dreamcast gameplay acceptance

On macOS `mise run lab -- suite list` selects [the Mac project](../../retroflux.macos.toml).
`shared-dc` is normal acceptance: 40 [NTSC gameplay routes](acceptance/shared-dc.json),
not neutral boots. Lab compares the interpreter to Apple Silicon Flycast
`6c979875` on video, audio and AV metadata. Linux still uses its own reference
and has no frozen suite. To inspect it explicitly on either host, use
`mise run lab -- --project retroflux.toml suite list`. Never mix those cores or locks.

## Restore on a new Mac checkout

Run `mise run doctor:public` to check the public pins. Create a private
`retroflux.local.toml` using [the Linux example](../../retroflux.local.example.toml)
as a template. Set `paths.reference` to the trusted Mac Flycast `.dylib`
matching the project SHA-256, `paths.candidate` to
`target/release/libretroflux_dc_libretro.dylib` and `paths.content` to the
exact approved disc library. Review every path before executing native code.

From the port root, set `DC_LIBRARY` to that same absolute library directory.
Only for a **new** ignored workspace, copy the approved recordings (not a
symlink) and review from the private regression archive. Link only the discs:

```sh
(
  set -eu
  src=../retroflux-sdk/regressions/dc
  work=.retroflux/macos/gameplay/shared-dc
  mkdir -p .retroflux/macos/gameplay
  mkdir "$work"
  cp -RL "$src/recordings" "$work/recordings"
  cp "$src/baseline.json" "$work/review.json"
  ln -s "${DC_LIBRARY:?set the absolute disc library path}" "$work/roms"
  mise run lab -- --local retroflux.local.toml suite freeze --suite shared-dc
)
```

Named freeze enforces the [approved lock digest](acceptance/shared-dc.sha256)
via `--expect-lock-sha256`. Stop on any difference; don't replace pins, retry
until green or generate new recordings. Skip restoration for an existing lock.

## Verify on macOS

```sh
mise run build:export && mise run doctor &&
  mise run lab -- --local retroflux.local.toml suite run --suite shared-dc --case gunbird-2
```

Always specify both suite and case; IDs can repeat across suites. `--fast`
instead of `--case gunbird-2` selects the pilot subset. `mise run verify`
rebuilds and runs the whole acceptance group. Exit 1 means a difference,
2 means blocked; a subset is not full parity.

## Earlier Dreamcast pilot (separate from shared-dc)

The [NTSC preset](presets/ntsc.json) is a proposal, not a recording.
The [Linux probe](https://github.com/nchapman/retroflux/blob/194efc530349aa5b44739b788c2f1c30e0092122/docs/clean-room.md#linux-hardware-playback)
reached the VMU screen, not gameplay. It did not test these exact options.

## macOS handoff

**Blocked: unstable power-on replay.** Do not freeze, promote or extend this
route until the divergence is understood. The private `drive-05` recording
uses the model's `drive-02` and `drive-03` prefixes (1,440 and 3,360 frames).
The model selected Cinnamon in Around Apple. The replay shows GO at 4,440,
Drive engaged and the taxi accelerating by 4,560, then the taxi alongside a
bus at 4,620. This 4,920-frame recording passed playtest's initial replay.

During the `drive-06` steering extension, a fresh power-on preview diverged
at **frame 4,604**, inside the unchanged prefix, before the new steering
inputs. The original error did not name a channel. Steering is unverified.
This trial has no frozen lock or acceptance result.

### Why the Mac pilot is blocked

Offline probes used the same 4,920 recorded inputs, not new gameplay. Of
374 power-on traces (six serial, 368 with parallel workers, including 48
varying the worker time zone), two differed from the serial baseline. Each
had one different video frame: 4,576 or 4,602. At 4,602 the red component of
pixel (258, 172) changed from 91 to 90. All audio and AV metadata matched.
This doesn't establish that parallelism is necessary for the failure.

To isolate boot variation, capture Flycast state after 4,499, then restore
that **same state** in independent initialized workers. Compare those workers
with each other, not against uninterrupted playback: restore itself changes
the first video observation at 4,500. In 512 fresh diagnostic restores, two
showed transient differences after that boundary:

- **4,604:** one pixel on the bus at (543, 185), top-left origin, changed
  from RGB (28, 27, 29) to (28, 26, 29). All 4,096 4 KiB system RAM page
  hashes, PCM bytes and AV metadata matched a control restore. Frame 4,605
  matched again.
- **4,580:** two pixels changed by one blue level each in another worker.

Two reads of each rendered image (packed BGRA and RGBA bytes) agreed on RGB.
The variation is present in the framebuffer, not just the Lab comparison.
The original rejected preview didn't retain pixels, so its exact delta is
unknown. Don't mask low bits, use a tolerance or retry until green. Preserve
the private evidence. Restores are diagnostic only, not acceptance.

### Source-build isolation

The diagnostic build used [Flycast 6c97987](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
Release, `LIBRETRO=ON`, `USE_VULKAN=OFF`, `USE_LUA=OFF`. It is not the
buildbot binary. Capture its own state after 4,499. Restore that state after
one startup step in each fresh process and replay through 4,700. The clean
and instrumented controls matched. The private probes wrapped libretro's
resolved GL calls below `core/rend/gles/gldraw.cpp` and `gles.cpp`.

Across 512 restores (eight workers at a time), all per-frame command
fingerprints matched the control, including draw order, geometry and index
buffer uploads, texture data and sampler settings, shader sources, uniform
values and tracked GL state. Three runs each differed on one video frame:
4,588 (one pixel), 4,657 (two) and 4,679 (one). Each changed component
moved by one level. Audio and AV metadata matched throughout.

**The same discrepancy occurs without running the game.** After identical
startup and restore, a second probe replaced emulation inside `retro_run`
with playback of a single private GL command stream for 4,500–4,700.
The stream includes uploaded bytes, object bindings, draws and presentation
boundaries. The player checked generated object IDs. Only video is compared
in this experiment; it generates no game audio. Of 512 independent playbacks,
510 matched all images and two differed for one frame each:

| Step | Pixel (x, y) | RGB change |
| --- | --- | --- |
| 4,555 | (147, 154) | (205, 192, 187) → (206, 192, 187) |
| 4,576 | (606, 189) | (10, 14, 16) → (10, 13, 16) |

At 4,576 the **entire alternate frame hash** matched the earlier buildbot
power-on discrepancy. Different guest execution isn't needed to reproduce
it. This isolates the failure to rendering the submitted work on this GL
path, not necessarily an Apple driver bug: undefined GL inputs or state,
shader precision and driver behavior still need to be distinguished. Next
reduce the 4,576 draw affecting that pixel and check its resources and shader
before changing the reference. Keep exact comparison and the Linux pin intact.

### Mac setup

Use [the Mac project](../../retroflux.macos.toml) for the Apple Silicon
buildbot core. Keep the Linux binary and its trials separate. The Mac run
used macOS 27.0.1, Apple M4 Max, desktop OpenGL 4.1 (Metal 91.7) and REIOS.
Use standard GL Core, not order-independent transparency (GL 4.3).

Use a trusted sibling SDK checkout at `ba259c18b45d70130eb466f9e8d1089bd0a406c7`
with the Mac loader. From the port root in Bash:

```bash
(cd ../retroflux && cargo build --locked --release -p retroflux)
(cd ../retroflux-sdk && cargo build --locked --release -p retroflux-lab)
export RETROFLUX_LAB="$PWD/../retroflux-sdk/target/release/retroflux-lab"
export PATH="$PWD/../retroflux/target/release:$PATH"
mise run build:export
mise run lab -- conformance --core target/release/libretroflux_dc_libretro.dylib
```

Use the trusted `.dylib` matching the Mac SHA-256 and the authorized US CHD.
Follow step 3 below for local authorization. In the replay commands use:

```bash
ulimit -Sn 4096
lab() { "$RETROFLUX_LAB" --project retroflux.macos.toml --local retroflux.local.toml "$@"; }
CORE=.retroflux/macos/cores/flycast_libretro.dylib
trial=.retroflux/macos/trials/drive-05
```

Do not use the Linux generation command on this build. `drive-01` stopped
at frame 1: the resumed checkpoint branch disagreed on AV metadata. Project
`generate` has no preview switch in this Lab revision. For new authorized
recordings use standalone `playtest --player model --env-file ../retroflux/.env
--preview replay --preview-jobs 8` with the plan's options, goal, choices,
hold and both controller layouts. This replays every preview from power-on.
Use fresh trial directories and `--prefix-input` for verified model prefixes
to stay within the ten-minute playtest limit. Never ignore a replay mismatch.

## Linux recording host

1. Use Linux x86-64 with surfaceless Mesa EGL 1.5 and desktop GL Core
   (3.3 or newer; prior probe: Intel Mesa 26.3.2, GL 4.6). Lab uses automatic
   API negotiation, preferring GL. Log the actual API, GPU, driver, core
   package and settings with the trial. Do not silently mix renderers.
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
trial=${trial:-.retroflux/trials/drive-01}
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

Name the CPU when this core is the candidate. The interpreter is the one that has
to match: `--candidate-option retroflux_dc_cpu=interpreter`. Add
`--candidate-option retroflux_dc_screen_copy=disabled` too. The recordings were
made without Flycast's framebuffer emulation, which leaves screens out of VRAM.

Hand off the trial identity, exact revisions, digests, event step, channel
results and replay command. Stop here. For later promotion, follow the
[project guide](https://github.com/nchapman/retroflux/blob/194efc530349aa5b44739b788c2f1c30e0092122/docs/projects.md#prepare-a-new-trial)
to promote it separately. Self-replay is not candidate parity. Keep private
inputs, binaries, credentials, saves and trial files out of Git.
