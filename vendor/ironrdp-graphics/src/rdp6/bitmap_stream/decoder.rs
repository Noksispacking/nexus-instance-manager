use ironrdp_core::{DecodeError, decode};
use ironrdp_pdu::bitmap::rdp6::{BitmapStream as BitmapStreamPdu, ColorPlaneDefinition};

#[cfg(test)]
use crate::color_conversion::Rgb;
use crate::rdp6::rle::{RleDecodeError, decompress_8bpp_plane, min_compressed_plane_size};

#[derive(Debug)]
pub enum BitmapDecodeError {
    Decode(DecodeError),
    Rle(RleDecodeError),
    InvalidUncompressedDataSize,
}

impl core::fmt::Display for BitmapDecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BitmapDecodeError::Decode(_error) => write!(f, "failed to decode RDP6 bitmap stream PDU"),
            BitmapDecodeError::Rle(_error) => {
                write!(f, "failed to perform RLE decompression of RDP6 bitmap stream")
            }
            BitmapDecodeError::InvalidUncompressedDataSize => write!(
                f,
                "color plane data size provided in PDU is not sufficient to reconstruct the bitmap"
            ),
        }
    }
}

impl core::error::Error for BitmapDecodeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            BitmapDecodeError::Decode(err) => Some(err),
            BitmapDecodeError::Rle(err) => Some(err),
            BitmapDecodeError::InvalidUncompressedDataSize => None,
        }
    }
}

impl From<DecodeError> for BitmapDecodeError {
    fn from(err: DecodeError) -> Self {
        BitmapDecodeError::Decode(err)
    }
}

impl From<RleDecodeError> for BitmapDecodeError {
    fn from(err: RleDecodeError) -> Self {
        BitmapDecodeError::Rle(err)
    }
}

/// Implements decoding of RDP6 bitmap stream PDU (see [`BitmapStreamPdu`])
#[derive(Debug, Default)]
pub struct BitmapStreamDecoder {
    /// Optimization to avoid reallocations, re-use this buffer for all bitmaps in the session
    planes_buffer: Vec<u8>,
}

/// Internal implementation of RDP6 bitmap stream PDU decoder for specific image size and format
struct BitmapStreamDecoderImpl<'a> {
    bitmap: BitmapStreamPdu<'a>,
    image_width: usize,
    image_height: usize,
    chroma_width: usize,
    chroma_height: usize,
    /// INVARIANT: `full_plane_size * 4 <= usize::MAX`, so the sizes of up to four planes (alpha and three
    /// color planes) add up without overflowing.
    full_plane_size: usize,
    chroma_plane_size: usize,
    uncompressed_planes_size: usize,
    color_plane_offsets: [usize; 3],
}

struct AYCoCgParams {
    color_loss_level: u8,
    chroma_subsampling: bool,
    alpha: bool,
}

impl<'a> BitmapStreamDecoderImpl<'a> {
    fn init(bitmap: BitmapStreamPdu<'a>, image_width: usize, image_height: usize) -> Result<Self, BitmapDecodeError> {
        let (chroma_width, chroma_height) = if bitmap.has_subsampled_chroma() {
            // When image is subsampled, chroma plane has half the size of the luma plane, however
            // its size is rounded up to the nearest greater integer, to take into account odd image
            // size (e.g. if width is 3, then chroma plane width is 2, not 1, to take into account
            // the odd column which expands to 1 pixel instead of 2 during supersampling)
            (image_width.div_ceil(2), image_height.div_ceil(2))
        } else {
            (image_width, image_height)
        };

        let full_plane_size = image_width
            .checked_mul(image_height)
            .filter(|size| size.checked_mul(4).is_some())
            .ok_or(BitmapDecodeError::InvalidUncompressedDataSize)?;
        let chroma_plane_size = chroma_width * chroma_height;

        let uncompressed_planes_size = if bitmap.has_subsampled_chroma() {
            full_plane_size + chroma_plane_size * 2
        } else {
            full_plane_size * 3
        };

        let color_plane_offsets = [0, full_plane_size, full_plane_size + chroma_plane_size];

        if bitmap.header.enable_rle_compression {
            let min_full_plane_data_size = min_compressed_plane_size(image_width, image_height);
            let min_chroma_plane_data_size = min_compressed_plane_size(chroma_width, chroma_height);
            let alpha_planes = usize::from(bitmap.header.use_alpha);
            // Per invariants: each minimum is at most its plane size, so the sum is at most four full planes.
            let min_planes_data_size = min_full_plane_data_size * (1 + alpha_planes) + min_chroma_plane_data_size * 2;

            // A shorter body cannot hold the bitmap.
            if bitmap.color_panes_data().len() < min_planes_data_size {
                return Err(BitmapDecodeError::InvalidUncompressedDataSize);
            }
        }

        Ok(Self {
            bitmap,
            image_width,
            image_height,
            chroma_width,
            chroma_height,
            full_plane_size,
            chroma_plane_size,
            uncompressed_planes_size,
            color_plane_offsets,
        })
    }

    fn decompress_planes(&'a self, aux_buffer: &'a mut Vec<u8>) -> Result<&'a [u8], BitmapDecodeError> {
        let planes = if self.bitmap.header.enable_rle_compression {
            // We don't care for the previous content, just resize it to fit the data
            aux_buffer.resize(self.uncompressed_planes_size, 0);
            let uncompressed_planes_buffer = &mut aux_buffer[..self.uncompressed_planes_size];

            let compressed = self.bitmap.color_panes_data();
            let mut src_offset = 0;

            // Decompress Alpha plane
            if self.bitmap.header.use_alpha {
                // Decompress alpha alpha, but discard it (always 0xFF)
                src_offset += decompress_8bpp_plane(
                    &compressed[src_offset..],
                    uncompressed_planes_buffer,
                    self.image_width,
                    self.image_height,
                )?;
            }

            // Decompress R/Y plane
            src_offset += decompress_8bpp_plane(
                &compressed[src_offset..],
                &mut uncompressed_planes_buffer[self.color_plane_offsets[0]..],
                self.image_width,
                self.image_height,
            )?;

            // Decompress G/Co plane
            src_offset += decompress_8bpp_plane(
                &compressed[src_offset..],
                &mut uncompressed_planes_buffer[self.color_plane_offsets[1]..],
                self.chroma_width,
                self.chroma_height,
            )?;

            // Decompress B/Cg plane
            decompress_8bpp_plane(
                &compressed[src_offset..],
                &mut uncompressed_planes_buffer[self.color_plane_offsets[2]..],
                self.chroma_width,
                self.chroma_height,
            )?;

            &uncompressed_planes_buffer[..self.uncompressed_planes_size]
        } else {
            // Discard alpha plane
            let color_planes_offset = if self.bitmap.header.use_alpha {
                self.full_plane_size
            } else {
                0
            };

            let expected_data_size = color_planes_offset + self.uncompressed_planes_size;

            if self.bitmap.color_panes_data().len() < expected_data_size {
                return Err(BitmapDecodeError::InvalidUncompressedDataSize);
            }

            &self.bitmap.color_panes_data()[color_planes_offset..]
        };

        Ok(planes)
    }

    fn write_argb_planes_to_rgb24(&self, planes: &[u8], dst: &mut Vec<u8>) {
        let [r_offset, g_offset, b_offset] = self.color_plane_offsets;
        argb_planes_to_rgb24(
            &planes[r_offset..r_offset + self.full_plane_size],
            &planes[g_offset..g_offset + self.full_plane_size],
            &planes[b_offset..b_offset + self.full_plane_size],
            dst,
        );
    }

    fn write_aycocg_planes_to_rgb24(&self, params: AYCoCgParams, planes: &[u8], dst: &mut Vec<u8>) {
        let [y_offset, co_offset, cg_offset] = self.color_plane_offsets;
        aycocg_planes_to_rgb24(
            &params,
            &planes[y_offset..y_offset + self.full_plane_size],
            &planes[co_offset..co_offset + self.chroma_plane_size],
            &planes[cg_offset..cg_offset + self.chroma_plane_size],
            self.image_width,
            self.chroma_width,
            dst,
        );
    }

    fn decode(self, dst: &mut Vec<u8>, aux_buffer: &'a mut Vec<u8>) -> Result<(), BitmapDecodeError> {
        let color_planes = self.decompress_planes(aux_buffer)?;

        // Reserve enough space for decoded RGB channels data
        dst.reserve(self.full_plane_size * 3);

        match self.bitmap.header.color_plane_definition {
            ColorPlaneDefinition::Argb => {
                self.write_argb_planes_to_rgb24(color_planes, dst);
            }
            ColorPlaneDefinition::AYCoCg {
                color_loss_level,
                use_chroma_subsampling,
                ..
            } => {
                let params: AYCoCgParams = AYCoCgParams {
                    color_loss_level,
                    chroma_subsampling: use_chroma_subsampling,
                    alpha: self.bitmap.header.use_alpha,
                };
                self.write_aycocg_planes_to_rgb24(params, color_planes, dst);
            }
        }

        Ok(())
    }
}

/// NIM: interleaves the R, G and B planes into RGB24, writing straight into the
/// output instead of extending it three bytes at a time.
fn argb_planes_to_rgb24(r_plane: &[u8], g_plane: &[u8], b_plane: &[u8], dst: &mut Vec<u8>) {
    let start = dst.len();
    dst.resize(start + r_plane.len() * 3, 0);
    for (((pixel, &r), &g), &b) in dst[start..]
        .chunks_exact_mut(3)
        .zip(r_plane)
        .zip(g_plane)
        .zip(b_plane)
    {
        pixel.copy_from_slice(&[r, g, b]);
    }
}

/// NIM: converts the Y, Co and Cg planes to RGB24 a row at a time. Each chroma row
/// is prepared once (shifted for the color loss level and widened), the alpha and
/// subsampling choices are taken outside the pixel loop, and subsampled pixels are
/// walked in the pairs that share a chroma sample. IronRDP 0.11.0 found every
/// pixel's chroma sample with a division and a remainder; the output is the same,
/// byte for byte.
fn aycocg_planes_to_rgb24(
    params: &AYCoCgParams,
    y_plane: &[u8],
    co_plane: &[u8],
    cg_plane: &[u8],
    image_width: usize,
    chroma_width: usize,
    dst: &mut Vec<u8>,
) {
    #![allow(clippy::similar_names, reason = "it’s hard to find better names for co, cg, etc")]

    if image_width == 0 {
        return;
    }
    let shift = usize::from(params.chroma_subsampling);
    // `cll - 1`: see `ycocg_with_cll_to_rgb`.
    let chroma_shift = params.color_loss_level - 1;
    let widen = |c: u8| i16::from((c << chroma_shift).cast_signed());
    let start = dst.len();
    dst.resize(start + y_plane.len() * 3, 0);
    let rows = dst[start..].chunks_exact_mut(image_width * 3);
    let (mut co_row, mut cg_row) = (Vec::with_capacity(chroma_width), Vec::with_capacity(chroma_width));
    let mut prepared = None;
    for (row, (y_row, out_row)) in y_plane.chunks_exact(image_width).zip(rows).enumerate() {
        let chroma_start = (row >> shift) * chroma_width;
        if prepared != Some(chroma_start) {
            co_row.clear();
            cg_row.clear();
            co_row.extend(co_plane[chroma_start..chroma_start + chroma_width].iter().map(|&c| widen(c)));
            cg_row.extend(cg_plane[chroma_start..chroma_start + chroma_width].iter().map(|&c| widen(c)));
            prepared = Some(chroma_start);
        }
        match (params.alpha, params.chroma_subsampling) {
            (true, false) => convert_row::<true, false>(y_row, &co_row, &cg_row, out_row),
            (false, false) => convert_row::<false, false>(y_row, &co_row, &cg_row, out_row),
            (true, true) => convert_row::<true, true>(y_row, &co_row, &cg_row, out_row),
            (false, true) => convert_row::<false, true>(y_row, &co_row, &cg_row, out_row),
        }
    }
}

/// One row of `aycocg_planes_to_rgb24`, with prepared chroma: `ALPHA` keeps R and B
/// in place (otherwise they are swapped back, 3.1.9.1.2 [MS-RDPEGDI]); `SUBSAMPLED`
/// gives every two pixels one chroma sample.
#[expect(clippy::similar_names, reason = "co and cg are the names the specification uses")]
fn convert_row<const ALPHA: bool, const SUBSAMPLED: bool>(y_row: &[u8], co_row: &[i16], cg_row: &[i16], out: &mut [u8]) {
    let clip = |v: i16| u8::try_from(v.clamp(0, 255)).expect("fits into u8 because the value is clamped to [0..256]");
    let pixel = |y: u8, co: i16, cg: i16, out: &mut [u8]| {
        let y = i16::from(y);
        let t = y - cg;
        let (r, g, b) = (clip(t + co), clip(y + cg), clip(t - co));
        if ALPHA {
            out.copy_from_slice(&[r, g, b]);
        } else {
            out.copy_from_slice(&[b, g, r]);
        }
    };
    if SUBSAMPLED {
        for (((ys, outs), &co), &cg) in y_row.chunks(2).zip(out.chunks_mut(6)).zip(co_row).zip(cg_row) {
            for (&y, out) in ys.iter().zip(outs.chunks_exact_mut(3)) {
                pixel(y, co, cg, out);
            }
        }
    } else {
        for (((&y, out), &co), &cg) in y_row.iter().zip(out.chunks_exact_mut(3)).zip(co_row).zip(cg_row) {
            pixel(y, co, cg, out);
        }
    }
}

/// Perform YCoCg -> RGB conversion with color loss reduction (CLL) correction.
///
/// NIM: now used only by the reference in the tests; `convert_row` does the same.
#[cfg(test)]
fn ycocg_with_cll_to_rgb(cll: u8, y: u8, co: u8, cg: u8) -> Rgb {
    #![allow(clippy::similar_names)] // It’s hard to find better names for co, cg, etc.

    // We decrease CLL by 1 to skip division by 2 for co & cg components during computation of
    // the following color conversion matrix:
    // |R|   |1   1/2   -1/2|   |Y |
    // |G| = |1    0     1/2| * |Co|
    // |B|   |1  -1/2   -1/2|   |Cg|
    let chroma_shift = cll - 1;

    let clip_i16 =
        |v: i16| u8::try_from(v.clamp(0, 255)).expect("fits into u8 because the value is clamped to [0..256]");

    let co_signed = (co << chroma_shift).cast_signed();
    let cg_signed = (cg << chroma_shift).cast_signed();

    let y = i16::from(y);
    let co = i16::from(co_signed);
    let cg = i16::from(cg_signed);

    let t = y - cg;
    let r = clip_i16(t + co);
    let g = clip_i16(y + cg);
    let b = clip_i16(t - co);

    Rgb { r, g, b }
}

impl BitmapStreamDecoder {
    /// Performs decoding of bitmap stream PDU from `bitmap_data` and writes decoded rgb24
    /// image to `dst` buffer.
    pub fn decode_bitmap_stream_to_rgb24(
        &mut self,
        bitmap_data: &[u8],
        dst: &mut Vec<u8>,
        image_width: usize,
        image_height: usize,
    ) -> Result<(), BitmapDecodeError> {
        let bitmap = decode::<BitmapStreamPdu<'_>>(bitmap_data)?;

        let decoder = BitmapStreamDecoderImpl::init(bitmap, image_width, image_height)?;

        decoder.decode(dst, &mut self.planes_buffer)
    }
}

#[cfg(test)]
mod nim_tests {
    use super::*;

    /// IronRDP 0.11.0's loops, unchanged apart from taking their inputs as
    /// arguments: the references the faster ones must match.
    fn reference_argb(r_plane: &[u8], g_plane: &[u8], b_plane: &[u8], dst: &mut Vec<u8>) {
        for i in 0..r_plane.len() {
            let (r, g, b) = (r_plane[i], g_plane[i], b_plane[i]);
            dst.extend_from_slice(&[r, g, b]);
        }
    }

    #[expect(clippy::similar_names, reason = "the reference keeps IronRDP's names")]
    fn reference_aycocg(
        params: &AYCoCgParams,
        y_plane: &[u8],
        co_plane: &[u8],
        cg_plane: &[u8],
        image_width: usize,
        chroma_width: usize,
        dst: &mut Vec<u8>,
    ) {
        let sample_shift = usize::from(params.chroma_subsampling);
        for (idx, y) in y_plane.iter().copied().enumerate() {
            let chroma_row = (idx / image_width) >> sample_shift;
            let chroma_col = (idx % image_width) >> sample_shift;
            let chroma_idx = chroma_row * chroma_width + chroma_col;
            let co = co_plane[chroma_idx];
            let cg = cg_plane[chroma_idx];
            let Rgb { r, g, b } = ycocg_with_cll_to_rgb(params.color_loss_level, y, co, cg);
            if params.alpha {
                dst.extend_from_slice(&[r, g, b]);
            } else {
                dst.extend_from_slice(&[b, g, r]);
            }
        }
    }

    fn bytes(seed: &mut u32, len: usize) -> Vec<u8> {
        (0..len)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                seed.to_le_bytes()[0]
            })
            .collect()
    }

    #[test]
    fn argb_matches_ironrdp() {
        let mut seed = 7;
        for size in [0, 1, 3, 64, 1000] {
            let (r, g, b) = (bytes(&mut seed, size), bytes(&mut seed, size), bytes(&mut seed, size));
            let (mut ours, mut theirs) = (vec![9], vec![9]);
            argb_planes_to_rgb24(&r, &g, &b, &mut ours);
            reference_argb(&r, &g, &b, &mut theirs);
            assert_eq!(ours, theirs);
        }
    }

    #[test]
    fn aycocg_matches_ironrdp() {
        let mut seed = 11;
        for (width, height) in [(1usize, 1usize), (3, 5), (64, 35), (65, 64), (17, 2)] {
            for subsampling in [false, true] {
                let (chroma_width, chroma_height) = if subsampling {
                    (width.div_ceil(2), height.div_ceil(2))
                } else {
                    (width, height)
                };
                let y = bytes(&mut seed, width * height);
                let co = bytes(&mut seed, chroma_width * chroma_height);
                let cg = bytes(&mut seed, chroma_width * chroma_height);
                for color_loss_level in 1..=7 {
                    for alpha in [false, true] {
                        let params = AYCoCgParams {
                            color_loss_level,
                            chroma_subsampling: subsampling,
                            alpha,
                        };
                        let (mut ours, mut theirs) = (vec![9], vec![9]);
                        aycocg_planes_to_rgb24(&params, &y, &co, &cg, width, chroma_width, &mut ours);
                        reference_aycocg(&params, &y, &co, &cg, width, chroma_width, &mut theirs);
                        assert_eq!(ours, theirs, "{width}x{height} ss {subsampling} cll {color_loss_level}");
                    }
                }
            }
        }
    }

    /// `cargo test --release -- --ignored --nocapture nim_time`
    #[test]
    #[ignore = "a timing, not a check"]
    fn nim_time_plane_assembly() {
        let (width, height) = (1920, 1080);
        let mut seed = 3;
        let y = bytes(&mut seed, width * height);
        let co = bytes(&mut seed, (width / 2) * (height / 2));
        let cg = bytes(&mut seed, (width / 2) * (height / 2));
        let params = AYCoCgParams {
            color_loss_level: 3,
            chroma_subsampling: true,
            alpha: false,
        };
        let rounds = 20;
        let mut out = Vec::with_capacity(width * height * 3);
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            out.clear();
            reference_aycocg(&params, &y, &co, &cg, width, width / 2, &mut out);
        }
        let theirs = started.elapsed() / rounds;
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            out.clear();
            aycocg_planes_to_rgb24(&params, &y, &co, &cg, width, width / 2, &mut out);
        }
        let ours = started.elapsed() / rounds;
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            out.clear();
            reference_argb(&y, &y, &y, &mut out);
        }
        let theirs_argb = started.elapsed() / rounds;
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            out.clear();
            argb_planes_to_rgb24(&y, &y, &y, &mut out);
        }
        let ours_argb = started.elapsed() / rounds;
        println!("1080p AYCoCg: IronRDP {theirs:?}, NIM {ours:?}; ARGB: IronRDP {theirs_argb:?}, NIM {ours_argb:?}");
    }
}
