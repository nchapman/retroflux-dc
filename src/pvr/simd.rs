//! Cross-platform 4-lane f32 SIMD (`F32x4`) for PVR color/texture/blend math.
//! Uses NEON on aarch64, SSE2 on x86_64, and a portable scalar fallback elsewhere.
#![allow(
    unsafe_code,
    reason = "explicit NEON/SSE2 SIMD intrinsics for PVR pixel shading"
)]

#[cfg(target_arch = "aarch64")]
mod imp {
    use core::arch::aarch64::*;

    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct F32x4(float32x4_t);

    impl F32x4 {
        #[inline(always)]
        pub(crate) fn from_array(a: [f32; 4]) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vld1q_f32(a.as_ptr())) }
        }

        /// Convert each masked field of `bits` in place, without shifting it
        /// down. Masks must select at most 24 contiguous bits below bit 31.
        #[inline(always)]
        pub(crate) fn fields(bits: u32, masks: [u32; 4]) -> Self {
            // SAFETY: NEON is guaranteed available on aarch64 targets and `masks` has exact length 4.
            unsafe {
                let masks = vld1q_u32(masks.as_ptr());
                Self(vcvtq_f32_u32(vandq_u32(vdupq_n_u32(bits), masks)))
            }
        }

        #[inline(always)]
        pub(crate) fn to_array(self) -> [f32; 4] {
            let mut out = [0.0f32; 4];
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { vst1q_f32(out.as_mut_ptr(), self.0) };
            out
        }

        #[inline(always)]
        pub(crate) fn splat(v: f32) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vdupq_n_f32(v)) }
        }

        #[inline(always)]
        pub(crate) fn add(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vaddq_f32(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn sub(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vsubq_f32(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn mul(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vmulq_f32(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn div(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vdivq_f32(self.0, rhs.0)) }
        }

        /// Exact `a + (b - a) * f` (no FMA contraction, preserving exact scalar rounding).
        #[inline(always)]
        pub(crate) fn lerp(self, b: Self, f: f32) -> Self {
            self.add(b.sub(self).mul(Self::splat(f)))
        }

        /// Round half away from zero, matching Rust's `f32::round()`.
        #[inline(always)]
        pub(crate) fn round_away(self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(vrndaq_f32(self.0)) }
        }

        #[inline(always)]
        pub(crate) fn clamp01(self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe {
                let z = vdupq_n_f32(0.0);
                let o = vdupq_n_f32(1.0);
                // vminnmq/vmaxnmq match f32::clamp(0., 1.) for finite values.
                Self(vminnmq_f32(vmaxnmq_f32(self.0, z), o))
            }
        }

        /// Pack `[r, g, b, a]` in `[0, 1]` to `0xAARRGGBB` using f64*255 rounding
        /// (preserving exact half-byte side of `ta::pack`).
        #[inline(always)]
        pub(crate) fn pack_argb8(self) -> u32 {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe {
                let c = self.clamp01().0;
                let lo = vcvt_f64_f32(vget_low_f32(c));
                let hi = vcvt_high_f64_f32(c);
                let s = vdupq_n_f64(255.0);
                let r_lo = vcvtq_u64_f64(vrndaq_f64(vmulq_f64(lo, s)));
                let r_hi = vcvtq_u64_f64(vrndaq_f64(vmulq_f64(hi, s)));
                let r = vgetq_lane_u64(r_lo, 0) as u32;
                let g = vgetq_lane_u64(r_lo, 1) as u32;
                let b = vgetq_lane_u64(r_hi, 0) as u32;
                let a = vgetq_lane_u64(r_hi, 1) as u32;
                (a << 24) | (r << 16) | (g << 8) | b
            }
        }

        /// Unpack `0xAARRGGBB` to `[r, g, b, a]` divided by `255.0`.
        #[inline(always)]
        pub(crate) fn unpack_argb8(pixel: u32) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe {
                let lanes = [
                    (pixel >> 16) & 255,
                    (pixel >> 8) & 255,
                    pixel & 255,
                    pixel >> 24,
                ];
                let f = vcvtq_f32_u32(vld1q_u32(lanes.as_ptr()));
                Self(vdivq_f32(f, vdupq_n_f32(255.0)))
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use core::arch::x86_64::*;

    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct F32x4(__m128);

    impl F32x4 {
        #[inline(always)]
        pub(crate) fn from_array(a: [f32; 4]) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_loadu_ps(a.as_ptr())) }
        }

        /// Convert each masked field of `bits` in place, without shifting it
        /// down. Masks must select at most 24 contiguous bits below bit 31.
        #[inline(always)]
        pub(crate) fn fields(bits: u32, masks: [u32; 4]) -> Self {
            // SAFETY: SSE2 is guaranteed available on x86_64 targets and `masks` has exact length 4.
            unsafe {
                let masks = _mm_loadu_si128(masks.as_ptr().cast());
                Self(_mm_cvtepi32_ps(_mm_and_si128(
                    _mm_set1_epi32(bits as i32),
                    masks,
                )))
            }
        }

        #[inline(always)]
        pub(crate) fn to_array(self) -> [f32; 4] {
            let mut out = [0.0f32; 4];
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { _mm_storeu_ps(out.as_mut_ptr(), self.0) };
            out
        }

        #[inline(always)]
        pub(crate) fn splat(v: f32) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_set1_ps(v)) }
        }

        #[inline(always)]
        pub(crate) fn add(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_add_ps(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn sub(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_sub_ps(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn mul(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_mul_ps(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn div(self, rhs: Self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe { Self(_mm_div_ps(self.0, rhs.0)) }
        }

        #[inline(always)]
        pub(crate) fn lerp(self, b: Self, f: f32) -> Self {
            self.add(b.sub(self).mul(Self::splat(f)))
        }

        #[inline(always)]
        pub(crate) fn round_away(self) -> Self {
            Self::from_array(self.to_array().map(f32::round))
        }

        #[inline(always)]
        pub(crate) fn clamp01(self) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe {
                let z = _mm_setzero_ps();
                let o = _mm_set1_ps(1.0);
                Self(_mm_min_ps(_mm_max_ps(self.0, z), o))
            }
        }

        #[inline(always)]
        pub(crate) fn pack_argb8(self) -> u32 {
            let a = self.clamp01().to_array();
            let [r, g, b, al] = a.map(|n| (f64::from(n) * 255.0).round() as u32);
            (al << 24) | (r << 16) | (g << 8) | b
        }

        #[inline(always)]
        pub(crate) fn unpack_argb8(pixel: u32) -> Self {
            // SAFETY: NEON/SSE2 is guaranteed available on aarch64/x86_64 targets and array slices have exact length 4.
            unsafe {
                let iv = _mm_set_epi32(
                    (pixel >> 24) as i32,
                    (pixel & 255) as i32,
                    ((pixel >> 8) & 255) as i32,
                    ((pixel >> 16) & 255) as i32,
                );
                let fv = _mm_cvtepi32_ps(iv);
                Self(_mm_div_ps(fv, _mm_set1_ps(255.0)))
            }
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod imp {
    #[derive(Clone, Copy)]
    pub(crate) struct F32x4([f32; 4]);

    impl F32x4 {
        #[inline(always)]
        pub(crate) fn from_array(a: [f32; 4]) -> Self {
            Self(a)
        }
        /// Convert each masked field of `bits` in place, without shifting it
        /// down. Masks must select at most 24 contiguous bits below bit 31.
        #[inline(always)]
        pub(crate) fn fields(bits: u32, masks: [u32; 4]) -> Self {
            Self(masks.map(|mask| (bits & mask) as f32))
        }

        #[inline(always)]
        pub(crate) fn to_array(self) -> [f32; 4] {
            self.0
        }
        #[inline(always)]
        pub(crate) fn splat(v: f32) -> Self {
            Self([v; 4])
        }
        #[inline(always)]
        pub(crate) fn add(self, rhs: Self) -> Self {
            Self([
                self.0[0] + rhs.0[0],
                self.0[1] + rhs.0[1],
                self.0[2] + rhs.0[2],
                self.0[3] + rhs.0[3],
            ])
        }
        #[inline(always)]
        pub(crate) fn sub(self, rhs: Self) -> Self {
            Self([
                self.0[0] - rhs.0[0],
                self.0[1] - rhs.0[1],
                self.0[2] - rhs.0[2],
                self.0[3] - rhs.0[3],
            ])
        }
        #[inline(always)]
        pub(crate) fn mul(self, rhs: Self) -> Self {
            Self([
                self.0[0] * rhs.0[0],
                self.0[1] * rhs.0[1],
                self.0[2] * rhs.0[2],
                self.0[3] * rhs.0[3],
            ])
        }
        #[inline(always)]
        pub(crate) fn div(self, rhs: Self) -> Self {
            Self([
                self.0[0] / rhs.0[0],
                self.0[1] / rhs.0[1],
                self.0[2] / rhs.0[2],
                self.0[3] / rhs.0[3],
            ])
        }
        #[inline(always)]
        pub(crate) fn lerp(self, b: Self, f: f32) -> Self {
            self.add(b.sub(self).mul(Self::splat(f)))
        }
        #[inline(always)]
        pub(crate) fn round_away(self) -> Self {
            Self(self.0.map(f32::round))
        }
        #[inline(always)]
        pub(crate) fn clamp01(self) -> Self {
            Self(self.0.map(|n| n.clamp(0., 1.)))
        }
        #[inline(always)]
        pub(crate) fn pack_argb8(self) -> u32 {
            let [r, g, b, a] = self
                .0
                .map(|n| (f64::from(n.clamp(0., 1.)) * 255.).round() as u32);
            (a << 24) | (r << 16) | (g << 8) | b
        }
        #[inline(always)]
        pub(crate) fn unpack_argb8(pixel: u32) -> Self {
            Self([
                ((pixel >> 16) & 255) as f32 / 255.,
                ((pixel >> 8) & 255) as f32 / 255.,
                (pixel & 255) as f32 / 255.,
                (pixel >> 24) as f32 / 255.,
            ])
        }
    }
}

pub(crate) use imp::F32x4;

#[test]
fn simd_matches_scalar_rounding_and_packing() {
    for &px in &[0x0000_0000u32, 0xffff_ffff, 0x807f_01fe, 0x1234_5678] {
        let u = F32x4::unpack_argb8(px).to_array();
        assert_eq!(u, super::ta::unpack(px));
        assert_eq!(F32x4::from_array(u).pack_argb8(), super::ta::pack(u));
    }
    let a = [0.1f32, 0.5, 1.5, 2.5];
    let b = [0.9f32, 1.5, 2.5, 3.5];
    assert_eq!(
        F32x4::from_array(a).round_away().to_array(),
        a.map(f32::round)
    );
    let f = 0.375f32;
    let got = F32x4::from_array(a)
        .lerp(F32x4::from_array(b), f)
        .to_array();
    let exp = std::array::from_fn(|i| a[i] + (b[i] - a[i]) * f);
    assert_eq!(got, exp);
}

#[test]
fn fields_convert_in_place() {
    let masks = [0xf800, 0x07e0, 0x001f, 0x1_0000];
    for bits in (0..0x2_0000).step_by(37) {
        assert_eq!(
            F32x4::fields(bits, masks).to_array(),
            masks.map(|mask| (bits & mask) as f32)
        );
    }
}
