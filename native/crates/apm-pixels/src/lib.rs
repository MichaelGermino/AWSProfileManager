//! The background video's per-frame pixel work: NV12 → BGRA with downscaling, the NV12 → NV12
//! scaler that makes the 720p copy of a large video, the blur behind the app, and mean luminance.
//!
//! A crate of its own only so it can be built at `opt-level = 3` while the rest of the release
//! build stays at `"s"` (see the workspace `Cargo.toml`): these loops need loop vectorisation,
//! which `"s"` leaves out (4K → 720p is 5.7 ms a frame at `"s"`, 1.0 ms at 3). Building all of
//! `apm-ui` at 3 instead cost 2.6 MB of exe. No dependencies, no platform code.

/// One decoded NV12 frame (the decoders' native output): a Y plane and an interleaved UV plane at
/// One decoded NV12 frame (the decoders' native output): a Y plane and an interleaved UV plane at
/// half resolution, both `pitch` bytes per row.
pub struct Nv12<'a> {
    pub y: &'a [u8],
    pub uv: &'a [u8],
    pub pitch: usize,
    /// Visible size (the decoded surface can be taller, e.g. 1088 for 1080p).
    pub width: usize,
    pub height: usize,
    /// BT.709 (HD) rather than BT.601 (SD) colour.
    pub bt709: bool,
    /// 0–255 levels rather than video's 16–235.
    pub full_range: bool,
}

/// Convert NV12 to BGRA (alpha 255) at `ow` × `oh`, averaging each output pixel's block of source
/// pixels (a box filter, so downscaling does not alias). Doing this on the CPU is cheap because
/// the output is small: the work is one pass over the source, and it replaces Media Foundation's
/// video processor, which measured ~8 MB of extra buffers.
pub fn nv12_to_bgra(src: &Nv12, ow: usize, oh: usize, out: &mut Vec<u8>) {
    out.clear();
    out.resize(ow * oh * 4, 0);
    // (Y scale, R←V, G←U, G←V, B←U) in 1/256 units.
    let (ys, rv, gu, gv, bu, y0) = match (src.bt709, src.full_range) {
        (true, false) => (298, 459, -55, -136, 541, 16),
        (false, false) => (298, 409, -100, -208, 516, 16),
        (true, true) => (256, 403, -48, -120, 475, 0),
        (false, true) => (256, 359, -88, -183, 454, 0),
    };
    let to_bgra = |y: i32, u: i32, v: i32, px: &mut [u8]| {
        let c = ys * (y - y0);
        let (d, e) = (u - 128, v - 128);
        px[0] = ((c + bu * d + 128) >> 8).clamp(0, 255) as u8;
        px[1] = ((c + gu * d + gv * e + 128) >> 8).clamp(0, 255) as u8;
        px[2] = ((c + rv * e + 128) >> 8).clamp(0, 255) as u8;
        px[3] = 255;
    };
    let (w, h, pitch) = (src.width, src.height, src.pitch);
    if ow == w && oh == h {
        // 1:1 (a sharp background no larger than MAX_FRAME): straight conversion.
        for (row, line) in out.chunks_exact_mut(ow * 4).enumerate() {
            let yrow = &src.y[row * pitch..row * pitch + w];
            let uvrow = &src.uv[(row / 2) * pitch..(row / 2) * pitch + (w / 2) * 2];
            for (x, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let c = (x / 2) * 2;
                let (u, v) = if c + 1 < uvrow.len() { (uvrow[c] as i32, uvrow[c + 1] as i32) } else { (128, 128) };
                to_bgra(yrow[x] as i32, u, v, px);
            }
        }
        return;
    }
    // Source span [a, b) for each output column / row.
    let spans = |n_out: usize, n_in: usize| -> Vec<(usize, usize)> {
        (0..n_out)
            .map(|o| {
                let a = o * n_in / n_out;
                let b = ((o + 1) * n_in / n_out).max(a + 1).min(n_in);
                (a, b)
            })
            .collect()
    };
    let xs = spans(ow, w);
    let ys_ = spans(oh, h);
    let cw = w / 2;
    let ch = h.div_ceil(2);
    // Chroma spans: the half-resolution samples under each output pixel.
    let cxs: Vec<(usize, usize)> = xs.iter().map(|&(a, b)| (a / 2, b.div_ceil(2).min(cw).max(a / 2 + 1).min(cw.max(1)))).collect();
    // Column sums over the current block of source rows: one sequential, vectorisable pass per
    // source row, then a short horizontal sum per output pixel.
    let mut ycol = vec![0u32; w];
    let mut ucol = vec![0u32; cw.max(1)];
    let mut vcol = vec![0u32; cw.max(1)];
    for (oy, &(ya, yb)) in ys_.iter().enumerate() {
        ycol.iter_mut().for_each(|v| *v = 0);
        for row in ya..yb {
            for (acc, &v) in ycol.iter_mut().zip(&src.y[row * pitch..row * pitch + w]) {
                *acc += v as u32;
            }
        }
        let (ca, cb) = (ya / 2, yb.div_ceil(2).min(ch).max(ya / 2 + 1));
        ucol.iter_mut().for_each(|v| *v = 0);
        vcol.iter_mut().for_each(|v| *v = 0);
        for row in ca..cb {
            let line = &src.uv[row * pitch..row * pitch + cw * 2];
            for (c, pair) in line.as_chunks::<2>().0.iter().enumerate() {
                ucol[c] += pair[0] as u32;
                vcol[c] += pair[1] as u32;
            }
        }
        let (rows, crows) = ((yb - ya) as u32, (cb - ca) as u32);
        let line = &mut out[oy * ow * 4..(oy + 1) * ow * 4];
        for (ox, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (xa, xb) = xs[ox];
            let n = rows * (xb - xa) as u32;
            let ysum: u32 = ycol[xa..xb].iter().sum();
            let (cxa, cxb) = cxs[ox];
            let (u, v) = if cw > 0 && cxb > cxa {
                let cn = crows * (cxb - cxa) as u32;
                let us: u32 = ucol[cxa..cxb].iter().sum();
                let vs: u32 = vcol[cxa..cxb].iter().sum();
                (((us + cn / 2) / cn) as i32, ((vs + cn / 2) / cn) as i32)
            } else {
                (128, 128)
            };
            to_bgra(((ysum + n / 2) / n) as i32, u, v, px);
        }
    }
}

/// Scale NV12 to a tightly packed `ow` × `oh` NV12 frame (Y plane, then interleaved UV), averaging
/// each output sample's block of source samples. For the smaller copy of a large video: the same
/// filter playback uses, instead of Media Foundation's video processor (~130 MB more at 4K).
pub fn nv12_scale(src: &Nv12, ow: usize, oh: usize, out: &mut Vec<u8>) {
    let (cw, ch) = (ow / 2, oh / 2);
    out.clear();
    out.resize(ow * oh + cw * ch * 2, 0);
    let (y_out, uv_out) = out.split_at_mut(ow * oh);
    scale_plane::<1>(src.y, src.pitch, src.width, src.height, y_out, ow, oh);
    scale_plane::<2>(src.uv, src.pitch, src.width / 2, src.height.div_ceil(2), uv_out, cw, ch);
}

/// Box-scale one plane of `N`-byte samples (`w` × `h` samples, `pitch` bytes a row) into a packed
/// `ow` × `oh` plane. Runs on every frame of a 4K conversion (~2.5 ms there), so it keeps the
/// inner loops cheap: row sums in `u16` (vectorises twice as wide as `u32`), and no division per
/// pixel — each box is averaged with a 24-bit fixed-point reciprocal, exact for a flat box.
fn scale_plane<const N: usize>(src: &[u8], pitch: usize, w: usize, h: usize, out: &mut [u8], ow: usize, oh: usize) {
    // Most rows a `u16` sum of bytes can hold; a band taller than this (a source over 257× the
    // copy's height, so never in practice) averages its first 257 rows.
    const MAX_ROWS: usize = (u16::MAX / u8::MAX as u16) as usize;
    if w == 0 || h == 0 || ow == 0 || oh == 0 {
        return;
    }
    let span = |o: usize, n_out: usize, n_in: usize| {
        let a = o * n_in / n_out;
        (a, ((o + 1) * n_in / n_out).max(a + 1).min(n_in))
    };
    let xs: Vec<(usize, usize)> = (0..ow).map(|o| span(o, ow, w)).collect();
    // The reciprocal of each column's box size; recomputed only when a band's height changes.
    let mut recips = vec![0u64; ow];
    let mut recip_rows = 0;
    let mut col = vec![0u16; w * N];
    for (oy, line) in out[..ow * oh * N].chunks_exact_mut(ow * N).enumerate() {
        let (ya, yb) = span(oy, oh, h);
        let yb = yb.min(ya + MAX_ROWS);
        col.fill(0);
        for row in ya..yb {
            for (acc, &v) in col.iter_mut().zip(&src[row * pitch..row * pitch + w * N]) {
                *acc += v as u16;
            }
        }
        let rows = yb - ya;
        if rows != recip_rows {
            recip_rows = rows;
            for (r, &(xa, xb)) in recips.iter_mut().zip(&xs) {
                *r = (1u64 << 24).div_ceil((rows * (xb - xa)) as u64);
            }
        }
        // An exact 2:1 or 3:1 width (1440p and 4K to 720p): unrolled, one reciprocal for the row.
        if w == ow * 2 {
            sum_columns::<N, 2>(&col, line, recips[0]);
            continue;
        }
        if w == ow * 3 {
            sum_columns::<N, 3>(&col, line, recips[0]);
            continue;
        }
        for ((px, &(xa, xb)), &recip) in line.as_chunks_mut::<N>().0.iter_mut().zip(&xs).zip(&recips) {
            let mut sum = [0u32; N];
            for s in col[xa * N..xb * N].as_chunks::<N>().0 {
                for c in 0..N {
                    sum[c] += s[c] as u32;
                }
            }
            for c in 0..N {
                px[c] = ((sum[c] as u64 * recip + (1 << 23)) >> 24) as u8;
            }
        }
    }
}

/// One output row of [`scale_plane`] when every box is `K` columns wide.
fn sum_columns<const N: usize, const K: usize>(col: &[u16], line: &mut [u8], recip: u64) {
    for (px, block) in line.as_chunks_mut::<N>().0.iter_mut().zip(col.chunks_exact(N * K)) {
        for c in 0..N {
            let mut sum = 0u32;
            for k in 0..K {
                sum += block[k * N + c] as u32;
            }
            px[c] = ((sum as u64 * recip + (1 << 23)) >> 24) as u8;
        }
    }
}

/// Mean relative luminance (linear light, Rec. 709 weights) of a BGRA frame, sampled sparsely.
pub fn mean_luminance(px: &[u8]) -> f32 {
    static LINEAR: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    let table = LINEAR.get_or_init(|| std::array::from_fn(|i| (i as f32 / 255.0).powf(2.2)));
    let lin = |v: u8| table[v as usize];
    let (mut sum, mut n) = (0.0f32, 0u32);
    for c in px.as_chunks::<4>().0.iter().step_by(7) {
        sum += 0.0722 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.2126 * lin(c[2]);
        n += 1;
    }
    if n == 0 {
        0.0
    } else {
        sum / n as f32
    }
}

/// Approximate a Gaussian blur of standard deviation `sigma` (pixels) with two box blurs (a tent
/// filter; plenty for a background), separably, in place. `scratch` is reused between frames.
pub fn blur_bgra(px: &mut [u8], w: usize, h: usize, sigma: f32, scratch: &mut Vec<u8>) {
    if sigma < 0.5 || w < 2 || h < 2 {
        return;
    }
    // Two passes of width `2r+1` have variance 2·((2r+1)²−1)/12.
    let width = (6.0 * sigma * sigma + 1.0).sqrt();
    let r = (((width - 1.0) / 2.0).round() as usize).max(1);
    scratch.resize(px.len(), 0);
    let mut sums = Vec::new();
    for _ in 0..2 {
        box_pass(px, scratch, w, h, r, 4, w * 4); // along rows
        box_columns(scratch, px, w, h, r, &mut sums); // down columns
    }
}

/// The vertical box blur, a whole row at a time (a running sum per byte of the row), so memory is
/// walked in order. Reads `src`, writes `dst` (alpha set to 255).
fn box_columns(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, sums: &mut Vec<u32>) {
    let stride = w * 4;
    let div = (2 * r + 1) as u32;
    let mul = ((1u32 << 16) + div / 2) / div;
    let row = |y: usize| &src[y * stride..(y + 1) * stride];
    sums.clear();
    sums.resize(stride, 0);
    for i in 0..=2 * r {
        for (s, &v) in sums.iter_mut().zip(row(i.saturating_sub(r).min(h - 1))) {
            *s += v as u32;
        }
    }
    for y in 0..h {
        for (d, &s) in dst[y * stride..(y + 1) * stride].iter_mut().zip(sums.iter()) {
            *d = ((s * mul + (1 << 15)) >> 16) as u8;
        }
        let (add, sub) = (row((y + r + 1).min(h - 1)), row(y.saturating_sub(r)));
        for ((s, &a), &b) in sums.iter_mut().zip(add).zip(sub) {
            *s = *s + a as u32 - b as u32;
        }
    }
    for px in dst.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
}

/// One box blur along lines: `n` samples per line, `lines` lines; `step` bytes between samples,
/// `line_step` bytes between lines. Edges clamp. Reads `src`, writes `dst` (alpha set to 255).
fn box_pass(src: &[u8], dst: &mut [u8], n: usize, lines: usize, r: usize, step: usize, line_step: usize) {
    // Division by the window width as a multiply and shift.
    let div = (2 * r + 1) as u32;
    let mul = ((1u32 << 16) + div / 2) / div;
    let last = n - 1;
    for line in 0..lines {
        let base = line * line_step;
        let px = |i: usize| -> [u32; 3] {
            let o = base + i * step;
            [src[o] as u32, src[o + 1] as u32, src[o + 2] as u32]
        };
        let mut sum = [0u32; 3];
        for i in 0..=2 * r {
            let p = px(i.saturating_sub(r).min(last));
            for c in 0..3 {
                sum[c] += p[c];
            }
        }
        for i in 0..n {
            let o = base + i * step;
            dst[o] = ((sum[0] * mul + (1 << 15)) >> 16) as u8;
            dst[o + 1] = ((sum[1] * mul + (1 << 15)) >> 16) as u8;
            dst[o + 2] = ((sum[2] * mul + (1 << 15)) >> 16) as u8;
            dst[o + 3] = 255;
            let add = px((i + r + 1).min(last));
            let sub = px(i.saturating_sub(r));
            for c in 0..3 {
                sum[c] = sum[c] + add[c] - sub[c];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flat NV12 frame of one colour.
    fn flat_nv12(_w: usize, h: usize, pitch: usize, y: u8, u: u8, v: u8) -> (Vec<u8>, Vec<u8>) {
        let yp = vec![y; pitch * h];
        let mut uv = vec![0u8; pitch * h.div_ceil(2)];
        for row in uv.chunks_exact_mut(pitch) {
            for c in row.as_chunks_mut::<2>().0 {
                c[0] = u;
                c[1] = v;
            }
        }
        (yp, uv)
    }

    #[test]
    fn nv12_converts_and_downscales() {
        // Limited-range BT.709 white, black and a mid grey; pitch wider than the image.
        for (y, expect) in [(235u8, 255u8), (16, 0), (126, 128)] {
            let (yp, uv) = flat_nv12(64, 36, 80, y, 128, 128);
            let src = Nv12 { y: &yp, uv: &uv, pitch: 80, width: 64, height: 36, bt709: true, full_range: false };
            let mut out = Vec::new();
            for (ow, oh) in [(64, 36), (16, 9), (7, 5)] {
                nv12_to_bgra(&src, ow, oh, &mut out);
                assert_eq!(out.len(), ow * oh * 4);
                for px in out.chunks(4) {
                    for c in 0..3 {
                        assert!((px[c] as i32 - expect as i32).abs() <= 1, "y {y} -> {px:?} at {ow}x{oh}");
                    }
                    assert_eq!(px[3], 255);
                }
            }
        }
        // Pure red (BT.709 limited: Y 63, U 102, V 240) comes out red.
        let (yp, uv) = flat_nv12(32, 18, 32, 63, 102, 240);
        let src = Nv12 { y: &yp, uv: &uv, pitch: 32, width: 32, height: 18, bt709: true, full_range: false };
        let mut out = Vec::new();
        nv12_to_bgra(&src, 8, 4, &mut out);
        assert!(out[2] > 240 && out[1] < 15 && out[0] < 15, "{:?}", &out[..4]);
    }

    #[test]
    fn nv12_scale_halves_and_keeps_colour() {
        let (yp, uv) = flat_nv12(64, 36, 80, 100, 90, 200);
        let src = Nv12 { y: &yp, uv: &uv, pitch: 80, width: 64, height: 36, bt709: true, full_range: false };
        let mut out = Vec::new();
        nv12_scale(&src, 32, 18, &mut out);
        assert_eq!(out.len(), 32 * 18 + 16 * 9 * 2);
        assert!(out[..32 * 18].iter().all(|&v| v == 100));
        assert!(out[32 * 18..].chunks(2).all(|c| c == [90, 200]));
        // A left/right split averages at the seam only.
        let mut yp = vec![0u8; 8 * 4];
        for row in yp.chunks_mut(8) {
            row[4..].fill(200);
        }
        let uv = vec![128u8; 8 * 2];
        let src = Nv12 { y: &yp, uv: &uv, pitch: 8, width: 8, height: 4, bt709: true, full_range: false };
        nv12_scale(&src, 4, 2, &mut out);
        assert_eq!(&out[..4], &[0, 0, 200, 200]);
    }

    #[test]
    fn blur_keeps_flat_colour_and_alpha() {
        let (w, h) = (16, 9);
        let mut px: Vec<u8> = (0..w * h).flat_map(|_| [10u8, 20, 30, 0]).collect();
        let mut scratch = Vec::new();
        blur_bgra(&mut px, w, h, 3.0, &mut scratch);
        assert!(px.chunks(4).all(|c| c == [10, 20, 30, 255]));
    }

    #[test]
    fn blur_spreads_a_point() {
        let (w, h) = (21, 21);
        let mut px = vec![0u8; w * h * 4];
        let mid = (10 * w + 10) * 4;
        px[mid] = 255;
        let mut scratch = Vec::new();
        blur_bgra(&mut px, w, h, 2.0, &mut scratch);
        assert!(px[mid] < 255 && px[mid] > 0);
        assert!(px[mid + 4] > 0, "neighbour picks some up");
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use std::time::Instant;

    /// The per-frame cost of scaling 4K to the 720p copy.
    #[test]
    #[ignore]
    fn proxy_scale_cost() {
        let (w, h) = (3840usize, 2160usize);
        let y: Vec<u8> = (0..w * h).map(|i| (i * 7 % 251) as u8).collect();
        let uv: Vec<u8> = (0..w * h / 2).map(|i| (i * 13 % 241) as u8).collect();
        let src = Nv12 { y: &y, uv: &uv, pitch: w, width: w, height: h, bt709: true, full_range: false };
        let mut out = Vec::new();
        let n = 50;
        let t = Instant::now();
        for _ in 0..n {
            nv12_scale(&src, 1280, 720, &mut out);
        }
        eprintln!("4K -> 720p NV12 scale: {:?} a frame", t.elapsed() / n);
        let mut o = vec![0u8; 1280 * 720];
        let t = Instant::now();
        for _ in 0..n {
            scale_plane::<1>(&y, w, w, h, &mut o, 1280, 720);
        }
        eprintln!("  Y only: {:?}", t.elapsed() / n);
        let t = Instant::now();
        for _ in 0..n {
            scale_plane::<2>(&uv, w, w / 2, h / 2, &mut o, 640, 360);
        }
        eprintln!("  UV only: {:?}", t.elapsed() / n);
    }

    /// `cargo test -p apm-pixels --profile fastrel bench -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn frame_costs() {
        let (w, h, pitch) = (1280usize, 720usize, 1280usize);
        let y: Vec<u8> = (0..pitch * h).map(|i| (i * 7 % 251) as u8).collect();
        let uv: Vec<u8> = (0..pitch * h / 2).map(|i| (i * 13 % 241) as u8).collect();
        let src = Nv12 { y: &y, uv: &uv, pitch, width: w, height: h, bt709: true, full_range: false };
        let mut out = Vec::new();
        let mut scratch = Vec::new();
        let n = 100;
        for (ow, oh, sigma) in [(236usize, 132usize, 2.0f32), (1280, 720, 0.0), (1024, 576, 0.0)] {
            let t = Instant::now();
            for _ in 0..n {
                nv12_to_bgra(&src, ow, oh, &mut out);
            }
            let conv = t.elapsed() / n;
            let t = Instant::now();
            for _ in 0..n {
                blur_bgra(&mut out, ow, oh, sigma, &mut scratch);
            }
            let blur = t.elapsed() / n;
            let t = Instant::now();
            let mut l = 0.0;
            for _ in 0..n {
                l += mean_luminance(&out);
            }
            let lum = t.elapsed() / n;
            println!("{ow}x{oh}: convert {conv:?}, blur {blur:?}, luminance {lum:?} ({l})");
        }
    }
}
