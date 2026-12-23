//! Derivative sharing is confined to a batch of non-overlapping fragments.
//! The GL driver can end a batch even when the conflict is elsewhere in
//! the tile, outside the 2×2 quad being sampled.
use super::{Material, Primitive};

fn compatible(a: Material, b: Material) -> bool {
    // As in Flycast's sorted draw grouping (ta_util.cpp and ta_ctx.h),
    // cull direction can change without a state change after sorting.
    a.list == b.list
        && a.tsp == b.tsp
        && a.tcw == b.tcw
        && a.clip == b.clip
        && (a.pcw ^ b.pcw) & 0x300ce == 0
        && (a.isp ^ b.isp) & 0xf400_0000 == 0
}

fn mask(p: &Primitive, [tx, ty]: [usize; 2]) -> [u32; 32] {
    let [l, t, r, b] = p.bounds;
    let mut rows = [0; 32];
    for y in t.max(ty)..b.min(ty + 32) {
        for x in l.max(tx)..r.min(tx + 32) {
            if p.covers(x as f32 + 0.5, y as f32 + 0.5) {
                rows[y - ty] |= 1 << (x - tx);
            }
        }
    }
    rows
}

pub(super) fn visit<'a>(
    draws: &[&'a Primitive<'_>],
    tile: [usize; 2],
    mut render: impl FnMut(&[&'a Primitive<'a>]),
) {
    for group in draws.chunk_by(|a, b| compatible(a.t.m, b.t.m)) {
        let m = group[0].t.m;
        if group.len() < 3
            || m.pcw & 8 == 0
            || m.tsp[0] >> 26 == 8
            || m.tsp[0] & 0x6000 == 0
            || !group.iter().any(|p| p.t.continues_strip)
        {
            render(group);
            continue;
        }
        let mut occupied = [0u32; 32];
        let mut start = 0;
        for (i, p) in group.iter().enumerate() {
            let rows = mask(p, tile);
            if occupied.iter().zip(rows).any(|(a, b)| a & b != 0) {
                render(&group[start..i]);
                start = i;
                occupied = rows;
            } else {
                for (a, b) in occupied.iter_mut().zip(rows) {
                    *a |= b;
                }
            }
        }
        render(&group[start..]);
    }
}
