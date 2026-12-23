# Apple GL pilot: frame 4,576

**Still blocked.** Moving a draw boundary reproduced both recorded video hashes
on desktop OpenGL 4.1 (Metal 91.7). The difference is in a textured,
alpha-blended triangle. This is a way to trigger the same result, not evidence
that the original runs submitted different draws or that the driver is at fault.
See the [pilot handoff](../suites/gameplay/README.md#source-build-isolation)
for the unchanged-stream failures and Flycast revision.

## Reduction

A standalone CGL diagnostic consumed the saved command stream from 4,500,
keeping uploads and state but skipping draws before 4,576. It supplied the
presentation framebuffer and reserved object names in place of startup. It
skipped unavailable startup bindings and vertex attribute setup with no VAO
bound. The reduced run reported no GL errors. It ran neither guest code nor
the candidate. The final nearest blit reverses Y: top-left (606, 189) is
(606, 189) in the scene FBO and (606, 290) in the presentation FBO.

Count both draw arrays and draw elements from one, resetting at the frame
boundary. Of 800 calls, **draw 752** submits 14 triangles (`GL_TRIANGLES`,
42 unsigned 32-bit indices at byte offset 50,144). Triangle 5 starts at
50,192. Split the call into two consecutive indexed draws without changing
state, order or index bytes. Compare the final video using the original
capture layout and BLAKE3, not intermediate readbacks.

| Draw 752 | RGB at (606, 189) | Whole video observation |
| --- | --- | --- |
| Original 42 indices | 10, 14, 16 | Control |
| 12 then 30 (before triangle 5) | 10, 14, 16 | Control |
| 15 then 27 (after triangle 5) | 10, 13, 16 | Recorded alternate |
| Omitted | 157, 158, 158 | Background at this pixel only |

The two recorded observations differ only in that green byte. Reading the
scene after every draw also changed two unrelated pixels in the diagnostic,
so use such reads to locate writes, not to validate whole frames.

With all other draws skipped, clear to the measured background and disable
depth, stencil and culling. The complete draw still gives green 14; triangle
5 alone gives 13. Neither prior geometry nor the final blit is needed to
explain the sensitivity to grouping.

## Resources and shader

- The index range and all referenced 56-byte vertex records fit the current
  uploads. Only triangle 5 contains the pixel center. Its projected texture
  coordinates have a positive divisor. The scene FBO is complete; its color
  texture is distinct from both sampled textures.
- Program 14 in this stream uses GLSL 1.50, flat base and offset colors,
  `textureProj` with implicit derivatives, RGB modulation, texture alpha,
  table fog and a logarithmic fragment depth. No shader alpha test or shader
  dithering is active. Blending uses source alpha and one minus source alpha.
- Unit 0 has all seven RGBA 5:5:5:1 upload levels from 64×64 through 1×1,
  clamp-to-edge, linear magnification, linear mipmap interpolation with
  linear filtering, zero LOD bias and 2× anisotropy. Unit 1 has a fully
  uploaded 128×2 red fog table with linear filtering and clamp-to-edge.
  There is no evident missing mip, out-of-range vertex fetch or feedback loop.

In a separate unblended RGBA32F target, both groupings gave source green
8.082845 and alpha 245.812503 on a 0–255 scale. Blending those values over
158 in real arithmetic gives **13.48427**, close to the 13/14 rounding
boundary. This does not measure internal precision on the original normalized
target. With anisotropy set to 1×, both isolated variants gave (5, 8, 10)
with full alpha. That changes the sample substantially, so it does not isolate
anisotropy as the cause or provide a reference fix.

## Next test

Keep the normalized target and compare the two groupings with a synthetic
texture and geometry. Vary one factor at a time: implicit versus explicit
texture gradients, sampled versus fixed alpha, and hardware blending versus
a shader calculation over the known constant background. Check whether a
fixed grouping can still vary across fresh contexts. The split test alone
does not establish why identical submissions occasionally diverge. Keep exact
comparison, both pins and the freeze block unchanged.
