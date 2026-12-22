# Dreamcast milestones

- **Now:** ROM-free SDK machine and libretro export. The Mac Flycast pilot
  reached player-controlled acceleration but a power-on preview diverged at
  frame 4,604. Resolve reference stability before freezing. The Rust core
  does not yet execute Dreamcast software.
- **First evidence:** [one reviewed drive](suites/gameplay/README.md) and
  an independent offline self-replay. In parallel, run an original SH-4
  program to a framebuffer write and test [GPU readback](PLAN.md).
- **First boot:** CHD to program entry, first image and audio, then Maple
  and a player-controlled event. Bisect the earliest divergence before
  expanding coverage.
- **Acceptance:** freeze reviewed routes, exercise reset, state and VMU
  persistence separately, and report all matched, differing and blocked
  cases. Try a second GPU backend and the PSX integration only after the
  first path is reproducible.
