//! Shrinking instance screens for the manager's grid.

/// Shrinks an RGBA image (rows packed) by averaging `factor × factor` blocks.
/// Returns the pixels and their size. Alpha is made opaque: RDP screens have none.
pub fn shrink(rgba: &[u8], width: usize, height: usize, factor: usize) -> (Vec<u8>, [usize; 2]) {
    let factor = factor.max(1);
    let (out_width, out_height) = (width / factor, height / factor);
    if rgba.len() < width * height * 4 || out_width == 0 || out_height == 0 {
        return (Vec::new(), [0, 0]);
    }
    let area = (factor * factor) as u32;
    let mut out = Vec::with_capacity(out_width * out_height * 4);
    let mut sums = vec![[0u32; 3]; out_width];
    for block_row in 0..out_height {
        sums.iter_mut().for_each(|s| *s = [0; 3]);
        for y in block_row * factor..(block_row + 1) * factor {
            let row = &rgba[y * width * 4..(y * width + out_width * factor) * 4];
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                let sum = &mut sums[x / factor];
                sum[0] += u32::from(pixel[0]);
                sum[1] += u32::from(pixel[1]);
                sum[2] += u32::from(pixel[2]);
            }
        }
        for sum in &sums {
            out.extend_from_slice(&[
                (sum[0] / area) as u8,
                (sum[1] / area) as u8,
                (sum[2] / area) as u8,
                u8::MAX,
            ]);
        }
    }
    (out, [out_width, out_height])
}

/// Shrinks an RGBA image (rows packed) to `out_width × out_height` by area
/// averaging: each output pixel is the average of the source area it covers, with
/// partly covered pixels counted by how much of them it covers. Sizes larger than
/// the source are clamped to it. Alpha is made opaque.
///
/// The manager now does this on the GPU (`nim-app/src/gpu.rs`); this is the
/// reference that shader follows.
pub fn resize(
    rgba: &[u8],
    width: usize,
    height: usize,
    out_width: usize,
    out_height: usize,
) -> (Vec<u8>, [usize; 2]) {
    let (out_width, out_height) = (out_width.min(width), out_height.min(height));
    if rgba.len() < width * height * 4 || out_width == 0 || out_height == 0 {
        return (Vec::new(), [0, 0]);
    }
    let columns = Taps::new(width, out_width);
    let rows = Taps::new(height, out_height);
    let mut out = Vec::with_capacity(out_width * out_height * 4);
    // One output row at a time: its source rows blended into `line` (R, G, B per
    // pixel, back in 0..=255), then across.
    let mut line = vec![0u32; width * 3];
    for y in 0..out_height {
        line.fill(0);
        for (source, weight) in rows.of(y) {
            let row = &rgba[source * width * 4..(source + 1) * width * 4];
            for (sum, pixel) in line
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(row.as_chunks::<4>().0)
            {
                sum[0] += u32::from(pixel[0]) * weight;
                sum[1] += u32::from(pixel[1]) * weight;
                sum[2] += u32::from(pixel[2]) * weight;
            }
        }
        line.iter_mut().for_each(|v| *v = (*v + ONE / 2) >> SHIFT);
        for x in 0..out_width {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            for (source, weight) in columns.of(x) {
                r += line[source * 3] * weight;
                g += line[source * 3 + 1] * weight;
                b += line[source * 3 + 2] * weight;
            }
            out.extend_from_slice(&[
                ((r + ONE / 2) >> SHIFT).min(255) as u8,
                ((g + ONE / 2) >> SHIFT).min(255) as u8,
                ((b + ONE / 2) >> SHIFT).min(255) as u8,
                u8::MAX,
            ]);
        }
    }
    (out, [out_width, out_height])
}

/// Weights are fixed-point: `ONE` is 1.
const SHIFT: u32 = 12;
const ONE: u32 = 1 << SHIFT;

/// For each output position, the source positions it covers and their weights,
/// when `size` positions are squeezed into fewer. Flat, for speed.
struct Taps {
    size: usize,
    first: Vec<usize>,
    /// `stride` weights per output position; unused ones are 0.
    weights: Vec<u32>,
    stride: usize,
}

impl Taps {
    fn new(size: usize, out: usize) -> Self {
        let scale = size as f64 / out as f64;
        let stride = scale.ceil() as usize + 1;
        let mut first = Vec::with_capacity(out);
        let mut weights = vec![0u32; out * stride];
        for i in 0..out {
            let (start, end) = (i as f64 * scale, (i + 1) as f64 * scale);
            let lowest = start.floor() as usize;
            first.push(lowest);
            let slots = &mut weights[i * stride..(i + 1) * stride];
            let mut total = 0;
            let mut last = 0;
            for (k, slot) in slots.iter_mut().enumerate() {
                let source = lowest + k;
                if source >= size || source as f64 >= end {
                    break;
                }
                let covered = end.min(source as f64 + 1.0) - start.max(source as f64);
                *slot = (covered / scale * f64::from(ONE)).round() as u32;
                total += *slot;
                last = k;
            }
            // Rounding must not change the brightness: the weights sum to exactly 1.
            slots[last] = (slots[last] + ONE).saturating_sub(total);
        }
        Self {
            size,
            first,
            weights,
            stride,
        }
    }

    /// Source positions and weights for output position `i`; positions past the
    /// end come with weight 0 and are clamped, so callers need no checks.
    fn of(&self, i: usize) -> impl Iterator<Item = (usize, u32)> + '_ {
        let (first, last) = (self.first[i], self.size - 1);
        self.weights[i * self.stride..(i + 1) * self.stride]
            .iter()
            .enumerate()
            .map(move |(k, w)| ((first + k).min(last), *w))
    }
}

/// Blurs an RGBA image (rows packed) in place: one box blur of `radius` across, then
/// down. Run it two or three times for a smooth, Gaussian-like result.
pub fn box_blur(rgba: &mut [u8], width: usize, height: usize, radius: usize) {
    if radius == 0 || width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return;
    }
    let mut line = Vec::new();
    for y in 0..height {
        blur_line(rgba, y * width * 4, 4, width, radius, &mut line);
    }
    for x in 0..width {
        blur_line(rgba, x * 4, width * 4, height, radius, &mut line);
    }
}

/// Averages each of `count` pixels, `step` bytes apart from `start`, with its
/// neighbours up to `radius` away (edges repeat).
fn blur_line(
    rgba: &mut [u8],
    start: usize,
    step: usize,
    count: usize,
    radius: usize,
    line: &mut Vec<[u8; 4]>,
) {
    line.clear();
    line.extend((0..count).map(|i| {
        let at = start + i * step;
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    }));
    let window = (2 * radius + 1) as u32;
    let pixel = |i: isize| line[i.clamp(0, count as isize - 1) as usize];
    let mut sum = [0u32; 4];
    for i in -(radius as isize)..=radius as isize {
        let p = pixel(i);
        (0..4).for_each(|c| sum[c] += u32::from(p[c]));
    }
    for i in 0..count {
        let at = start + i * step;
        (0..4).for_each(|c| rgba[at + c] = (sum[c] / window) as u8);
        let (out, into) = (
            pixel(i as isize - radius as isize),
            pixel(i as isize + radius as isize + 1),
        );
        (0..4).for_each(|c| sum[c] = sum[c] + u32::from(into[c]) - u32::from(out[c]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_blocks_and_makes_alpha_opaque() {
        // 4×2 image: left 2×2 block red 0 and 200, right block blue 100.
        #[rustfmt::skip]
        let image = [
            0, 0, 0, 0,     200, 0, 0, 0,   0, 0, 100, 0,   0, 0, 100, 0,
            200, 0, 0, 0,   0, 0, 0, 0,     0, 0, 100, 0,   0, 0, 100, 0,
        ];
        let (pixels, size) = shrink(&image, 4, 2, 2);
        assert_eq!(size, [2, 1]);
        assert_eq!(pixels, [100, 0, 0, 255, 0, 0, 100, 255]);
    }

    #[test]
    fn drops_partial_blocks_at_the_edges() {
        let image = vec![50u8; 5 * 3 * 4];
        let (pixels, size) = shrink(&image, 5, 3, 2);
        assert_eq!(size, [2, 1]);
        assert_eq!(pixels, [50, 50, 50, 255, 50, 50, 50, 255]);
    }

    #[test]
    fn full_hd_to_grid_size() {
        let image = vec![0u8; 1920 * 1080 * 4];
        assert_eq!(shrink(&image, 1920, 1080, 6).1, [320, 180]);
    }

    #[test]
    fn resize_by_a_whole_factor_matches_shrink() {
        let image: Vec<u8> = (0..8 * 4 * 4).map(|i| (i * 7 % 256) as u8).collect();
        let (shrunk, size) = shrink(&image, 8, 4, 2);
        let (resized, resized_size) = resize(&image, 8, 4, 4, 2);
        assert_eq!(size, resized_size);
        for (a, b) in shrunk.iter().zip(&resized) {
            assert!(a.abs_diff(*b) <= 1, "{a} vs {b}");
        }
    }

    #[test]
    fn resize_weighs_partly_covered_pixels() {
        // Three pixels, 0, 90 and 180, into two: [0, half of 90] and [half of 90, 180].
        let image = [0, 0, 0, 0, 90, 90, 90, 0, 180, 180, 180, 0];
        let (pixels, size) = resize(&image, 3, 1, 2, 1);
        assert_eq!(size, [2, 1]);
        assert_eq!(pixels, [30, 30, 30, 255, 150, 150, 150, 255]);
    }

    #[test]
    fn resize_keeps_flat_areas_and_never_enlarges() {
        let image = vec![200u8; 1366 * 4 * 4];
        let (pixels, size) = resize(&image, 1366, 4, 911, 3);
        assert_eq!(size, [911, 3]);
        assert!(pixels.chunks(4).all(|p| p == [200, 200, 200, 255]));
        assert_eq!(resize(&image, 1366, 4, 5000, 5000).1, [1366, 4]);
    }

    #[test]
    fn blur_spreads_a_point_and_keeps_flat_areas() {
        let (width, height) = (9, 9);
        let mut image = vec![0u8; width * height * 4];
        let centre = (4 * width + 4) * 4;
        image[centre..centre + 4].copy_from_slice(&[90, 90, 90, 90]);
        box_blur(&mut image, width, height, 1);
        let at = |x: usize, y: usize| image[(y * width + x) * 4];
        assert_eq!((at(4, 4), at(3, 3), at(5, 4), at(2, 2)), (10, 10, 10, 0));

        let mut flat = vec![77u8; 5 * 4 * 4];
        box_blur(&mut flat, 5, 4, 2);
        assert!(flat.iter().all(|&b| b == 77));
    }

    #[test]
    fn rejects_short_buffers() {
        assert_eq!(shrink(&[0; 4], 2, 2, 1).1, [0, 0]);
    }
}
