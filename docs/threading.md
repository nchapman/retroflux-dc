# Threads and when state is valid

The thread that calls the core runs the SH-4, timers and DMA, and follows
display lists as far as to know where they end. Four workers help it. The guest, saved states, video and audio are the
same whatever the host's scheduling, and every worker is at rest when a public
call returns, even after a fault or a panic.

| Worker | Works on | Host thread meets it at |
| --- | --- | --- |
| `dc-render`, `src/pvr/overlap.rs` | A latched copy of registers, passes and changed VRAM | `Pvr::land`, `land_at`, `finish_render` |
| `dc-lists`, `src/pvr/ta/ahead.rs` | Copies of what has arrived of a display list | When a pass is parsed (usually by `dc-render`) or at field end |
| `dc-sound`, `src/sound/deferred.rs` | The sound state itself, ahead of the clock | `Deferred::settle`, `irq` |
| `dc-disc`, `src/gdrom/media.rs` | Compressed hunks of an unchanging image | `Cache::load` |

## Rules

| State | Valid | If a path forgets |
| --- | --- | --- |
| VRAM | After `land`, or `land_at` for one longword. Between the guest's end of render and that, the picture may or may not be there. | `Vram` panics. For single longwords only debug builds check. |
| Shown picture | After `finish_render`: before a new render, a change of display address, line 0 and the end of the field. | Compare a fast and a slow worker, as `src/pvr/tests/snapshot.rs` does. |
| Sound RAM and registers | After `settle`, which takes the worker back to the exact tick. | The state is absent, or `Wave` panics. |
| Sound bit of ISTEXT | Whenever a mask can deliver it, on register reads and at the end of the field. | `sample_sound_irq` in `src/board.rs` is the one place that skips it. |
| Main RAM | Always. No worker touches it. | |
| Timers and device clocks | At a deadline. Between them the SH-4 runs ahead; see `src/board/ahead.rs`. | Accesses that need the clock end the run first. |

Never branch on whether a worker has finished unless both ways give the guest
the same result. `Board::begin_field` starts them and `Board::end_field`
stops them; a new worker belongs there too.

`dc-lists` shares one `retroflux-worker` queue across machines. A batch is a
sealed chunk of bursts and a reference to just that pass's parser and geometry.
The SH-4 still tracks list ends as the bursts arrive, even if the helper runs
inline. At field end the queue drains, but unfinished lists keep their geometry.
If the worker stops, a pass can be parsed again from its original bursts; no
partial result is used.

## Failures

A worker's panic reaches the caller once. The machine then returns errors until
it is reset. Machines may share a GPU device and a disc: a renderer that another
machine's panic left half updated is built again, and a hunk that breaks the
decoder is only unreadable.

## Cost

Milliseconds per field over whole recordings of ten games on an M4 Max, before
the disc worker read eight hunks ahead:

| | Host thread |
| --- | ---: |
| Whole field | 1.2 to 3.6 |
| Waiting for a render due now | 0.17 to 0.30 in Gunbird 2 and Street Fighter Alpha 3, 0.10 in Power Stone, else below 0.04 |
| Waiting for a render not due yet | up to 0.025 |
| Latching a render, storing its picture | 0.02 to 0.05 |
| Sound: waiting, repeating, backlog | 0.01 to 0.07 |
| Waiting for the disc | 0.03 to 0.09; reading eight ahead removes 60 to 90% |

The rest is work that the host thread does itself, mostly SH-4 instructions.
