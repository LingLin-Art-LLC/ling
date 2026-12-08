//! Bilinear picture scaling for the window blit.

/// Blend two 0RGB pixels; `f` runs 0..=256.
#[inline(always)]
fn mix(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let rb = ((a & 0xFF00FF) * g + (b & 0xFF00FF) * f) >> 8 & 0xFF00FF;
    let gr = ((a & 0xFF00) * g + (b & 0xFF00) * f) >> 8 & 0xFF00;
    rb | gr
}

/// Source pixel, its neighbour and the blend weight for output pixel `i`.
fn map(i: usize, src: usize, dst: usize) -> (usize, usize, u32) {
    let p = (((2 * i + 1) * src * 128 / dst) as i64 - 128).max(0) as usize;
    let a = (p >> 8).min(src - 1);
    (a, (a + 1).min(src - 1), (p & 255) as u32)
}

/// Scale `src` (pixels, width, height) to `size` and write the visible part:
/// `dst` holds the rows on screen, `pitch` apart, drawn from column `x.0` for
/// `x.1` pixels; `at` is the scaled picture's position at that corner.
pub fn smooth(
    (fb, fw, fh): (&[u32], usize, usize),
    dst: &mut [u32],
    pitch: usize,
    x: (usize, usize),
    at: (usize, usize),
    size: (usize, usize),
) {
    let cols: Vec<_> = (0..x.1).map(|i| map(at.0 + i, fw, size.0)).collect();
    let rows = dst.len() / pitch;
    let band = rows.div_ceil(4).max(1);
    std::thread::scope(|s| {
        for (n, part) in dst.chunks_mut(band * pitch).enumerate() {
            let cols = &cols;
            s.spawn(move || {
                for (k, line) in part.chunks_mut(pitch).enumerate() {
                    let (y0, y1, fy) = map(at.1 + n * band + k, fh, size.1);
                    let (a, b) = (&fb[y0 * fw..][..fw], &fb[y1 * fw..][..fw]);
                    for (d, &(i, j, fx)) in line[x.0..x.0 + x.1].iter_mut().zip(cols) {
                        *d = mix(mix(a[i], a[j], fx), mix(b[i], b[j], fx), fy);
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn same_size_is_exact_and_upscale_blends() {
        let src = [0x102030, 0xFFFFFF, 0, 0xABCDEF];
        let mut out = [0; 4];
        super::smooth((&src, 2, 2), &mut out, 2, (0, 2), (0, 0), (2, 2));
        assert_eq!(out, src);
        let mut out = [0; 4];
        super::smooth((&[0, 0x808080], 2, 1), &mut out, 4, (0, 4), (0, 0), (4, 1));
        assert_eq!(out, [0, 0x202020, 0x606060, 0x808080]);
    }
}
