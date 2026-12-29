//! RemoteFX Progressive codec implementation ([MS-RDPEGFX] 2.2.4.2).
//!
//! This module implements the full progressive RemoteFX codec for both
//! client-side decode and server-side encode. The progressive codec delivers
//! screen updates in multiple passes: a coarse first pass followed by
//! refinement upgrade passes that progressively improve quality.
//!
//! # Architecture
//!
//! ## Decode pipeline (client)
//! - [`decode_first_pass`]: RLGR1 → LL3 delta decode → base dequantization →
//!   progressive dequantization → DAS sign capture
//! - [`decode_upgrade_pass`]: SRL/raw routing by DAS sign state → coefficient
//!   accumulation
//!
//! ## Encode pipeline (server)
//! - [`encode_first_pass`]: forward DWT → base quantization → progressive
//!   quantization → LL3 delta encode → RLGR1
//! - [`encode_upgrade_pass`]: per-band SRL + raw bit encoding for refinement
//! - [`rgba_to_ycbcr`]: ITU-R BT.601 color space conversion
//!
//! ## State management
//! - [`TileState`]: per-tile coefficient and DAS sign storage (~37 KB per tile)
//! - [`SurfaceTiles`]: lazily-allocated tile grid for a surface, shared by every
//!   codec context on it and kept until the surface is deleted or its tile grid
//!   is resized
//! - [`ProgressiveDecoder`]: high-level decoder maintaining surface-scoped tile
//!   grids and sub-band references, wired into the EGFX `WireToSurface2Pdu` path
//!
//! # Progressive quantization
//!
//! Progressive regions use [`ComponentCodecQuant`] (different nibble ordering
//! from classic RFX `Quant`). Each quality level specifies a BitPos per band
//! that controls how many bits are transmitted. Higher BitPos means fewer bits
//! (coarser quality). Upgrade passes decrease BitPos, revealing more bits.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::collections::btree_map::Entry;

use ironrdp_core::invalid_field_err;
use ironrdp_pdu::codecs::rfx::EntropyAlgorithm;
use ironrdp_pdu::codecs::rfx::progressive::{ComponentCodecQuant, ProgressiveCodecQuant, TILE_FLAG_DIFFERENCE};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};

use crate::dwt_extrapolate::BandInfo;
use crate::rectangle_processing::Region;
use crate::rlgr::RlgrError;
// NIM: tiles are turned into pixels on all cores.
use rayon::iter::{IntoParallelIterator as _, ParallelIterator as _};
use crate::srl::{self, SrlError};

/// Number of DWT coefficients per component in a 64x64 tile.
pub const COEFFICIENTS_PER_COMPONENT: usize = 4096;

/// Progressive tile dimension in pixels ([MS-RDPEGFX] 2.2.4.2.1.1: `tileSize` MUST be 0x0040).
pub const TILE_DIM: u16 = 64;

/// Bytes per pixel of decoded RGBA tile output.
pub const TILE_BYTES_PER_PIXEL: usize = 4;

type DecDwtQ = [[i16; COEFFICIENTS_PER_COMPONENT]; 3];
type SubBandDiffingTileKey = (u16, u16, u16);

/// NIM: the retained sub-band references, each in its own allocation. IronRDP kept
/// the 24 KB references inside the B-tree's nodes, so adding a tile's reference
/// moved its neighbours' too, and replacing one copied it twice; here a tile's
/// reference is overwritten in place.
#[derive(Default)]
struct References(BTreeMap<SubBandDiffingTileKey, Box<DecDwtQ>>);

impl References {
    fn get(&self, key: &SubBandDiffingTileKey) -> Option<&DecDwtQ> {
        self.0.get(key).map(|reference| &**reference)
    }

    /// Sets `key`'s reference to `coefficients`.
    fn set(&mut self, key: SubBandDiffingTileKey, coefficients: &DecDwtQ) {
        match self.0.entry(key) {
            Entry::Occupied(mut entry) => **entry.get_mut() = *coefficients,
            Entry::Vacant(entry) => {
                entry.insert(Box::new(*coefficients));
            }
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&SubBandDiffingTileKey) -> bool) {
        self.0.retain(|key, _| keep(key));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &SubBandDiffingTileKey) -> bool {
        self.0.contains_key(key)
    }
}

/// Number of subbands in a 3-level DWT decomposition.
pub const NUM_BANDS: usize = 10;

/// DAS (Delta-Analysis State) values for tri-state sign tracking.
///
/// After the first pass, each coefficient position is classified:
/// - `SIGN_ZERO`: coefficient was zero (eligible for SRL upgrade)
/// - `SIGN_POSITIVE`: coefficient was positive (eligible for raw upgrade)
/// - `SIGN_NEGATIVE`: coefficient was negative (eligible for raw upgrade)
pub const SIGN_ZERO: i8 = 0;
pub const SIGN_POSITIVE: i8 = 1;
pub const SIGN_NEGATIVE: i8 = -1;

// ---------------------------------------------------------------------------
// First-pass decode (TILE_SIMPLE / TILE_FIRST)
// ---------------------------------------------------------------------------

/// Decode a first-pass component from RLGR1-encoded data.
///
/// Performs: RLGR1 decode -> LL3 delta decode -> progressive dequantization
/// -> sign capture -> base dequantization.
///
/// # Arguments
/// - `data`: RLGR1-encoded coefficient stream
/// - `base_quant`: base quantization values (from region quant table, `ComponentCodecQuant` format)
/// - `prog_quant`: progressive quantization BitPos values for this quality level
/// - `use_reduce_extrapolate`: whether to use asymmetric band sizes
/// - `coefficients`: output buffer for decoded coefficients (4096 i16)
/// - `sign`: output buffer for DAS sign state (4096 i8)
///
/// # Panics
///
/// Panics if `coefficients` or `sign` has fewer than 4096 elements.
///
/// # Errors
/// Returns `RlgrError` if RLGR decoding fails.
pub fn decode_first_pass(
    data: &[u8],
    base_quant: &ComponentCodecQuant,
    prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), RlgrError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(sign.len() >= COEFFICIENTS_PER_COMPONENT);

    decode_first_pass_to_dwtq(data, prog_quant, use_reduce_extrapolate, coefficients, sign)?;

    // Apply base dequantization only after the progressive reconstruction.
    dequantize_component_ccq(coefficients, base_quant, use_reduce_extrapolate);

    Ok(())
}

/// Decode a first progressive pass into the base-quantized DWT domain.
///
/// The resulting coefficients are `DecDwtQ` as specified by MS-RDPEGFX
/// section 3.3.8.2.1.1. They must retain their base quantization while
/// upgrade passes are accumulated.
fn decode_first_pass_to_dwtq(
    data: &[u8],
    prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), RlgrError> {
    // Step 1: RLGR1 decode into coefficient buffer.
    crate::rlgr::decode(EntropyAlgorithm::Rlgr1, data, coefficients)?;

    // Step 2: LL3 differential decoding (reverse delta encoding on last subband).
    crate::subband_reconstruction::decode(&mut coefficients[ll3_offset(use_reduce_extrapolate)..]);

    // Step 3: Reconstruct DecDwtQ by multiplying by the progressive quantization factor.
    progressive_dequantize(coefficients, prog_quant, use_reduce_extrapolate);

    // Step 4: Capture sign state for subsequent upgrade passes.
    capture_sign(coefficients, sign);

    Ok(())
}

/// Decode an upgrade-pass component from SRL and raw data streams.
///
/// For each coefficient position:
/// - DAS = 0 (zero): decode from SRL stream, update DAS if non-zero
/// - DAS != 0 (non-zero): decode raw magnitude bits, accumulate
///
/// # Arguments
/// - `srl_data`: SRL-encoded stream for zero-DAS positions
/// - `raw_data`: raw bit stream for non-zero-DAS positions
/// - `prev_prog_quant`: BitPos values from previous quality level
/// - `curr_prog_quant`: BitPos values for this quality level
/// - `use_reduce_extrapolate`: whether to use asymmetric band sizes
/// - `coefficients`: coefficient buffer to accumulate into (modified in-place)
/// - `sign`: DAS sign buffer (modified in-place when zeros become non-zero)
///
/// # Panics
///
/// Panics if `coefficients` or `sign` has fewer than 4096 elements.
///
/// # Errors
///
/// Returns [`SrlError`] for a band whose SRL magnitude width, the previous
/// bit position minus the current one, is outside 1 to 15 bits.
/// See MS-RDPEGFX section 3.3.8.2.1.2.
pub fn decode_upgrade_pass(
    srl_data: &[u8],
    raw_data: &[u8],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), SrlError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(sign.len() >= COEFFICIENTS_PER_COMPONENT);

    let mut srl_values = [0i16; COEFFICIENTS_PER_COMPONENT];
    decode_upgrade_srl(
        srl_data,
        prev_prog_quant,
        curr_prog_quant,
        use_reduce_extrapolate,
        sign,
        &mut srl_values,
    )?;
    apply_upgrade(
        raw_data,
        prev_prog_quant,
        curr_prog_quant,
        use_reduce_extrapolate,
        &srl_values,
        coefficients,
        sign,
    );
    Ok(())
}

/// NIM: the part of an upgrade pass that can fail: the SRL values of every band, in
/// band order, into `values`. Changes nothing else, so a tile is left as it was when
/// it fails. IronRDP decoded the values into a vector per band.
fn decode_upgrade_srl(
    srl_data: &[u8],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    sign: &[i8],
    values: &mut [i16; COEFFICIENTS_PER_COMPONENT],
) -> Result<(), SrlError> {
    let bands = get_band_layout(use_reduce_extrapolate);
    let zero_counts: [usize; NUM_BANDS] = core::array::from_fn(|band_idx| band_zero_count(sign, &bands[band_idx]));
    let has_srl_values = bands.iter().enumerate().any(|(band_idx, _)| {
        let num_bits = prev_prog_quant
            .for_band(band_idx)
            .saturating_sub(curr_prog_quant.for_band(band_idx));
        band_idx != NUM_BANDS - 1 && num_bits != 0 && zero_counts[band_idx] != 0
    });
    let Some(mut srl_decoder) = has_srl_values.then(|| srl::SrlDecoder::new(srl_data)).transpose()? else {
        return Ok(());
    };

    let mut filled = 0;
    // LL3 entries are always decoded from the raw stream.
    for (band_idx, &zero_count) in zero_counts.iter().enumerate().take(NUM_BANDS - 1) {
        let num_bits = prev_prog_quant
            .for_band(band_idx)
            .saturating_sub(curr_prog_quant.for_band(band_idx));
        if num_bits == 0 {
            continue;
        }
        srl_decoder.decode_into(&mut values[filled..filled + zero_count], num_bits)?;
        filled += zero_count;
    }
    Ok(())
}

/// NIM: the rest of an upgrade pass, which cannot fail: each coefficient gains
/// its next magnitude bits, from the SRL `values` (in band order, as
/// [`decode_upgrade_srl`] left them) where its DAS is zero, otherwise from the raw
/// stream. IronRDP's arithmetic, coefficient by coefficient.
fn apply_upgrade(
    raw_data: &[u8],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    values: &[i16; COEFFICIENTS_PER_COMPONENT],
    coefficients: &mut [i16],
    sign: &mut [i8],
) {
    let bands = get_band_layout(use_reduce_extrapolate);
    let mut raw_reader = RawBitReader::new(raw_data);
    let mut srl_idx = 0;
    for (band_idx, band) in bands.iter().enumerate() {
        let prev_bit_pos = prev_prog_quant.for_band(band_idx);
        let curr_bit_pos = curr_prog_quant.for_band(band_idx);
        let num_bits = prev_bit_pos.saturating_sub(curr_bit_pos);
        if num_bits == 0 {
            continue;
        }

        let is_ll3 = band_idx == NUM_BANDS - 1;
        let range = band.offset..band.offset + band.count();
        let (band_coefficients, band_sign) = (&mut coefficients[range.clone()], &mut sign[range]);

        for (coefficient, das) in band_coefficients.iter_mut().zip(band_sign.iter_mut()) {
            if !is_ll3 && *das == SIGN_ZERO {
                // Zero-DAS: get value from SRL stream
                let value = values[srl_idx];
                srl_idx += 1;

                if value != 0 {
                    // Coefficient transitions from zero to non-zero
                    let shifted = i32::from(value) << i32::from(curr_bit_pos);
                    *coefficient = clamp_i16(i32::from(*coefficient) + shifted);
                    *das = if value > 0 { SIGN_POSITIVE } else { SIGN_NEGATIVE };
                }
            } else {
                // Non-zero DAS: read raw magnitude bits
                let raw_mag = raw_reader.read_bits(u32::from(num_bits));

                if raw_mag != 0 {
                    // raw_mag fits in i32 (at most 2^15 from bit stream)
                    let mag_i32 = i32::try_from(raw_mag).unwrap_or(i32::MAX);
                    let shifted = mag_i32 << i32::from(curr_bit_pos);
                    if is_ll3 || *das == SIGN_POSITIVE {
                        // LL3 is always positive; positive DAS adds
                        *coefficient = clamp_i16(i32::from(*coefficient) + shifted);
                    } else {
                        // Negative DAS subtracts
                        *coefficient = clamp_i16(i32::from(*coefficient) - shifted);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Progressive (de)quantization
// ---------------------------------------------------------------------------

/// Apply progressive dequantization: left-shift each band by its BitPos value.
///
/// For non-LL3 bands, this shifts the absolute value (preserving sign).
/// For LL3, this is a simple left shift (floor toward negative infinity).
fn progressive_dequantize(coefficients: &mut [i16], prog_quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let bit_pos = prog_quant.for_band(band_idx);
        if bit_pos == 0 {
            continue;
        }

        let is_ll3 = band_idx == 9;
        let start = band.offset;
        let end = start + band.count();

        if is_ll3 {
            // LL3: simple left shift (floor toward negative infinity)
            for coeff in &mut coefficients[start..end] {
                *coeff = clamp_i16(i32::from(*coeff) << i32::from(bit_pos));
            }
        } else {
            // Other bands: shift absolute value, preserve sign
            for coeff in &mut coefficients[start..end] {
                let val = i32::from(*coeff);
                if val >= 0 {
                    *coeff = clamp_i16(val << i32::from(bit_pos));
                } else {
                    *coeff = clamp_i16(-((-val) << i32::from(bit_pos)));
                }
            }
        }
    }
}

/// Apply progressive quantization: right-shift each band by its BitPos value.
///
/// Inverse of `progressive_dequantize`.
pub fn progressive_quantize(coefficients: &mut [i16], prog_quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let bit_pos = prog_quant.for_band(band_idx);
        if bit_pos == 0 {
            continue;
        }

        let is_ll3 = band_idx == 9;
        let start = band.offset;
        let end = start + band.count();

        if is_ll3 {
            // LL3: floor division (right shift)
            for coeff in &mut coefficients[start..end] {
                *coeff >>= bit_pos;
            }
        } else {
            // Other bands: truncation toward zero
            for coeff in &mut coefficients[start..end] {
                let val = i32::from(*coeff);
                if val >= 0 {
                    *coeff = clamp_i16(val >> i32::from(bit_pos));
                } else {
                    *coeff = clamp_i16(-((-val) >> i32::from(bit_pos)));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Server-side encode pipeline
// ---------------------------------------------------------------------------

/// Encode a first-pass component from spatial-domain coefficients.
///
/// Pipeline: forward DWT -> base quantization -> progressive quantization
/// -> LL3 delta encode -> RLGR1 encode.
///
/// Returns the number of bytes written to `output`.
///
/// # Arguments
/// - `coefficients`: spatial-domain coefficients (4096 i16, modified in-place)
/// - `output`: output buffer for RLGR1-encoded data
/// - `base_quant`: base quantization values
/// - `prog_quant`: progressive quantization BitPos values for this quality level
/// - `use_reduce_extrapolate`: DWT mode flag
///
/// # Panics
///
/// Panics if `coefficients` has fewer than 4096 elements.
///
/// # Errors
/// Returns `RlgrError` if RLGR encoding fails.
pub fn encode_first_pass(
    coefficients: &mut [i16],
    output: &mut [u8],
    base_quant: &ComponentCodecQuant,
    prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
) -> Result<usize, RlgrError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);

    let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];

    // Step 1: Forward DWT
    if use_reduce_extrapolate {
        crate::dwt_extrapolate::encode(coefficients, &mut temp);
    } else {
        crate::dwt::encode(coefficients, &mut temp);
    }

    // Step 2: Base quantization (scale by 2^(quant - 6))
    quantize_component_ccq(coefficients, base_quant, use_reduce_extrapolate);

    // Step 3: Progressive quantization (right-shift by BitPos)
    progressive_quantize(coefficients, prog_quant, use_reduce_extrapolate);

    // Step 4: LL3 delta encoding
    crate::subband_reconstruction::encode(&mut coefficients[ll3_offset(use_reduce_extrapolate)..]);

    // Step 5: RLGR1 entropy encode
    crate::rlgr::encode(EntropyAlgorithm::Rlgr1, coefficients, output)
}

/// Base quantization using `ComponentCodecQuant` (progressive format).
///
/// Each band is divided by `2^(quant_value - 6)` and rounded. This is the
/// scale specified by MS-RDPRFX section 3.1.8.1.5.
fn quantize_component_ccq(coefficients: &mut [i16], quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let q = quant.for_band(band_idx);
        let start = band.offset;
        let end = start + band.count();

        match q.cmp(&6) {
            core::cmp::Ordering::Greater => {
                let shift = q - 6;
                for coeff in &mut coefficients[start..end] {
                    *coeff = round_shift_right(*coeff, shift);
                }
            }
            core::cmp::Ordering::Less => {
                let shift = 6 - q;
                for coeff in &mut coefficients[start..end] {
                    *coeff = clamp_i16(i32::from(*coeff) << i32::from(shift));
                }
            }
            core::cmp::Ordering::Equal => {}
        }
    }
}

/// Compute the upgrade-pass data for a single component.
///
/// Given the previous and current progressive quantization, produces
/// SRL-encoded data (for zero-DAS positions) and raw bit data (for
/// non-zero DAS positions) representing the refinement.
///
/// # Arguments
/// - `coefficients`: current full-resolution DWT coefficients for this component
/// - `prev_coefficients`: coefficients as reconstructed from the previous pass
/// - `prev_prog_quant`: BitPos values from the previous pass
/// - `curr_prog_quant`: BitPos values for this upgrade pass
/// - `sign`: DAS sign array from the previous pass
/// - `use_reduce_extrapolate`: DWT mode flag
///
/// # Returns
/// A tuple of `(srl_data, raw_data)` byte vectors.
///
/// # Wire-format invariants (MS-RDPEGFX 3.2.8.1.5.2)
///
/// The non-zero-DAS raw-magnitude path uses `saturating_sub` to compute
/// `raw_mag = curr_q - prev_q`. Upgrade passes are *monotonic refinements*:
/// the encoder only adds magnitude bits, never subtracts. The decoder's
/// counterpart accumulates raw_mag onto the previously-decoded coefficient
/// with the DAS-determined sign (`+=` for SIGN_POSITIVE / LL3, `-=` for
/// SIGN_NEGATIVE), so a hypothetical signed delta would have no place in
/// the wire format. Switching this to a signed-delta encoding would break
/// wire compatibility with mstsc/FreeRDP — do not "fix" the saturating_sub.
///
/// The zero-DAS SRL path uses `clamp_i16(curr_shifted - prev_shifted)`. SRL
/// stream values are i16 by wire-format definition, so wider precision is
/// not available without a spec extension. The clamp is the wire-format
/// boundary, not a precision compromise.
pub fn encode_upgrade_pass(
    coefficients: &[i16],
    prev_coefficients: &[i16],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    sign: &[i8],
    use_reduce_extrapolate: bool,
) -> Result<(Vec<u8>, Vec<u8>), SrlError> {
    let bands = get_band_layout(use_reduce_extrapolate);
    let mut srl_encoder = srl::SrlEncoder::new();
    let mut has_srl_values = false;
    let mut raw_writer = RawBitWriter::new();

    for (band_idx, band) in bands.iter().enumerate() {
        let prev_bit_pos = prev_prog_quant.for_band(band_idx);
        let curr_bit_pos = curr_prog_quant.for_band(band_idx);

        let num_bits = prev_bit_pos.saturating_sub(curr_bit_pos);
        if num_bits == 0 {
            continue;
        }

        let mut band_srl_values = Vec::new();

        for i in 0..band.count() {
            let coeff_idx = band.offset + i;
            let is_ll3 = band_idx == NUM_BANDS - 1;

            if !is_ll3 && sign[coeff_idx] == SIGN_ZERO {
                // Zero-DAS: compute the refined value and encode via SRL
                let curr_shifted = i32::from(coefficients[coeff_idx]) >> i32::from(curr_bit_pos);
                let prev_shifted = i32::from(prev_coefficients[coeff_idx]) >> i32::from(curr_bit_pos);
                let delta = clamp_i16(curr_shifted - prev_shifted);
                band_srl_values.push(delta);
            } else {
                // Non-zero DAS: compute raw magnitude bits
                let curr_abs = i32::from(coefficients[coeff_idx]).unsigned_abs();
                let prev_abs = i32::from(prev_coefficients[coeff_idx]).unsigned_abs();

                let curr_q = curr_abs >> u32::from(curr_bit_pos);
                let prev_q = prev_abs >> u32::from(curr_bit_pos);
                let raw_mag = curr_q.saturating_sub(prev_q);

                raw_writer.write_bits(raw_mag, u32::from(num_bits));
            }
        }

        if !band_srl_values.is_empty() {
            srl_encoder.encode(&band_srl_values, num_bits)?;
            has_srl_values = true;
        }
    }

    let raw_data = raw_writer.finish();
    let srl_data = if has_srl_values {
        srl_encoder.finish()?
    } else {
        Vec::new()
    };
    Ok((srl_data, raw_data))
}

/// Encode RGBA pixels to spatial-domain i16 coefficients (RGB to YCbCr).
///
/// Performs ITU-R BT.601 RGB-to-YCbCr conversion on a 64x64 pixel tile.
/// Output is 3 buffers of 4096 i16 coefficients (Y, Cb, Cr) in tile order.
///
/// # Panics
///
/// Panics if `pixels` has fewer than 64 * 64 * 4 = 16384 bytes.
#[expect(clippy::similar_names)]
pub fn rgba_to_ycbcr(pixels: &[u8], y_out: &mut [i16], cb_out: &mut [i16], cr_out: &mut [i16]) {
    assert!(pixels.len() >= 64 * 64 * 4);
    assert!(y_out.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(cb_out.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(cr_out.len() >= COEFFICIENTS_PER_COMPONENT);

    for i in 0..64 * 64 {
        let off = i * 4;
        let r = i32::from(pixels[off]);
        let g = i32::from(pixels[off + 1]);
        let b = i32::from(pixels[off + 2]);

        // ITU-R BT.601: Y = 0.299R + 0.587G + 0.114B
        //               Cb = -0.169R - 0.331G + 0.500B
        //               Cr = 0.500R - 0.419G - 0.081B
        // Fixed-point with 16-bit precision
        let y = ((19595 * r + 38470 * g + 7471 * b + 32768) >> 16) - 128;
        let cb = (-11059 * r - 21709 * g + 32768 * b + 32768) >> 16;
        let cr = (32768 * r - 27439 * g - 5329 * b + 32768) >> 16;

        y_out[i] = clamp_i16(y);
        cb_out[i] = clamp_i16(cb);
        cr_out[i] = clamp_i16(cr);
    }
}

/// Base dequantization using `ComponentCodecQuant` (progressive-format quantization).
///
/// Each band is multiplied by `2^(quant_value - 6)` and rounded. Uses
/// `for_band()` to map band indices to quant values, which handles the
/// progressive nibble ordering.
fn dequantize_component_ccq(coefficients: &mut [i16], quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let q = quant.for_band(band_idx);
        let start = band.offset;
        let end = start + band.count();

        match q.cmp(&6) {
            core::cmp::Ordering::Greater => {
                let shift = q - 6;
                for coeff in &mut coefficients[start..end] {
                    *coeff = clamp_i16(i32::from(*coeff) << i32::from(shift));
                }
            }
            core::cmp::Ordering::Less => {
                let shift = 6 - q;
                for coeff in &mut coefficients[start..end] {
                    *coeff = round_shift_right(*coeff, shift);
                }
            }
            core::cmp::Ordering::Equal => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Sign capture
// ---------------------------------------------------------------------------

/// Capture the tri-state sign of each coefficient into the DAS array.
///
/// NIM: `1 - 0`, `0 - 0` or `0 - 1`, without a branch, which the compiler
/// vectorizes: `SIGN_POSITIVE`, `SIGN_ZERO` and `SIGN_NEGATIVE` are 1, 0 and -1.
fn capture_sign(coefficients: &[i16], sign: &mut [i8]) {
    const _: () = assert!(SIGN_POSITIVE == 1 && SIGN_ZERO == 0 && SIGN_NEGATIVE == -1);
    for (s, &c) in sign.iter_mut().zip(coefficients.iter()) {
        *s = i8::from(c > 0) - i8::from(c < 0);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Get the band layout for the current DWT mode.
fn get_band_layout(use_reduce_extrapolate: bool) -> [BandInfo; NUM_BANDS] {
    if use_reduce_extrapolate {
        crate::dwt_extrapolate::band_layout()
    } else {
        standard_band_layout()
    }
}

/// Standard (non-extrapolate) band layout for a 64x64 tile.
/// Band sizes: 1024 each for level 1, 256 each for level 2, 64 each for level 3.
fn standard_band_layout() -> [BandInfo; NUM_BANDS] {
    let mut off = 0;
    let mut b = |w: usize, h: usize| {
        let info = BandInfo {
            width: w,
            height: h,
            offset: off,
        };
        off += w * h;
        info
    };

    [
        b(32, 32), // HL1: 1024
        b(32, 32), // LH1: 1024
        b(32, 32), // HH1: 1024
        b(16, 16), // HL2: 256
        b(16, 16), // LH2: 256
        b(16, 16), // HH2: 256
        b(8, 8),   // HL3: 64
        b(8, 8),   // LH3: 64
        b(8, 8),   // HH3: 64
        b(8, 8),   // LL3: 64
    ]
}

/// Starting offset of the LL3 subband for delta decoding.
fn ll3_offset(use_reduce_extrapolate: bool) -> usize {
    if use_reduce_extrapolate {
        4015 // reduce-extrapolate: 9x9 = 81 coefficients at offset 4015
    } else {
        4032 // standard: 8x8 = 64 coefficients at offset 4032
    }
}

/// Count zero-DAS positions within a band.
fn band_zero_count(sign: &[i8], band: &BandInfo) -> usize {
    let start = band.offset;
    let end = start + band.count();
    sign[start..end].iter().filter(|&&s| s == SIGN_ZERO).count()
}

/// Clamp to u8 range (0-255).
#[expect(
    clippy::as_conversions,
    clippy::cast_sign_loss,
    reason = "value is clamped to 0..255 before cast"
)]
fn clamp_u8(value: i64) -> u8 {
    value.clamp(0, 255) as u8
}

/// ITU-R BT.601 YCbCr to RGB with 16-bit fixed point.
///
/// The samples come off the wire and can reach the full i16 range, where
/// the fixed-point products overflow i32. Widening keeps the arithmetic
/// exact for every input a tile can hold, and `clamp_u8` still bounds the
/// result.
fn ycbcr_to_rgb(y: i16, cb: i16, cr: i16) -> [u8; 3] {
    let y = i64::from(y) + 128;
    let cb = i64::from(cb);
    let cr = i64::from(cr);

    let r = y + ((cr * 91881 + 32768) >> 16);
    let g = y - ((cb * 22554 + cr * 46802 + 32768) >> 16);
    let b = y + ((cb * 116130 + 32768) >> 16);

    [clamp_u8(r), clamp_u8(g), clamp_u8(b)]
}

/// NIM: the largest sample magnitude for which [`ycbcr_to_rgb`]'s products fit in
/// `i32`: 116130 × 16384 + 32768 < 2^31, and 22554 + 46802 < 116130.
const I32_CONVERSION_LIMIT: i16 = 16384;

/// NIM: whether every sample is within [`I32_CONVERSION_LIMIT`].
fn fits_i32_conversion(samples: &[i16]) -> bool {
    let (low, high) = samples
        .iter()
        .fold((0i16, 0i16), |(low, high), &v| (low.min(v), high.max(v)));
    low >= -I32_CONVERSION_LIMIT && high <= I32_CONVERSION_LIMIT
}

/// NIM: [`ycbcr_to_rgb`] for a whole tile in `i32`, exact for samples within
/// [`I32_CONVERSION_LIMIT`] (no product overflows, so every shift and clamp sees
/// the same value as in `i64`).
#[expect(
    clippy::as_conversions,
    clippy::cast_sign_loss,
    reason = "values are clamped to 0..=255 before the cast"
)]
fn ycbcr_to_rgba_i32(y: &[i16], cb: &[i16], cr: &[i16], pixels: &mut [u8]) {
    for (((px, &y), &cb), &cr) in pixels.chunks_exact_mut(4).zip(y).zip(cb).zip(cr) {
        let y = i32::from(y) + 128;
        let cb = i32::from(cb);
        let cr = i32::from(cr);
        let r = y + ((cr * 91881 + 32768) >> 16);
        let g = y - ((cb * 22554 + cr * 46802 + 32768) >> 16);
        let b = y + ((cb * 116130 + 32768) >> 16);
        let rgba = (r.clamp(0, 255) as u32)
            | ((g.clamp(0, 255) as u32) << 8)
            | ((b.clamp(0, 255) as u32) << 16)
            | 0xFF00_0000;
        px.copy_from_slice(&rgba.to_le_bytes());
    }
}

/// Clamp i32 to i16 range.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "value is clamped to i16 range before cast"
)]
fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Divide by a power of two using the base-quantization rounding rule.
fn round_shift_right(value: i16, shift: u8) -> i16 {
    debug_assert!(shift > 0);

    let half = 1i32 << (i32::from(shift) - 1);
    clamp_i16((i32::from(value) + half) >> i32::from(shift))
}

// ---------------------------------------------------------------------------
// Raw bit I/O for upgrade pass
// ---------------------------------------------------------------------------

/// Writes raw magnitude bits MSB-first to a byte stream.
///
/// Symmetric counterpart of [`RawBitReader`]. Callers are expected to pass
/// `count <= 32` to [`write_bits`](Self::write_bits); the upgrade-pass call
/// site bounds `count` by `prev_bit_pos - curr_bit_pos` which is at most a
/// few bits in practice. `count > 32` reads beyond `u32` width in the shift
/// expression, which is wrap-on-release / panic-on-debug — caller responsibility.
struct RawBitWriter {
    bytes: Vec<u8>,
    current: u8,
    bit_count: u8,
}

impl RawBitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            current: 0,
            bit_count: 0,
        }
    }

    fn write_bit(&mut self, bit: bool) {
        self.current = (self.current << 1) | u8::from(bit);
        self.bit_count += 1;
        if self.bit_count >= 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bit_count = 0;
        }
    }

    /// Write the low `count` bits of `value`, MSB-first. Caller must ensure
    /// `count <= 32` (see type-level docs).
    fn write_bits(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32, "RawBitWriter::write_bits count must be <= 32");
        for i in (0..count).rev() {
            self.write_bit((value >> i) & 1 != 0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.current <<= 8 - self.bit_count;
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

/// Reads raw magnitude bits MSB-first from a byte stream.
///
/// Past-end-of-stream reads return zero bits rather than an error: a
/// truncated `raw_data` produces zero coefficient magnitudes (no-op upgrade)
/// for the missing positions, matching the FreeRDP reference implementation's
/// tolerance for short truncation in this exact upgrade path.
///
/// Callers are expected to pass `count <= 32` to [`read_bits`](Self::read_bits);
/// the upgrade-pass call site bounds `count` by `prev_bit_pos - curr_bit_pos`
/// which is at most a few bits in practice.
struct RawBitReader<'a> {
    /// Bytes not yet in `acc`.
    data: &'a [u8],
    /// The next bit is bit 63; bits below `64 - len` are zero.
    acc: u64,
    /// Valid bits in `acc`; past the end of the data, `acc`'s zeros are valid.
    len: u32,
}

impl<'a> RawBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, acc: 0, len: 0 }
    }

    /// Read `count` bits MSB-first into a `u32`. Bits past the end of the
    /// underlying stream read as zero.
    ///
    /// NIM: from a 64-bit buffer, a shift per read instead of a loop per bit;
    /// the same bits as IronRDP's reader.
    fn read_bits(&mut self, count: u32) -> u32 {
        debug_assert!(count <= 32);
        if count == 0 {
            return 0;
        }
        while self.len <= 56 {
            let Some((&byte, rest)) = self.data.split_first() else {
                // Only zeros follow, and `acc` is zero below its valid bits.
                self.len = 64;
                break;
            };
            self.data = rest;
            self.acc |= u64::from(byte) << (56 - self.len);
            self.len += 8;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::as_conversions,
            reason = "count <= 32, so the shift leaves at most 32 bits"
        )]
        let value = (self.acc >> (64 - count)) as u32;
        self.acc <<= count;
        self.len -= count;
        value
    }
}

// ---------------------------------------------------------------------------
// Tile state machine
// ---------------------------------------------------------------------------

/// Per-tile progressive state: coefficients, signs, and quality tracking.
///
/// Each tile in a progressive surface maintains this state across decode
/// passes. The first pass (TILE_SIMPLE or TILE_FIRST) initializes the
/// coefficients and signs; subsequent upgrade passes (TILE_UPGRADE)
/// accumulate refinement data.
///
/// Memory per tile: ~37 KB (24 KB coefficients + 12 KB signs + metadata).
pub struct TileState {
    /// Accumulated base-quantized DWT coefficients (`DecDwtQ`) per component (Y, Cb, Cr).
    pub coefficients: DecDwtQ,
    /// Tri-state sign tracking per component (DAS array).
    pub sign: [[i8; COEFFICIENTS_PER_COMPONENT]; 3],
    /// Progressive quantization BitPos from the last applied pass.
    pub prog_quant: [ComponentCodecQuant; 3],
    /// Base quantization indices (Y, Cb, Cr) into the region's quant table.
    pub quant_idx: [u8; 3],
    /// Base quantization tables (Y, Cb, Cr) used when reconstructing pixels.
    pub base_quant: [ComponentCodecQuant; 3],
    /// Progressive pass counter (0 = no data, 1 = first pass complete, 2+ = upgrade).
    pub pass: u16,
    /// Whether the tile was encoded as a difference tile.
    pub is_difference: bool,
    /// Last progressive quality byte (0xFF = full quality).
    pub quality: u8,
    /// Whether reduce-extrapolate DWT is used for this tile's context.
    pub use_reduce_extrapolate: bool,
}

struct FirstPassOptions {
    quant_idx: [u8; 3],
    quality: u8,
    use_reduce_extrapolate: bool,
}

/// NIM: a tile's pass, decoded but not yet given to the tile: a first pass's
/// coefficients and signs, or an upgrade pass's SRL values (in `coefficients`).
/// Every value a pass reads is written by it first, so the buffers are reused
/// without clearing.
pub(crate) struct PassBuffers {
    coefficients: DecDwtQ,
    sign: [[i8; COEFFICIENTS_PER_COMPONENT]; 3],
}

impl PassBuffers {
    fn new() -> Self {
        Self {
            coefficients: [[0; COEFFICIENTS_PER_COMPONENT]; 3],
            sign: [[SIGN_ZERO; COEFFICIENTS_PER_COMPONENT]; 3],
        }
    }
}

/// NIM: the part of a first pass that can fail, which touches no tile: the three
/// components into `pass`, plus `reference` for a difference tile. As IronRDP's
/// `decode_first_with_difference`, which decoded into fresh arrays first too.
fn prepare_first(
    component_data: [&[u8]; 3],
    prog_quants: [ComponentCodecQuant; 3],
    reference: Option<&DecDwtQ>,
    use_reduce_extrapolate: bool,
    pass: &mut PassBuffers,
) -> Result<(), RlgrError> {
    for c in 0..3 {
        // Writes every coefficient and sign of the component.
        decode_first_pass_to_dwtq(
            component_data[c],
            &prog_quants[c],
            use_reduce_extrapolate,
            &mut pass.coefficients[c],
            &mut pass.sign[c],
        )?;
    }

    if let Some(reference) = reference {
        for (component, reference_component) in pass.coefficients.iter_mut().zip(reference.iter()) {
            for (coefficient, reference_coefficient) in component.iter_mut().zip(reference_component.iter()) {
                *coefficient = coefficient.saturating_add(*reference_coefficient);
            }
        }
    }
    Ok(())
}

impl TileState {
    /// Create a new tile with zeroed state.
    pub fn new() -> Self {
        Self {
            coefficients: [[0; COEFFICIENTS_PER_COMPONENT]; 3],
            sign: [[0; COEFFICIENTS_PER_COMPONENT]; 3],
            prog_quant: [ComponentCodecQuant::LOSSLESS; 3],
            quant_idx: [0; 3],
            base_quant: [ComponentCodecQuant {
                ll3: 6,
                hl3: 6,
                lh3: 6,
                hh3: 6,
                hl2: 6,
                lh2: 6,
                hh2: 6,
                hl1: 6,
                lh1: 6,
                hh1: 6,
            }; 3],
            pass: 0,
            is_difference: false,
            quality: 0,
            use_reduce_extrapolate: false,
        }
    }

    /// Decode a first-pass tile (TILE_SIMPLE or TILE_FIRST).
    ///
    /// Clears persistent progressive state and decodes three original-tile
    /// components from RLGR1 data.
    ///
    /// # Arguments
    /// - `component_data`: RLGR1-encoded data for [Y, Cb, Cr]
    /// - `base_quants`: base quantization values for [Y, Cb, Cr]
    /// - `prog_quants`: progressive quantization for [Y, Cb, Cr]
    /// - `quality`: progressive quality byte
    /// - `use_reduce_extrapolate`: DWT mode flag
    ///
    /// # Errors
    /// Returns `RlgrError` if any component's RLGR decode fails.
    pub fn decode_first(
        &mut self,
        component_data: [&[u8]; 3],
        base_quants: [&ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quant_idx: [u8; 3],
        quality: u8,
        use_reduce_extrapolate: bool,
    ) -> Result<(), RlgrError> {
        self.decode_first_with_difference(
            component_data,
            base_quants,
            prog_quants,
            None,
            FirstPassOptions {
                quant_idx,
                quality,
                use_reduce_extrapolate,
            },
        )
    }

    /// Decode a first pass and add difference-tile deltas to a retained DWT
    /// reference.
    fn decode_first_with_difference(
        &mut self,
        component_data: [&[u8]; 3],
        base_quants: [&ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        reference: Option<&DecDwtQ>,
        options: FirstPassOptions,
    ) -> Result<(), RlgrError> {
        let mut pass = PassBuffers::new();
        prepare_first(
            component_data,
            prog_quants,
            reference,
            options.use_reduce_extrapolate,
            &mut pass,
        )?;
        self.commit_first(&pass, base_quants, prog_quants, reference.is_some(), &options);
        Ok(())
    }

    /// NIM: the second half of a first pass: the tile takes the pass decoded by
    /// [`prepare_first`]. Cannot fail.
    fn commit_first(
        &mut self,
        pass: &PassBuffers,
        base_quants: [&ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        is_difference: bool,
        options: &FirstPassOptions,
    ) {
        self.coefficients = pass.coefficients;
        self.sign = pass.sign;
        self.pass = 1;
        self.quality = options.quality;
        self.quant_idx = options.quant_idx;
        self.base_quant = [*base_quants[0], *base_quants[1], *base_quants[2]];
        self.use_reduce_extrapolate = options.use_reduce_extrapolate;
        self.is_difference = is_difference;
        self.prog_quant = prog_quants;
    }

    /// Decode an upgrade-pass tile (TILE_UPGRADE).
    ///
    /// Accumulates refinement data into existing coefficients.
    /// On error, leaves the tile at its prior upgrade state.
    ///
    /// # Arguments
    /// - `srl_data`: SRL-encoded streams for [Y, Cb, Cr]
    /// - `raw_data`: raw bit streams for [Y, Cb, Cr]
    /// - `prog_quants`: progressive quantization for this upgrade level
    /// - `quality`: progressive quality byte for this pass
    pub fn decode_upgrade(
        &mut self,
        srl_data: [&[u8]; 3],
        raw_data: [&[u8]; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quality: u8,
    ) -> Result<(), SrlError> {
        // NIM: everything that can fail first, then the tile is refined in place.
        // IronRDP refined copies of the coefficients and signs (72 KB) and copied
        // them back, so that a failure left the tile as it was; this does too.
        let mut pass = PassBuffers::new();
        self.prepare_upgrade(srl_data, prog_quants, &mut pass)?;
        self.commit_upgrade(raw_data, prog_quants, quality, &pass);
        Ok(())
    }

    /// NIM: the part of an upgrade pass that can fail, which leaves the tile as it
    /// is: each component's SRL values, into `pass.coefficients`.
    fn prepare_upgrade(
        &self,
        srl_data: [&[u8]; 3],
        prog_quants: [ComponentCodecQuant; 3],
        pass: &mut PassBuffers,
    ) -> Result<(), SrlError> {
        for c in 0..3 {
            decode_upgrade_srl(
                srl_data[c],
                &self.prog_quant[c],
                &prog_quants[c],
                self.use_reduce_extrapolate,
                &self.sign[c],
                &mut pass.coefficients[c],
            )?;
        }
        Ok(())
    }

    /// NIM: the rest of an upgrade pass, after [`Self::prepare_upgrade`]: the tile
    /// is refined in place. Cannot fail.
    fn commit_upgrade(
        &mut self,
        raw_data: [&[u8]; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quality: u8,
        pass: &PassBuffers,
    ) {
        let prev_prog_quant = self.prog_quant;
        for c in 0..3 {
            apply_upgrade(
                raw_data[c],
                &prev_prog_quant[c],
                &prog_quants[c],
                self.use_reduce_extrapolate,
                &pass.coefficients[c],
                &mut self.coefficients[c],
                &mut self.sign[c],
            );
        }

        self.prog_quant = prog_quants;
        self.quality = quality;
        self.pass = self.pass.saturating_add(1);
    }

    /// Reconstruct the tile to spatial domain and write RGBA pixels.
    ///
    /// Applies base dequantization and inverse DWT to each component, then
    /// YCbCr-to-RGB color conversion. The pixel buffer receives 64x64 RGBA
    /// pixels (16384 bytes).
    ///
    /// # Panics
    ///
    /// Panics if `pixels` has fewer than 64 * 64 * 4 = 16384 bytes.
    #[expect(clippy::similar_names, reason = "y/cb/cr are standard YCbCr component names")]
    pub fn reconstruct_to_rgba(&self, pixels: &mut [u8]) {
        assert!(pixels.len() >= 64 * 64 * 4, "pixel buffer too small");

        // Copy coefficients to scratch buffers for in-place DWT
        let mut y_buf = self.coefficients[0];
        let mut cb_buf = self.coefficients[1];
        let mut cr_buf = self.coefficients[2];
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];

        // The progressive state remains in DecDwtQ form until all refinements are applied.
        dequantize_component_ccq(&mut y_buf, &self.base_quant[0], self.use_reduce_extrapolate);
        dequantize_component_ccq(&mut cb_buf, &self.base_quant[1], self.use_reduce_extrapolate);
        dequantize_component_ccq(&mut cr_buf, &self.base_quant[2], self.use_reduce_extrapolate);

        // Inverse DWT.
        if self.use_reduce_extrapolate {
            crate::dwt_extrapolate::decode(&mut y_buf, &mut temp);
            crate::dwt_extrapolate::decode(&mut cb_buf, &mut temp);
            crate::dwt_extrapolate::decode(&mut cr_buf, &mut temp);
        } else {
            let mut dwt_temp = [0i16; COEFFICIENTS_PER_COMPONENT];
            crate::dwt::decode(&mut y_buf, &mut dwt_temp);
            crate::dwt::decode(&mut cb_buf, &mut dwt_temp);
            crate::dwt::decode(&mut cr_buf, &mut dwt_temp);
        }

        // YCbCr to RGBA conversion.
        // NIM: in 32-bit arithmetic, which the compiler vectorizes, when every
        // sample is small enough for it to be exact (always, for image data);
        // otherwise IronRDP's 64-bit per-pixel conversion.
        let pixels = &mut pixels[..64 * 64 * 4];
        if [&y_buf, &cb_buf, &cr_buf].iter().all(|c| fits_i32_conversion(&c[..])) {
            ycbcr_to_rgba_i32(&y_buf, &cb_buf, &cr_buf, pixels);
        } else {
            for i in 0..64 * 64 {
                let [r, g, b] = ycbcr_to_rgb(y_buf[i], cb_buf[i], cr_buf[i]);
                let off = i * 4;
                pixels[off] = r;
                pixels[off + 1] = g;
                pixels[off + 2] = b;
                pixels[off + 3] = 0xFF;
            }
        }
    }
}

impl Default for TileState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Surface tile grid
// ---------------------------------------------------------------------------

/// Grid of progressive tiles for a single surface.
///
/// Manages tile state for a surface, shared by every codec context on it.
/// Tiles are lazily allocated on first access to avoid upfront memory
/// cost for surfaces that only partially receive progressive updates.
pub struct SurfaceTiles {
    /// Width of the surface in tiles (ceildiv of pixel width by 64).
    pub tiles_wide: u16,
    /// Height of the surface in tiles.
    pub tiles_high: u16,
    /// Whether the associated context uses reduce-extrapolate DWT.
    pub use_reduce_extrapolate: bool,
    /// Tile storage, indexed by `y_idx * tiles_wide + x_idx`.
    /// `None` entries haven't received any progressive data yet.
    pub tiles: Vec<Option<Box<TileState>>>,
}

impl SurfaceTiles {
    /// Create a new tile grid for the given surface dimensions.
    ///
    /// Returns [`ProgressiveDecodeError::SurfaceTooLarge`] if either axis
    /// exceeds [`MAX_SURFACE_DIM`]. The check rejects only inputs that exceed
    /// the MS-RDPEGFX 2.2.2.14 normative ceiling (32766 px), so every
    /// spec-conformant surface is accepted.
    pub fn new(
        width_pixels: u16,
        height_pixels: u16,
        use_reduce_extrapolate: bool,
    ) -> Result<Self, ProgressiveDecodeError> {
        if width_pixels > MAX_SURFACE_DIM || height_pixels > MAX_SURFACE_DIM {
            return Err(ProgressiveDecodeError::SurfaceTooLarge {
                width: width_pixels,
                height: height_pixels,
            });
        }

        let tiles_wide = width_pixels.div_ceil(64);
        let tiles_high = height_pixels.div_ceil(64);
        let count = usize::from(tiles_wide) * usize::from(tiles_high);

        Ok(Self {
            tiles_wide,
            tiles_high,
            use_reduce_extrapolate,
            tiles: core::iter::repeat_with(|| None).take(count).collect(),
        })
    }

    /// Get or create the tile at the given grid position.
    ///
    /// Returns `None` if the coordinates are out of bounds.
    pub fn get_or_create(&mut self, x_idx: u16, y_idx: u16) -> Option<&mut TileState> {
        let idx = self.tile_index(x_idx, y_idx)?;
        let tile = self.tiles[idx].get_or_insert_with(|| {
            let mut t = Box::new(TileState::new());
            t.use_reduce_extrapolate = self.use_reduce_extrapolate;
            t
        });
        Some(tile)
    }

    /// Get the tile at the given grid position, if it exists.
    pub fn get(&self, x_idx: u16, y_idx: u16) -> Option<&TileState> {
        let idx = self.tile_index(x_idx, y_idx)?;
        self.tiles[idx].as_deref()
    }

    /// Reset all tiles (e.g., on context reset or surface resize).
    pub fn reset(&mut self) {
        for tile in &mut self.tiles {
            *tile = None;
        }
    }

    fn tile_index(&self, x_idx: u16, y_idx: u16) -> Option<usize> {
        if x_idx >= self.tiles_wide || y_idx >= self.tiles_high {
            return None;
        }
        Some(usize::from(y_idx) * usize::from(self.tiles_wide) + usize::from(x_idx))
    }
}

// ---------------------------------------------------------------------------
// Progressive decoder (EGFX integration)
// ---------------------------------------------------------------------------

/// Decoded tile pixel data for compositing onto a surface.
pub struct DecodedTile {
    /// Tile grid X coordinate (tile column).
    pub x_idx: u16,
    /// Tile grid Y coordinate (tile row).
    pub y_idx: u16,
    /// RGBA pixel data (64x64 = 16384 bytes).
    pub pixels: Vec<u8>,
    /// Surface-relative rectangles where this tile is visible, clipped to the
    /// Progressive REGION and surface bounds.
    pub update_rectangles: Vec<ExclusiveRectangle>,
}

/// Per-axis cap on surface dimensions, in pixels.
///
/// Per MS-RDPEGFX 2.2.2.14 RDPGFX_RESET_GRAPHICS_PDU, the normative maximum
/// allowed width and height are 32766 pixels. We round up to 32768 so that
/// the cap accepts every spec-conformant surface while bounding the
/// per-surface tile-grid allocation: at the cap the backing
/// `Vec<Option<Box<TileState>>>` is 512 * 512 = 262144 slots * 8 bytes per
/// slot = 2 MiB of pointer storage per surface before any tile is populated.
pub const MAX_SURFACE_DIM: u16 = 32768;

/// Maximum aggregate rectangle visits while clipping one progressive bitmap payload.
///
/// `Region::union_rectangle` scans the normalized rectangle list, and each
/// tile intersection scans that list again. Charging both operations bounds
/// server-controlled CPU and allocation amplification without rejecting a
/// large `numRects` solely because many rectangles collapse to a simple region.
const MAX_REGION_CLIPPING_WORK: usize = 1 << 20;

/// Error type for progressive decoding operations.
#[derive(Debug)]
pub enum ProgressiveDecodeError {
    /// PDU parsing failed.
    Pdu(ironrdp_core::DecodeError),
    /// RLGR decode failed within a tile.
    Rlgr(RlgrError),
    /// SRL decode failed within an upgrade tile.
    Srl(SrlError),
    /// The progressive stream is missing a required block.
    MissingBlock(&'static str),
    /// Tile coordinates are out of bounds for the surface.
    TileOutOfBounds { x_idx: u16, y_idx: u16 },
    /// Region references a quant index beyond the table.
    InvalidQuantIndex { index: usize, table_len: usize },
    /// A difference tile has no previously decoded state to use as its reference.
    MissingTileReference { x_idx: u16, y_idx: u16 },
    /// Surface dimensions exceed [`MAX_SURFACE_DIM`] per axis.
    SurfaceTooLarge { width: u16, height: u16 },
}

impl core::fmt::Display for ProgressiveDecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pdu(e) => write!(f, "progressive PDU decode: {e}"),
            Self::Rlgr(e) => write!(f, "progressive RLGR decode: {e}"),
            Self::Srl(e) => write!(f, "progressive srl decode: {e}"),
            Self::MissingBlock(name) => write!(f, "progressive stream missing {name} block"),
            Self::TileOutOfBounds { x_idx, y_idx } => {
                write!(f, "tile ({x_idx}, {y_idx}) out of surface bounds")
            }
            Self::InvalidQuantIndex { index, table_len } => {
                write!(f, "quant index {index} exceeds table length {table_len}")
            }
            Self::MissingTileReference { x_idx, y_idx } => {
                write!(f, "difference tile ({x_idx}, {y_idx}) has no retained reference")
            }
            Self::SurfaceTooLarge { width, height } => {
                write!(
                    f,
                    "surface dimensions {width}x{height} exceed per-axis cap of {MAX_SURFACE_DIM} \
                     (MS-RDPEGFX 2.2.2.14 normative ceiling: 32766)"
                )
            }
        }
    }
}

impl From<ironrdp_core::DecodeError> for ProgressiveDecodeError {
    fn from(e: ironrdp_core::DecodeError) -> Self {
        Self::Pdu(e)
    }
}

impl From<RlgrError> for ProgressiveDecodeError {
    fn from(e: RlgrError) -> Self {
        Self::Rlgr(e)
    }
}

impl From<SrlError> for ProgressiveDecodeError {
    fn from(e: SrlError) -> Self {
        Self::Srl(e)
    }
}

fn charge_region_clipping_work(used: &mut usize, units: usize) -> Result<(), ProgressiveDecodeError> {
    match (*used).checked_add(units) {
        Some(total) if total <= MAX_REGION_CLIPPING_WORK => {
            *used = total;
            Ok(())
        }
        _ => Err(ProgressiveDecodeError::Pdu(invalid_field_err!(
            "rects",
            "progressive REGION clipping work limit exceeded"
        ))),
    }
}

/// High-level progressive bitmap decoder for EGFX WireToSurface2 processing.
///
/// Maintains progressive tile state and sub-band references per surface across
/// frames. Windows moves a surface to a new codec context ID mid-session and
/// keeps refining tiles, and REGION blocks reusing tiles sent earlier in the
/// same frame, across that switch, so tile state cannot be split by codec
/// context. FreeRDP likewise keeps one progressive tile grid per surface.
/// Two surfaces never share progressive state.
/// Feed it progressive bitmap data from `WireToSurface2Pdu.bitmap_data` and get
/// back decoded RGBA tiles for compositing. Call [`Self::begin_frame`] and
/// [`Self::end_frame`] around an RDPGFX frame so REGION blocks in separate
/// bitmap payloads can share tiles.
///
/// # Usage
///
/// ```ignore
/// let mut decoder = ProgressiveDecoder::new();
///
/// // On receiving WireToSurface2Pdu:
/// let tiles = decoder.decode_bitmap(
///     pdu.surface_id,
///     pdu.codec_context_id,
///     surface_width, surface_height,
///     &pdu.bitmap_data,
/// )?;
///
/// for tile in &tiles {
///     for rectangle in &tile.update_rectangles {
///         blit_tile_region(surface, tile.x_idx, tile.y_idx, rectangle, &tile.pixels);
///     }
/// }
/// ```
pub struct ProgressiveDecoder {
    surfaces: BTreeMap<u16, SurfaceTiles>,
    references: References,
    frame_tiles: BTreeMap<u16, BTreeSet<(u16, u16)>>,
    frame_active: bool,
    surface_context_flags: BTreeMap<u16, bool>,
    /// NIM: buffers for passes decoded on all cores, kept for the next region.
    pass_buffers: Vec<Box<PassBuffers>>,
    /// NIM: decode every region's tiles one after the other, IronRDP's way; set
    /// only by the tests that check the parallel decode against it.
    serial: bool,
}

impl ProgressiveDecoder {
    /// Create a new progressive decoder with no surface state.
    pub fn new() -> Self {
        Self {
            surfaces: BTreeMap::new(),
            references: References::default(),
            frame_tiles: BTreeMap::new(),
            frame_active: false,
            surface_context_flags: BTreeMap::new(),
            pass_buffers: Vec::new(),
            serial: false,
        }
    }

    /// Start an RDPGFX frame, resetting the set of tiles available to REGION blocks.
    pub fn begin_frame(&mut self) {
        self.frame_tiles.clear();
        self.frame_active = true;
    }

    /// Finish an RDPGFX frame and discard its transient tile references.
    pub fn end_frame(&mut self) {
        self.frame_tiles.clear();
        self.frame_active = false;
    }

    /// Decode a progressive bitmap stream from WireToSurface2Pdu.
    ///
    /// Parses the progressive block stream, updates per-tile state, and
    /// returns RGBA pixel data for each tile that was updated.
    ///
    /// # Arguments
    /// - `surface_id`: surface ID from the WireToSurface2Pdu
    /// - `codec_context_id`: context ID from the WireToSurface2Pdu; every context of a
    ///   surface decodes into the same tile grid, so it does not select any state
    /// - `surface_width`: surface width in pixels (for tile grid sizing)
    /// - `surface_height`: surface height in pixels
    /// - `bitmap_data`: raw progressive block stream from the PDU
    pub fn decode_bitmap(
        &mut self,
        surface_id: u16,
        _codec_context_id: u32,
        surface_width: u16,
        surface_height: u16,
        bitmap_data: &[u8],
    ) -> Result<Vec<DecodedTile>, ProgressiveDecodeError> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveBlock, decode_progressive_stream};

        let blocks = decode_progressive_stream(bitmap_data)?;

        // Extract the band-layout flag from the CONTEXT block when present.
        // Per MS-RDPEGFX 2.2.4.2 the SYNC + CONTEXT blocks establish a codec
        // context once and are not required to be
        // repeated on subsequent frames that reference the same context.
        // Real-world servers (xrdp, GNOME Remote Desktop) omit the CONTEXT
        // block on every frame after the first one that established the
        // context. The strict requirement rejected each of those frames with
        // `MissingBlock("CONTEXT")`, freezing the image on the coarse first
        // pass.
        //
        // Fall back to the value the surface's tile grid was created with, then to the last
        // one this surface described: Windows opens a new codec context id mid-session,
        // deletes the previous one, and never repeats SYNC + CONTEXT. The retained value is
        // scoped to its surface and released with it. Only error when no source is available
        // at all.
        let signalled = blocks.iter().find_map(|block| match block {
            ProgressiveBlock::Context(ctx) => Some(ctx.uses_reduce_extrapolate()),
            _ => None,
        });
        if let Some(flag) = signalled {
            self.surface_context_flags.insert(surface_id, flag);
        }
        let use_reduce_extrapolate = signalled
            .or_else(|| {
                self.surfaces
                    .get(&surface_id)
                    .map(|surface| surface.use_reduce_extrapolate)
            })
            .or_else(|| self.surface_context_flags.get(&surface_id).copied())
            .ok_or(ProgressiveDecodeError::MissingBlock("CONTEXT"))?;

        // Direct users of the decoder get one self-contained frame per call.
        // The EGFX client brackets multiple payloads with begin_frame/end_frame.
        if !self.frame_active {
            self.frame_tiles.clear();
        }

        let (surfaces, references, all_frame_tiles, pass_buffers) = (
            &mut self.surfaces,
            &mut self.references,
            &mut self.frame_tiles,
            &mut self.pass_buffers,
        );
        let serial = self.serial;

        // Every codec context on a surface decodes into the surface's tile grid.
        let surface = match surfaces.entry(surface_id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(SurfaceTiles::new(
                surface_width,
                surface_height,
                use_reduce_extrapolate,
            )?),
        };

        // If surface dimensions changed, reallocate the tile grid.
        let expected_wide = surface_width.div_ceil(TILE_DIM);
        let expected_high = surface_height.div_ceil(TILE_DIM);
        let surface_resized = surface.tiles_wide != expected_wide || surface.tiles_high != expected_high;
        if surface_resized {
            *surface = SurfaceTiles::new(surface_width, surface_height, use_reduce_extrapolate)?;
        }
        surface.use_reduce_extrapolate = use_reduce_extrapolate;

        let frame_tiles = all_frame_tiles.entry(surface_id).or_default();
        if surface_resized {
            frame_tiles.clear();
        }

        let mut decoded_tiles = Vec::new();
        let mut region_clipping_work = 0;

        // Process REGION blocks only inside the first FRAME_BEGIN/FRAME_END
        // pair in this bitmap stream. Codec state persists across RDPGFX
        // frames, while frame_tiles persists only across payloads in one frame.
        let mut in_frame = false;
        let mut frame_ended = false;
        for block in &blocks {
            let region = match block {
                ProgressiveBlock::FrameBegin(_) if !frame_ended => {
                    in_frame = true;
                    continue;
                }
                ProgressiveBlock::FrameEnd(_) => {
                    in_frame = false;
                    frame_ended = true;
                    continue;
                }
                ProgressiveBlock::Region(r) if in_frame => r,
                _ => continue,
            };

            // NIM: tiles are decoded into their state here, in order, and turned
            // into pixels below, on all cores, once per tile shown. IronRDP made the
            // pixels of each tile as it decoded it, on one core; the pixels are the
            // same, since nothing changes a tile's state between the two.
            let mut region_tiles = BTreeSet::new();
            // NIM: a region's tiles are decoded on all cores when no tile appears
            // twice in it (the decode of one tile then never depends on another's).
            let distinct = {
                let mut seen = BTreeSet::new();
                region.tiles.iter().all(|tile| seen.insert(tile_position(tile)))
            };
            if region.tiles.len() > 1 && distinct && !serial {
                let (decoded, error) = decode_tiles_in_parallel(
                    surface_id,
                    surface,
                    references,
                    &region.tiles,
                    &region.quant_vals,
                    &region.quant_prog_vals,
                    use_reduce_extrapolate,
                    pass_buffers,
                );
                for key in decoded {
                    frame_tiles.insert(key);
                    region_tiles.insert(key);
                }
                if let Some(error) = error {
                    return Err(error);
                }
            } else {
                for tile_block in &region.tiles {
                    let decoded = decode_tile_block(
                        surface_id,
                        surface,
                        references,
                        tile_block,
                        &region.quant_vals,
                        &region.quant_prog_vals,
                        use_reduce_extrapolate,
                    )?;
                    if let Some(key) = decoded {
                        frame_tiles.insert(key);
                        region_tiles.insert(key);
                    }
                }
            }

            let mut clipping_region = Region::new();
            for rectangle in &region.rects {
                let left = rectangle.x.min(surface_width);
                let top = rectangle.y.min(surface_height);
                let right = rectangle.x.saturating_add(rectangle.width).min(surface_width);
                let bottom = rectangle.y.saturating_add(rectangle.height).min(surface_height);
                if left < right && top < bottom {
                    charge_region_clipping_work(
                        &mut region_clipping_work,
                        clipping_region.rectangles.len().saturating_add(1),
                    )?;
                    clipping_region.union_rectangle(InclusiveRectangle {
                        left,
                        top,
                        right: right - 1,
                        bottom: bottom - 1,
                    });
                }
            }

            // REGION rectangles may be covered by tiles sent in an earlier REGION
            // within the same frame, including one sent under another codec context,
            // so clip them against every tile this surface has received in the frame
            // rather than only the newly decoded tiles.
            let mut shown = Vec::new();
            for &(x_idx, y_idx) in frame_tiles.iter() {
                charge_region_clipping_work(&mut region_clipping_work, clipping_region.rectangles.len().max(1))?;
                let left = x_idx.saturating_mul(TILE_DIM);
                let top = y_idx.saturating_mul(TILE_DIM);
                let right = left.saturating_add(TILE_DIM).min(surface_width);
                let bottom = top.saturating_add(TILE_DIM).min(surface_height);
                if left >= right || top >= bottom {
                    continue;
                }

                let update_rectangles = clipping_region
                    .intersect_rectangle(&InclusiveRectangle {
                        left,
                        top,
                        right: right - 1,
                        bottom: bottom - 1,
                    })
                    .rectangles
                    .into_iter()
                    .map(|rectangle| ExclusiveRectangle {
                        left: rectangle.left,
                        top: rectangle.top,
                        right: rectangle.right + 1,
                        bottom: rectangle.bottom + 1,
                    })
                    .collect::<Vec<_>>();
                if update_rectangles.is_empty() {
                    continue;
                }

                // Decoded in this region, or earlier in the frame and still held.
                if region_tiles.contains(&(x_idx, y_idx)) || surface.get(x_idx, y_idx).is_some() {
                    shown.push((x_idx, y_idx, update_rectangles));
                }
            }

            let surface: &SurfaceTiles = surface;
            let tiles: Vec<DecodedTile> = shown
                .into_par_iter()
                .filter_map(|(x_idx, y_idx, update_rectangles)| {
                    let tile_state = surface.get(x_idx, y_idx)?;
                    let mut pixels = vec![0u8; usize::from(TILE_DIM) * usize::from(TILE_DIM) * TILE_BYTES_PER_PIXEL];
                    tile_state.reconstruct_to_rgba(&mut pixels);
                    Some(DecodedTile {
                        x_idx,
                        y_idx,
                        pixels,
                        update_rectangles,
                    })
                })
                .collect();
            decoded_tiles.extend(tiles);
        }

        if !self.frame_active {
            self.frame_tiles.clear();
        }

        Ok(decoded_tiles)
    }

    /// Handle RDPGFX_DELETE_ENCODING_CONTEXT for a codec context.
    ///
    /// A progressive tile context belongs to a surface tile and can be shared by
    /// several codec contexts ([MS-RDPEGFX] 3.3.1.2). Windows deletes the previous
    /// context after it has opened the next one, which keeps refining the same
    /// tiles, so tile state stays with the surface.
    pub fn delete_context(&mut self, _surface_id: u16, _codec_context_id: u32) {}

    /// Delete the progressive state of a surface.
    ///
    /// Call this when discarding a surface so a subsequent surface with the
    /// same ID cannot inherit stale Progressive tile state.
    pub fn delete_surface(&mut self, surface_id: u16) {
        self.surfaces.remove(&surface_id);
        self.references
            .retain(|(reference_surface_id, _, _)| *reference_surface_id != surface_id);
        self.frame_tiles.remove(&surface_id);
        self.surface_context_flags.remove(&surface_id);
    }

    /// Reset tile state while retaining surface sub-band references.
    pub fn reset(&mut self) {
        self.surfaces.clear();
        self.frame_tiles.clear();
        self.frame_active = false;
    }
}

/// Resolve the progressive quantization values a tile's `quality` byte selects.
///
/// Per [MS-RDPEGFX] 2.2.4.2.1.5.2 `quality` indexes the REGION's `quantProgVals`, except for
/// the reserved value 0xFF, which selects full quality instead of indexing. Windows servers
/// send 0xFF with an empty table, so treating it as an index rejects every tile they encode.
fn progressive_quant_for(
    quality: u8,
    prog_quant_vals: &[ProgressiveCodecQuant],
) -> Result<ProgressiveCodecQuant, ProgressiveDecodeError> {
    const FULL_QUALITY: u8 = 0xFF;

    if quality == FULL_QUALITY {
        return Ok(ProgressiveCodecQuant {
            quality,
            y_quant: ComponentCodecQuant::LOSSLESS,
            cb_quant: ComponentCodecQuant::LOSSLESS,
            cr_quant: ComponentCodecQuant::LOSSLESS,
        });
    }

    prog_quant_vals
        .get(usize::from(quality))
        .copied()
        .ok_or(ProgressiveDecodeError::InvalidQuantIndex {
            index: usize::from(quality),
            table_len: prog_quant_vals.len(),
        })
}

/// NIM: where a tile block goes in the tile grid.
fn tile_position(tile: &ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>) -> (u16, u16) {
    use ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile;
    match tile {
        ProgressiveTile::Simple(t) => (t.x_idx, t.y_idx),
        ProgressiveTile::First(t) => (t.x_idx, t.y_idx),
        ProgressiveTile::Upgrade(t) => (t.x_idx, t.y_idx),
    }
}

/// NIM: one tile's pass, checked and ready to decode.
struct TileJob<'a> {
    /// Its place among the region's tile blocks.
    block: usize,
    /// The tile's slot in the surface's grid.
    slot: usize,
    position: (u16, u16),
    pass: JobPass<'a>,
}

enum JobPass<'a> {
    First {
        data: [&'a [u8]; 3],
        base_quants: [ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        is_difference: bool,
        options: FirstPassOptions,
    },
    Upgrade {
        srl: [&'a [u8]; 3],
        raw: [&'a [u8]; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quality: u8,
    },
}

/// NIM: decodes a region's tiles, which are all different, on all cores, with
/// exactly the outcome of [`decode_tile_block`] on each in turn: the tiles before
/// the first that fails are decoded, that one and those after it are not, and the
/// first failure is returned. Returns the tiles decoded, in order.
///
/// Every check `decode_tile_block` makes before decoding is made here first, in
/// order, as are its `get_or_create` calls. The passes are then decoded on all
/// cores into separate buffers, which changes no tile; the tiles before the first
/// failure take their passes, on all cores; and their references are updated in
/// order.
#[expect(clippy::too_many_arguments, reason = "the decoder's parts, borrowed separately")]
fn decode_tiles_in_parallel(
    surface_id: u16,
    surface: &mut SurfaceTiles,
    references: &mut References,
    tiles: &[ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>],
    quant_vals: &[ComponentCodecQuant],
    prog_quant_vals: &[ProgressiveCodecQuant],
    use_reduce_extrapolate: bool,
    pass_buffers: &mut Vec<Box<PassBuffers>>,
) -> (Vec<(u16, u16)>, Option<ProgressiveDecodeError>) {
    use ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile;
    use rayon::iter::{IndexedParallelIterator as _, IntoParallelRefIterator as _, IntoParallelRefMutIterator as _};

    let quant = |indices: [u8; 3]| -> Result<[ComponentCodecQuant; 3], ProgressiveDecodeError> {
        let mut found = [ComponentCodecQuant::LOSSLESS; 3];
        for (slot, index) in found.iter_mut().zip(indices) {
            *slot = *quant_vals.get(usize::from(index)).ok_or(ProgressiveDecodeError::InvalidQuantIndex {
                index: indices.iter().map(|&i| usize::from(i)).max().unwrap_or(0),
                table_len: quant_vals.len(),
            })?;
        }
        Ok(found)
    };

    // Checks, in order, as decode_tile_block makes them.
    let mut jobs = Vec::with_capacity(tiles.len());
    let mut check_error = None;
    // Tiles the checks created (block, slot): those after a tile that then fails to
    // decode are removed again, as decode_tile_block would not have reached them.
    let mut created = Vec::new();
    for (block, tile_block) in tiles.iter().enumerate() {
        let (x_idx, y_idx) = tile_position(tile_block);
        if let Some(slot) = surface.tile_index(x_idx, y_idx)
            && surface.tiles[slot].is_none()
        {
            created.push((block, slot));
        }
        let job = (|| -> Result<Option<TileJob<'_>>, ProgressiveDecodeError> {
            match tile_block {
                ProgressiveTile::Simple(tile) => {
                    let (x_idx, y_idx) = (tile.x_idx, tile.y_idx);
                    let is_difference = tile.flags & TILE_FLAG_DIFFERENCE != 0;
                    let slot = surface
                        .tile_index(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    if is_difference && references.get(&(surface_id, x_idx, y_idx)).is_none() {
                        return Err(ProgressiveDecodeError::MissingTileReference { x_idx, y_idx });
                    }
                    surface
                        .get_or_create(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    let quant_idx = [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr];
                    let base_quants = quant(quant_idx)?;
                    // TILE_SIMPLE uses lossless progressive quant (no progressive refinement)
                    let prog = ComponentCodecQuant::LOSSLESS;
                    Ok(Some(TileJob {
                        block,
                        slot,
                        position: (x_idx, y_idx),
                        pass: JobPass::First {
                            data: [tile.y_data, tile.cb_data, tile.cr_data],
                            base_quants,
                            prog_quants: [prog; 3],
                            is_difference,
                            options: FirstPassOptions {
                                quant_idx,
                                quality: 0xFF, // full quality
                                use_reduce_extrapolate,
                            },
                        },
                    }))
                }
                ProgressiveTile::First(tile) => {
                    let (x_idx, y_idx) = (tile.x_idx, tile.y_idx);
                    let is_difference = tile.flags & TILE_FLAG_DIFFERENCE != 0;
                    let slot = surface
                        .tile_index(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    if is_difference && references.get(&(surface_id, x_idx, y_idx)).is_none() {
                        return Err(ProgressiveDecodeError::MissingTileReference { x_idx, y_idx });
                    }
                    surface
                        .get_or_create(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    let quant_idx = [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr];
                    let base_quants = quant(quant_idx)?;
                    let pq = progressive_quant_for(tile.quality, prog_quant_vals)?;
                    Ok(Some(TileJob {
                        block,
                        slot,
                        position: (x_idx, y_idx),
                        pass: JobPass::First {
                            data: [tile.y_data, tile.cb_data, tile.cr_data],
                            base_quants,
                            prog_quants: [pq.y_quant, pq.cb_quant, pq.cr_quant],
                            is_difference,
                            options: FirstPassOptions {
                                quant_idx,
                                quality: tile.quality,
                                use_reduce_extrapolate,
                            },
                        },
                    }))
                }
                ProgressiveTile::Upgrade(tile) => {
                    let (x_idx, y_idx) = (tile.x_idx, tile.y_idx);
                    let slot = surface
                        .tile_index(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    let tile_state = surface
                        .get_or_create(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;
                    // If this tile hasn't had a first pass, skip the upgrade
                    if tile_state.pass == 0 {
                        return Ok(None);
                    }
                    let pq = progressive_quant_for(tile.quality, prog_quant_vals)?;
                    Ok(Some(TileJob {
                        block,
                        slot,
                        position: (x_idx, y_idx),
                        pass: JobPass::Upgrade {
                            srl: [tile.y_srl_data, tile.cb_srl_data, tile.cr_srl_data],
                            raw: [tile.y_raw_data, tile.cb_raw_data, tile.cr_raw_data],
                            prog_quants: [pq.y_quant, pq.cb_quant, pq.cr_quant],
                            quality: tile.quality,
                        },
                    }))
                }
            }
        })();
        match job {
            Ok(Some(job)) => jobs.push(job),
            Ok(None) => {}
            Err(error) => {
                check_error = Some(error);
                break;
            }
        }
    }

    // Decode every pass into its own buffer, on all cores; no tile changes.
    while pass_buffers.len() < jobs.len() {
        pass_buffers.push(Box::new(PassBuffers::new()));
    }
    let buffers = &mut pass_buffers[..jobs.len()];
    let surface_view: &SurfaceTiles = surface;
    let references_view: &References = references;
    let prepared: Vec<Result<(), ProgressiveDecodeError>> = jobs
        .par_iter()
        .zip(buffers.par_iter_mut())
        .map(|(job, buffer)| match &job.pass {
            JobPass::First {
                data,
                prog_quants,
                is_difference,
                options,
                ..
            } => {
                let reference = if *is_difference {
                    references_view.get(&(surface_id, job.position.0, job.position.1))
                } else {
                    None
                };
                prepare_first(*data, *prog_quants, reference, options.use_reduce_extrapolate, buffer)
                    .map_err(ProgressiveDecodeError::from)
            }
            JobPass::Upgrade { srl, prog_quants, .. } => surface_view.tiles[job.slot]
                .as_deref()
                .expect("created when checked")
                .prepare_upgrade(*srl, *prog_quants, buffer)
                .map_err(ProgressiveDecodeError::from),
        })
        .collect();

    // The first failure, in order, ends the region; the tiles before it take
    // their passes.
    let failed = prepared.iter().position(Result::is_err);
    let done = failed.unwrap_or(jobs.len());
    if let Some(index) = failed {
        let block = jobs[index].block;
        for &(created_block, slot) in &created {
            if created_block > block {
                surface.tiles[slot] = None;
            }
        }
    }
    let error = match failed {
        Some(index) => prepared.into_iter().nth(index).and_then(Result::err),
        None => check_error,
    };

    let mut taken: Vec<Box<TileState>> = jobs[..done]
        .iter()
        .map(|job| surface.tiles[job.slot].take().expect("created when checked"))
        .collect();
    taken
        .par_iter_mut()
        .zip(jobs[..done].par_iter())
        .zip(pass_buffers[..done].par_iter())
        .for_each(|((tile, job), buffer)| match &job.pass {
            JobPass::First {
                base_quants,
                prog_quants,
                is_difference,
                options,
                ..
            } => tile.commit_first(
                buffer,
                [&base_quants[0], &base_quants[1], &base_quants[2]],
                *prog_quants,
                *is_difference,
                options,
            ),
            JobPass::Upgrade {
                raw,
                prog_quants,
                quality,
                ..
            } => tile.commit_upgrade(*raw, *prog_quants, *quality, buffer),
        });

    let mut decoded = Vec::with_capacity(done);
    for (tile, job) in taken.into_iter().zip(&jobs[..done]) {
        references.set((surface_id, job.position.0, job.position.1), &tile.coefficients);
        surface.tiles[job.slot] = Some(tile);
        decoded.push(job.position);
    }
    (decoded, error)
}

#[expect(
    clippy::similar_names,
    reason = "q_y/q_cb/q_cr are standard component quant index names"
)]
fn decode_tile_block(
    surface_id: u16,
    surface: &mut SurfaceTiles,
    references: &mut References,
    tile_block: &ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>,
    quant_vals: &[ComponentCodecQuant],
    prog_quant_vals: &[ProgressiveCodecQuant],
    use_reduce_extrapolate: bool,
) -> Result<Option<(u16, u16)>, ProgressiveDecodeError> {
    use ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile;

    match tile_block {
        ProgressiveTile::Simple(tile) => {
            let x_idx = tile.x_idx;
            let y_idx = tile.y_idx;
            let is_difference = tile.flags & TILE_FLAG_DIFFERENCE != 0;

            if surface.tile_index(x_idx, y_idx).is_none() {
                return Err(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx });
            }
            let reference_key = (surface_id, x_idx, y_idx);
            let reference = if is_difference {
                Some(
                    references
                        .get(&reference_key)
                        .ok_or(ProgressiveDecodeError::MissingTileReference { x_idx, y_idx })?,
                )
            } else {
                None
            };
            let tile_state = surface
                .get_or_create(x_idx, y_idx)
                .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;

            let q_y = usize::from(tile.quant_idx_y);
            let q_cb = usize::from(tile.quant_idx_cb);
            let q_cr = usize::from(tile.quant_idx_cr);

            if q_y >= quant_vals.len() || q_cb >= quant_vals.len() || q_cr >= quant_vals.len() {
                return Err(ProgressiveDecodeError::InvalidQuantIndex {
                    index: q_y.max(q_cb).max(q_cr),
                    table_len: quant_vals.len(),
                });
            }

            // TILE_SIMPLE uses lossless progressive quant (no progressive refinement)
            let prog = ComponentCodecQuant::LOSSLESS;

            tile_state.decode_first_with_difference(
                [tile.y_data, tile.cb_data, tile.cr_data],
                [&quant_vals[q_y], &quant_vals[q_cb], &quant_vals[q_cr]],
                [prog, prog, prog],
                reference,
                FirstPassOptions {
                    quant_idx: [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr],
                    quality: 0xFF, // full quality
                    use_reduce_extrapolate,
                },
            )?;
            references.set(reference_key, &tile_state.coefficients);

            Ok(Some((x_idx, y_idx)))
        }

        ProgressiveTile::First(tile) => {
            let x_idx = tile.x_idx;
            let y_idx = tile.y_idx;
            let is_difference = tile.flags & TILE_FLAG_DIFFERENCE != 0;

            if surface.tile_index(x_idx, y_idx).is_none() {
                return Err(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx });
            }
            let reference_key = (surface_id, x_idx, y_idx);
            let reference = if is_difference {
                Some(
                    references
                        .get(&reference_key)
                        .ok_or(ProgressiveDecodeError::MissingTileReference { x_idx, y_idx })?,
                )
            } else {
                None
            };
            let tile_state = surface
                .get_or_create(x_idx, y_idx)
                .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;

            let q_y = usize::from(tile.quant_idx_y);
            let q_cb = usize::from(tile.quant_idx_cb);
            let q_cr = usize::from(tile.quant_idx_cr);

            if q_y >= quant_vals.len() || q_cb >= quant_vals.len() || q_cr >= quant_vals.len() {
                return Err(ProgressiveDecodeError::InvalidQuantIndex {
                    index: q_y.max(q_cb).max(q_cr),
                    table_len: quant_vals.len(),
                });
            }

            let pq = progressive_quant_for(tile.quality, prog_quant_vals)?;

            tile_state.decode_first_with_difference(
                [tile.y_data, tile.cb_data, tile.cr_data],
                [&quant_vals[q_y], &quant_vals[q_cb], &quant_vals[q_cr]],
                [pq.y_quant, pq.cb_quant, pq.cr_quant],
                reference,
                FirstPassOptions {
                    quant_idx: [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr],
                    quality: tile.quality,
                    use_reduce_extrapolate,
                },
            )?;
            references.set(reference_key, &tile_state.coefficients);

            Ok(Some((x_idx, y_idx)))
        }

        ProgressiveTile::Upgrade(tile) => {
            let x_idx = tile.x_idx;
            let y_idx = tile.y_idx;

            let tile_state = surface
                .get_or_create(x_idx, y_idx)
                .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;

            // If this tile hasn't had a first pass, skip the upgrade
            if tile_state.pass == 0 {
                return Ok(None);
            }

            let pq = progressive_quant_for(tile.quality, prog_quant_vals)?;

            tile_state.decode_upgrade(
                [tile.y_srl_data, tile.cb_srl_data, tile.cr_srl_data],
                [tile.y_raw_data, tile.cb_raw_data, tile.cr_raw_data],
                [pq.y_quant, pq.cb_quant, pq.cr_quant],
                tile.quality,
            )?;
            references.set((surface_id, x_idx, y_idx), &tile_state.coefficients);

            Ok(Some((x_idx, y_idx)))
        }
    }
}

impl Default for ProgressiveDecoder {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
mod tests {
    use super::*;

    fn minimal_progressive_stream(include_context: bool) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        let region = ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            }],
            quant_vals: vec![],
            quant_prog_vals: vec![],
            flags: 0,
            tiles: vec![],
        };
        let mut blocks = vec![ProgressiveBlock::Sync(ProgressiveSyncPdu)];
        if include_context {
            blocks.push(ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }));
        }
        blocks.extend([
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(region),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ]);

        encode_progressive_stream(&blocks).unwrap()
    }

    #[test]
    fn surface_tiles_rejects_over_cap_dimensions() {
        // At-cap accepted on both axes
        assert!(SurfaceTiles::new(MAX_SURFACE_DIM, MAX_SURFACE_DIM, false).is_ok());

        // One axis over the cap is rejected with SurfaceTooLarge carrying both inputs
        let over_w = MAX_SURFACE_DIM.checked_add(1).unwrap();
        match SurfaceTiles::new(over_w, 1024, false) {
            Err(ProgressiveDecodeError::SurfaceTooLarge { width, height }) => {
                assert_eq!(width, over_w);
                assert_eq!(height, 1024);
            }
            Err(other) => panic!("expected SurfaceTooLarge, got Err({other})"),
            Ok(_) => panic!("expected SurfaceTooLarge, got Ok"),
        }

        match SurfaceTiles::new(1024, over_w, false) {
            Err(ProgressiveDecodeError::SurfaceTooLarge { width, height }) => {
                assert_eq!(width, 1024);
                assert_eq!(height, over_w);
            }
            Err(other) => panic!("expected SurfaceTooLarge, got Err({other})"),
            Ok(_) => panic!("expected SurfaceTooLarge, got Ok"),
        }
    }

    #[test]
    fn standard_band_layout_totals_4096() {
        let bands = standard_band_layout();
        let total: usize = bands.iter().map(|b| b.count()).sum();
        assert_eq!(total, 4096);
    }

    #[test]
    fn standard_band_offsets() {
        let bands = standard_band_layout();
        assert_eq!(bands[0].offset, 0);
        assert_eq!(bands[1].offset, 1024);
        assert_eq!(bands[2].offset, 2048);
        assert_eq!(bands[3].offset, 3072);
        assert_eq!(bands[4].offset, 3328);
        assert_eq!(bands[5].offset, 3584);
        assert_eq!(bands[6].offset, 3840);
        assert_eq!(bands[7].offset, 3904);
        assert_eq!(bands[8].offset, 3968);
        assert_eq!(bands[9].offset, 4032);
    }

    #[test]
    fn sign_capture_tri_state() {
        let coefficients = [10i16, -5, 0, 100, -1, 0];
        let mut sign = [0i8; 6];
        capture_sign(&coefficients, &mut sign);
        assert_eq!(sign, [1, -1, 0, 1, -1, 0]);
    }

    #[test]
    fn progressive_dequantize_ll3_shift() {
        // LL3 is band index 9, at offset 4032 for standard layout
        let mut coefficients = vec![0i16; 4096];
        coefficients[4032] = 5;
        coefficients[4033] = -3;

        let prog_quant = ComponentCodecQuant {
            ll3: 2,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 0,
            lh1: 0,
            hh1: 0,
        };

        progressive_dequantize(&mut coefficients, &prog_quant, false);

        // LL3 uses floor shift: 5 << 2 = 20, -3 << 2 = -12
        assert_eq!(coefficients[4032], 20);
        assert_eq!(coefficients[4033], -12);
    }

    #[test]
    fn progressive_dequantize_non_ll3_preserves_sign() {
        // HL1 is band index 0, at offset 0 for standard layout
        let mut coefficients = vec![0i16; 4096];
        coefficients[0] = 5;
        coefficients[1] = -5;

        let prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 2,
            lh1: 0,
            hh1: 0,
        };

        progressive_dequantize(&mut coefficients, &prog_quant, false);

        // Non-LL3: shift absolute value, preserve sign
        assert_eq!(coefficients[0], 20); // 5 << 2
        assert_eq!(coefficients[1], -20); // -(5 << 2)
    }

    #[test]
    fn progressive_quantize_round_trip() {
        let mut coefficients = vec![0i16; 4096];
        for (i, c) in coefficients.iter_mut().enumerate() {
            *c = (i as i16).wrapping_mul(7);
        }
        let original = coefficients.clone();

        let prog_quant = ComponentCodecQuant {
            ll3: 2,
            hl3: 3,
            lh3: 3,
            hh3: 4,
            hl2: 3,
            lh2: 3,
            hh2: 4,
            hl1: 2,
            lh1: 2,
            hh1: 3,
        };

        progressive_quantize(&mut coefficients, &prog_quant, false);
        progressive_dequantize(&mut coefficients, &prog_quant, false);

        // After quantize->dequantize, values lose precision from truncation
        // but should be in the right ballpark
        for (i, (&a, &b)) in coefficients.iter().zip(original.iter()).enumerate() {
            let err = (i32::from(a) - i32::from(b)).unsigned_abs();
            // Max error bounded by 2^(bit_pos)
            assert!(err < 32, "index {i}: error {err} too large");
        }
    }

    #[test]
    fn raw_bit_reader_basic() {
        let data = [0b10110000, 0b01010000];
        let mut reader = RawBitReader::new(&data);
        assert_eq!(reader.read_bits(4), 0b1011);
        assert_eq!(reader.read_bits(4), 0b0000);
        assert_eq!(reader.read_bits(4), 0b0101);
    }

    #[test]
    fn clamp_i16_limits() {
        assert_eq!(clamp_i16(40000), i16::MAX);
        assert_eq!(clamp_i16(-40000), i16::MIN);
        assert_eq!(clamp_i16(100), 100);
        assert_eq!(clamp_i16(-100), -100);
    }

    #[test]
    fn band_zero_count_counts_correctly() {
        let mut sign = [0i8; 4096];
        // Band 0 (HL1): offset 0, count 1024
        sign[0] = SIGN_POSITIVE;
        sign[1] = SIGN_NEGATIVE;
        sign[2] = SIGN_ZERO;
        // Rest are SIGN_ZERO by default

        let bands = standard_band_layout();
        assert_eq!(band_zero_count(&sign, &bands[0]), 1022); // 1024 - 2 non-zero
    }

    #[test]
    fn ll3_offsets_correct() {
        assert_eq!(ll3_offset(false), 4032);
        assert_eq!(ll3_offset(true), 4015);
    }

    #[test]
    fn upgrade_pass_zero_das_becomes_nonzero() {
        let mut coefficients = vec![0i16; 4096];
        let mut sign = vec![SIGN_POSITIVE; 4096];
        sign[0] = SIGN_ZERO;

        // Set up SRL data that produces a non-zero value for the first position
        // For band 0 (HL1), with num_bits=2, SRL should produce some values
        let prev_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 4,
            lh1: 0,
            hh1: 0,
        };
        let curr_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 2,
            lh1: 0,
            hh1: 0,
        };

        // Zero run 0 (10), positive sign (0), magnitude 1 (1), then a
        // trailing zero byte.
        let srl_data = vec![0b1001_0000, 0x00];
        let raw_data = vec![];

        decode_upgrade_pass(
            &srl_data,
            &raw_data,
            &prev_prog_quant,
            &curr_prog_quant,
            false,
            &mut coefficients,
            &mut sign,
        )
        .unwrap();

        assert_eq!(coefficients[0], 4);
        assert_eq!(sign[0], SIGN_POSITIVE);
    }

    #[test]
    fn upgrade_pass_preserves_component_streams_across_bands() {
        // MS-RDPEGFX 4.1.2.1.2 treats SRL entries in different bands as
        // consecutive. A component also has one raw bit stream for the upgrade.
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_POSITIVE; COEFFICIENTS_PER_COMPONENT];
        sign[0] = SIGN_ZERO;
        sign[1024] = SIGN_ZERO;

        let mut prev_prog_quant = ComponentCodecQuant::LOSSLESS;
        prev_prog_quant.hl1 = 1;
        prev_prog_quant.lh1 = 1;

        // The bits encode +1 in HL1 followed by -1 in LH1. The raw stream
        // provides one bit for HL1 and then runs out before LH1.
        decode_upgrade_pass(
            &[0b1001_1000, 0x00],
            &[0b1000_0000],
            &prev_prog_quant,
            &ComponentCodecQuant::LOSSLESS,
            false,
            &mut coefficients,
            &mut sign,
        )
        .unwrap();

        assert_eq!(coefficients[0], 1);
        assert_eq!(coefficients[1024], -1);
        assert_eq!(coefficients[1], 1);
        assert_eq!(coefficients[1025], 0);
    }

    #[test]
    fn upgrade_pass_rejects_an_srl_width_over_15_bits() {
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_POSITIVE; COEFFICIENTS_PER_COMPONENT];
        sign[0] = SIGN_ZERO;

        let mut prev_prog_quant = ComponentCodecQuant::LOSSLESS;
        prev_prog_quant.hl1 = 16;

        assert_eq!(
            decode_upgrade_pass(
                &[0x80, 0x00],
                &[],
                &prev_prog_quant,
                &ComponentCodecQuant::LOSSLESS,
                false,
                &mut coefficients,
                &mut sign,
            ),
            Err(SrlError::InvalidBitCount(16))
        );
    }

    #[test]
    fn tile_upgrade_keeps_all_components_on_srl_error() {
        // Y decodes and changes a coefficient; Cb's SRL width is invalid, so
        // the tile must keep none of Y's change either.
        let mut tile = TileState::new();
        let mut y_quant = ComponentCodecQuant::LOSSLESS;
        y_quant.hl1 = 4;
        let mut cb_quant = ComponentCodecQuant::LOSSLESS;
        cb_quant.hl1 = 16;
        let prog_quant = [y_quant, cb_quant, y_quant];
        tile.prog_quant = prog_quant;
        tile.pass = 1;
        tile.quality = 50;
        tile.sign[0][0] = SIGN_ZERO;
        tile.sign[1][0] = SIGN_ZERO;

        let coefficients = tile.coefficients;
        let sign = tile.sign;

        assert_eq!(
            tile.decode_upgrade(
                [&[0x90, 0x00], &[0x80, 0x00], &[]],
                [&[], &[], &[]],
                [ComponentCodecQuant::LOSSLESS; 3],
                75,
            ),
            Err(SrlError::InvalidBitCount(16))
        );

        assert_eq!(tile.coefficients, coefficients);
        assert_eq!(tile.sign, sign);
        assert_eq!(tile.prog_quant, prog_quant);
        assert_eq!(tile.pass, 1);
        assert_eq!(tile.quality, 50);
    }

    #[test]
    fn tile_state_default_is_zeroed() {
        let tile = TileState::new();
        assert_eq!(tile.pass, 0);
        assert_eq!(tile.quality, 0);
        assert!(!tile.use_reduce_extrapolate);
        assert!(tile.coefficients[0].iter().all(|&v| v == 0));
        assert!(tile.sign[0].iter().all(|&v| v == 0));
    }

    #[test]
    fn surface_tiles_dimensions() {
        let surface = SurfaceTiles::new(1920, 1080, true).unwrap();
        assert_eq!(surface.tiles_wide, 30);
        assert_eq!(surface.tiles_high, 17);
        assert!(surface.use_reduce_extrapolate);
    }

    #[test]
    fn surface_tiles_exact_multiple() {
        // 1280 / 64 = 20, 768 / 64 = 12 (exact, no rounding)
        let surface = SurfaceTiles::new(1280, 768, false).unwrap();
        assert_eq!(surface.tiles_wide, 20);
        assert_eq!(surface.tiles_high, 12);
    }

    #[test]
    fn surface_tiles_lazy_allocation() {
        let mut surface = SurfaceTiles::new(128, 128, false).unwrap();
        // No tiles allocated yet
        assert!(surface.get(0, 0).is_none());

        // Access creates tile
        let tile = surface.get_or_create(0, 0).unwrap();
        assert_eq!(tile.pass, 0);
        assert!(!tile.use_reduce_extrapolate);

        // Now it exists
        assert!(surface.get(0, 0).is_some());

        // Out of bounds returns None
        assert!(surface.get_or_create(2, 2).is_none());
    }

    #[test]
    fn surface_tiles_reset() {
        let mut surface = SurfaceTiles::new(128, 128, false).unwrap();
        surface.get_or_create(0, 0);
        assert!(surface.get(0, 0).is_some());

        surface.reset();
        assert!(surface.get(0, 0).is_none());
    }

    #[test]
    fn decoder_new_is_empty() {
        let decoder = ProgressiveDecoder::new();
        assert!(decoder.surfaces.is_empty());
    }

    #[test]
    fn decoder_delete_nonexistent_context() {
        let mut decoder = ProgressiveDecoder::new();
        // Should not panic on non-existent context
        decoder.delete_context(1, 42);
    }

    #[test]
    fn decoder_reset_clears_tile_state_but_preserves_sub_band_references() {
        let mut decoder = ProgressiveDecoder::new();

        let result = decoder.decode_bitmap(1, 1, 64, 64, &simple_tile_stream(0, [64, -16, 24], true));
        assert!(result.is_ok());
        assert_eq!(decoder.surfaces.len(), 1);
        assert_eq!(decoder.references.len(), 1);
        let reference = *decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder.reset();
        assert!(decoder.surfaces.is_empty());
        assert_eq!(decoder.references.get(&(1, 0, 0)), Some(&reference));

        assert!(
            decoder
                .decode_bitmap(
                    1,
                    2,
                    64,
                    64,
                    &simple_tile_stream(TILE_FLAG_DIFFERENCE, [7, -3, 5], true),
                )
                .is_ok(),
            "a new codec context should use the retained surface reference"
        );
    }

    #[test]
    fn decoder_tile_state_is_scoped_by_surface() {
        let mut decoder = ProgressiveDecoder::new();

        let stream = minimal_progressive_stream(true);
        assert!(decoder.decode_bitmap(1, 0, 640, 480, &stream).is_ok());
        assert!(decoder.decode_bitmap(1, 1, 640, 480, &stream).is_ok());
        assert!(decoder.decode_bitmap(2, 0, 800, 600, &stream).is_ok());
        assert_eq!(decoder.surfaces.len(), 2);

        decoder.delete_context(1, 0);
        assert_eq!(decoder.surfaces.len(), 2);

        decoder.delete_surface(1);
        assert_eq!(decoder.surfaces.len(), 1);
        assert!(decoder.surfaces.contains_key(&2));
    }

    #[test]
    fn decoder_context_fallback_is_scoped_by_surface() {
        let mut decoder = ProgressiveDecoder::new();
        let stream_with_context = minimal_progressive_stream(true);
        let stream_without_context = minimal_progressive_stream(false);

        assert!(decoder.decode_bitmap(1, 0, 640, 480, &stream_with_context).is_ok());
        assert!(matches!(
            decoder.decode_bitmap(2, 0, 640, 480, &stream_without_context),
            Err(ProgressiveDecodeError::MissingBlock("CONTEXT"))
        ));

        assert!(decoder.decode_bitmap(2, 0, 640, 480, &stream_with_context).is_ok());
        assert!(decoder.decode_bitmap(2, 0, 640, 480, &stream_without_context).is_ok());
    }

    fn rect(x: u16, y: u16, width: u16, height: u16) -> ironrdp_pdu::codecs::rfx::RfxRectangle {
        ironrdp_pdu::codecs::rfx::RfxRectangle { x, y, width, height }
    }

    #[test]
    fn decoder_bounds_region_clipping_work() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        fn stream_with_rects(rects: Vec<RfxRectangle>) -> Vec<u8> {
            encode_progressive_stream(&[
                ProgressiveBlock::Sync(ProgressiveSyncPdu),
                ProgressiveBlock::Context(ProgressiveContextPdu {
                    context_id: 0,
                    tile_size: 0x0040,
                    flags: 0,
                }),
                ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                    frame_index: 0,
                    region_count: 1,
                }),
                ProgressiveBlock::Region(ProgressiveRegion {
                    tile_size: 0x40,
                    rects,
                    quant_vals: vec![],
                    quant_prog_vals: vec![],
                    flags: 0,
                    tiles: vec![],
                }),
                ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
            ])
            .unwrap()
        }

        // Each disjoint rectangle grows the normalized Region by one entry.
        // 1,500 such inserts exceed the aggregate scan budget long before the
        // wire-format u16 rectangle count could drive quadratic work unchecked.
        const RECT_COUNT: u16 = 1_500;
        let fragmented = (0..RECT_COUNT).map(|x| rect(x.saturating_mul(3), 0, 2, 2)).collect();
        let mut decoder = ProgressiveDecoder::new();
        let error = match decoder.decode_bitmap(1, 1, 8192, 64, &stream_with_rects(fragmented)) {
            Err(error) => error,
            Ok(_) => panic!("fragmented clipping region must exhaust the work budget"),
        };
        assert!(error.to_string().contains("clipping work limit exceeded"));

        // The limit tracks actual normalized-region work rather than rejecting
        // the same numRects when all rectangles collapse to one simple region.
        let collapsed = vec![rect(0, 0, 2, 2); usize::from(RECT_COUNT)];
        assert!(
            ProgressiveDecoder::new()
                .decode_bitmap(1, 1, 4096, 64, &stream_with_rects(collapsed))
                .is_ok()
        );

        // Intersecting a moderately fragmented region with an attacker-sized
        // accumulated tile set is charged to the same per-payload budget.
        let rects = (0..100u16).map(|x| rect(x.saturating_mul(3), 0, 2, 2)).collect();
        let frame_tiles = (0..11_000u16).map(|index| (index % 128, index / 128)).collect();
        let mut decoder = ProgressiveDecoder::new();
        decoder.begin_frame();
        decoder.frame_tiles.insert(1, frame_tiles);
        let error = match decoder.decode_bitmap(1, 1, 8192, 8192, &stream_with_rects(rects)) {
            Err(error) => error,
            Ok(_) => panic!("tile intersections must share the clipping work budget"),
        };
        assert!(error.to_string().contains("clipping work limit exceeded"));
    }

    #[test]
    fn decoder_ignores_regions_outside_frame() {
        use ironrdp_pdu::codecs::rfx::progressive::{
            ComponentCodecQuant, ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu,
            ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile, TileSimple,
            encode_progressive_stream,
        };

        fn invalid_region() -> ProgressiveRegion<'static> {
            ProgressiveRegion {
                tile_size: 0x40,
                rects: vec![rect(0, 0, 64, 64)],
                quant_vals: vec![ComponentCodecQuant::LOSSLESS],
                quant_prog_vals: vec![],
                flags: 0,
                tiles: vec![ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 1,
                    y_idx: 0,
                    flags: 0,
                    y_data: &[],
                    cb_data: &[],
                    cr_data: &[],
                    tail_data: &[],
                })],
            }
        }

        let context = ProgressiveBlock::Context(ProgressiveContextPdu {
            context_id: 0,
            tile_size: 0x0040,
            flags: 0,
        });
        let empty_frame_begin = ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
            frame_index: 0,
            region_count: 0,
        });

        let outside = encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            context.clone(),
            ProgressiveBlock::Region(invalid_region()),
            empty_frame_begin,
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
            ProgressiveBlock::Region(invalid_region()),
        ])
        .unwrap();

        let mut decoder = ProgressiveDecoder::new();
        let tiles = decoder.decode_bitmap(1, 10, 64, 64, &outside).unwrap();
        assert!(tiles.is_empty(), "out-of-frame regions must not produce tiles");

        // The same deliberately out-of-bounds REGION must still be decoded,
        // and fail, when it appears inside the frame.
        let inside = encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            context,
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(invalid_region()),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .unwrap();
        assert!(matches!(
            decoder.decode_bitmap(1, 11, 64, 64, &inside),
            Err(ProgressiveDecodeError::TileOutOfBounds { .. })
        ));
    }

    #[test]
    fn full_quality_tiles_bypass_the_progressive_quant_table() {
        let lossless = progressive_quant_for(0xFF, &[]).expect("0xFF selects full quality");
        assert_eq!(lossless.y_quant, ComponentCodecQuant::LOSSLESS);
        assert_eq!(lossless.cb_quant, ComponentCodecQuant::LOSSLESS);
        assert_eq!(lossless.cr_quant, ComponentCodecQuant::LOSSLESS);

        // Every other value still indexes the table the REGION carried.
        assert!(matches!(
            progressive_quant_for(0, &[]),
            Err(ProgressiveDecodeError::InvalidQuantIndex { index: 0, table_len: 0 })
        ));
    }

    #[test]
    fn decoder_error_display() {
        let e = ProgressiveDecodeError::MissingBlock("SYNC");
        assert!(e.to_string().contains("SYNC"));

        let e = ProgressiveDecodeError::TileOutOfBounds { x_idx: 5, y_idx: 10 };
        assert!(e.to_string().contains("5"));
        assert!(e.to_string().contains("10"));

        let e = ProgressiveDecodeError::InvalidQuantIndex { index: 3, table_len: 2 };
        assert!(e.to_string().contains("3"));
    }

    #[test]
    fn dequantize_component_ccq_shifts_correctly() {
        let mut coefficients = vec![0i16; 4096];
        coefficients[0] = 10; // HL1 band (index 0)
        coefficients[4032] = 5; // LL3 band (index 9, standard layout)

        let quant = ComponentCodecQuant {
            ll3: 7,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        dequantize_component_ccq(&mut coefficients, &quant, false);

        // HL1: scale 2^(8 - 6) = 4 -> 10 * 4 = 40
        assert_eq!(coefficients[0], 40);
        // LL3: scale 2^(7 - 6) = 2 -> 5 * 2 = 10
        assert_eq!(coefficients[4032], 10);
    }

    // --- B10: Server encode pipeline tests ---

    #[test]
    fn rgba_to_ycbcr_pure_white() {
        let pixels = vec![255u8; 64 * 64 * 4];
        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Pure white: R=G=B=255
        // Y = (19595*255 + 38470*255 + 7471*255 + 32768) >> 16 - 128
        //   = (65536*255 + 32768) >> 16 - 128 = 255 - 128 = 127
        // Cb and Cr should be ~0 (achromatic)
        assert!((y[0] - 127).abs() <= 1, "Y for white: got {}", y[0]);
        assert!(cb[0].abs() <= 1, "Cb for white: got {}", cb[0]);
        assert!(cr[0].abs() <= 1, "Cr for white: got {}", cr[0]);
    }

    #[test]
    fn rgba_to_ycbcr_pure_black() {
        let pixels = vec![0u8; 64 * 64 * 4];
        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Pure black: Y = -128, Cb = 0, Cr = 0
        assert_eq!(y[0], -128);
        assert_eq!(cb[0], 0);
        assert_eq!(cr[0], 0);
    }

    #[test]
    fn base_quantization_handles_all_wire_factors() {
        for factor in 0..=15 {
            let input = if factor < 6 { 1 } else { 1i16 << u32::from(factor - 6) };
            let quant = ComponentCodecQuant {
                ll3: factor,
                hl3: factor,
                lh3: factor,
                hh3: factor,
                hl2: factor,
                lh2: factor,
                hh2: factor,
                hl1: factor,
                lh1: factor,
                hh1: factor,
            };
            let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
            coefficients[0] = input;

            quantize_component_ccq(&mut coefficients, &quant, false);
            dequantize_component_ccq(&mut coefficients, &quant, false);

            assert_eq!(coefficients[0], input, "factor {factor}");
        }
    }

    #[test]
    fn base_dequantization_rounds_fractional_scales() {
        let quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        coefficients[0] = 7;
        coefficients[1] = -7;

        dequantize_component_ccq(&mut coefficients, &quant, false);

        assert_eq!(coefficients[0], 4);
        assert_eq!(coefficients[1], -3);
    }

    #[test]
    fn progressive_state_retains_base_quantized_coefficients() {
        let base_quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let prog_quant = ComponentCodecQuant {
            ll3: 1,
            hl3: 1,
            lh3: 1,
            hh3: 1,
            hl2: 1,
            lh2: 1,
            hh2: 1,
            hl1: 1,
            lh1: 1,
            hh1: 1,
        };
        let mut progressive_coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        progressive_coefficients[0] = 7;
        progressive_coefficients[1] = -7;
        let mut encoded = [0u8; 8192];
        let encoded_len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &progressive_coefficients, &mut encoded)
            .expect("RLGR encoding should succeed");
        let mut tile = TileState::new();

        tile.decode_first(
            [&encoded[..encoded_len]; 3],
            [&base_quant; 3],
            [prog_quant; 3],
            [0; 3],
            0,
            false,
        )
        .expect("first-pass decoding should succeed");

        // MS-RDPEGFX 3.3.8.2.1.1 requires DecDwtQ to be reconstructed with
        // only the progressive factor while upgrade data is accumulated.
        assert_eq!(tile.coefficients[0][0], 14);
        assert_eq!(tile.coefficients[0][1], -14);

        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_ZERO; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &encoded[..encoded_len],
            &base_quant,
            &prog_quant,
            false,
            &mut coefficients,
            &mut sign,
        )
        .expect("standalone first-pass decoding should succeed");

        // The standalone path applies the base scale after progressive
        // dequantization, so the factor-5 and BitPos-1 scales cancel exactly.
        assert_eq!(coefficients[0], 7);
        assert_eq!(coefficients[1], -7);
    }

    #[test]
    #[expect(clippy::similar_names, reason = "Cb and Cr are standard YCbCr component names")]
    fn progressive_fractional_base_quantization_reconstructs_rgb() {
        let base_quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let prog_quant = ComponentCodecQuant {
            ll3: 1,
            hl3: 1,
            lh3: 1,
            hh3: 1,
            hl2: 1,
            lh2: 1,
            hh2: 1,
            hl1: 1,
            lh1: 1,
            hh1: 1,
        };
        let expected = [64, 128, 192];
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[..3].copy_from_slice(&expected);
            pixel[3] = 0xFF;
        }

        let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        let mut y_data = [0u8; 8192];
        let mut cb_data = [0u8; 8192];
        let mut cr_data = [0u8; 8192];
        let y_len = encode_first_pass(&mut y, &mut y_data, &base_quant, &prog_quant, false)
            .expect("Y first-pass encoding should succeed");
        let cb_len = encode_first_pass(&mut cb, &mut cb_data, &base_quant, &prog_quant, false)
            .expect("Cb first-pass encoding should succeed");
        let cr_len = encode_first_pass(&mut cr, &mut cr_data, &base_quant, &prog_quant, false)
            .expect("Cr first-pass encoding should succeed");

        let mut tile = TileState::new();
        tile.decode_first(
            [&y_data[..y_len], &cb_data[..cb_len], &cr_data[..cr_len]],
            [&base_quant; 3],
            [prog_quant; 3],
            [0; 3],
            0,
            false,
        )
        .expect("first-pass decoding should succeed");

        let mut actual = vec![0u8; 64 * 64 * 4];
        tile.reconstruct_to_rgba(&mut actual);

        for actual in actual.chunks_exact(4) {
            for channel in 0..3 {
                let difference = i16::from(expected[channel]) - i16::from(actual[channel]);
                assert!(difference.abs() <= 2, "expected {expected:?}, got {:?}", &actual[..3]);
            }
            assert_eq!(actual[3], 0xFF);
        }
    }

    #[test]
    fn ycbcr_to_rgb_handles_full_i16_range() {
        // These products overflow i32: `cr * 91881` for |cr| > 23372,
        // `cb * 116130` for |cb| > 18492, and the `cb`/`cr` sum.
        let cases: [(i16, i16, i16, [u8; 3]); 10] = [
            (0, 0, 0, [128, 128, 128]),
            (0, 0, i16::MAX, [255, 0, 128]),
            (0, i16::MAX, 0, [128, 0, 255]),
            (0, i16::MAX, i16::MAX, [255, 0, 255]),
            (0, 0, i16::MIN, [0, 255, 128]),
            (0, i16::MIN, 0, [128, 255, 0]),
            (i16::MIN, i16::MIN, i16::MIN, [0, 255, 0]),
            (i16::MAX, i16::MAX, i16::MAX, [255, 0, 255]),
            (-20000, -20000, -20000, [0, 255, 0]),
            (20000, 20000, 20000, [255, 0, 255]),
        ];
        for (y, cb, cr, expected) in cases {
            assert_eq!(ycbcr_to_rgb(y, cb, cr), expected, "y={y} cb={cb} cr={cr}");
        }
    }

    #[test]
    fn progressive_q6_reconstructs_rgb_color_vectors() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };

        for expected in [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [64, 128, 192],
        ] {
            let mut pixels = vec![0u8; 64 * 64 * 4];
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[..3].copy_from_slice(&expected);
                pixel[3] = 0xFF;
            }

            let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
            let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
            let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
            rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

            let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
            crate::dwt::encode(&mut y, &mut temp);
            crate::dwt::encode(&mut cb, &mut temp);
            crate::dwt::encode(&mut cr, &mut temp);

            quantize_component_ccq(&mut y, &base_quant, false);
            quantize_component_ccq(&mut cb, &base_quant, false);
            quantize_component_ccq(&mut cr, &base_quant, false);
            dequantize_component_ccq(&mut y, &base_quant, false);
            dequantize_component_ccq(&mut cb, &base_quant, false);
            dequantize_component_ccq(&mut cr, &base_quant, false);

            let mut tile = TileState::new();
            tile.coefficients = [y, cb, cr];

            let mut actual = vec![0u8; 64 * 64 * 4];
            tile.reconstruct_to_rgba(&mut actual);

            for actual in actual.chunks_exact(4) {
                for channel in 0..3 {
                    let difference = i16::from(expected[channel]) - i16::from(actual[channel]);
                    assert!(difference.abs() <= 2, "expected {:?}, got {:?}", expected, &actual[..3]);
                }
                assert_eq!(actual[3], 0xFF);
            }
        }
    }

    #[test]
    fn quantize_ccq_scales_coefficients() {
        let mut coefficients = [0i16; 4096];
        coefficients[0] = 40; // HL1 band
        coefficients[4032] = 10; // LL3 band

        let quant = ComponentCodecQuant {
            ll3: 7,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        quantize_component_ccq(&mut coefficients, &quant, false);

        // HL1: 40 / 2^(8 - 6) = 40 / 4 = 10
        assert_eq!(coefficients[0], 10);
        // LL3: 10 / 2^(7 - 6) = 10 / 2 = 5
        assert_eq!(coefficients[4032], 5);
    }

    #[test]
    fn quantize_ccq_preserves_negative_sign() {
        let mut coefficients = [0i16; 4096];
        coefficients[0] = -40; // HL1 band, negative

        let quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        quantize_component_ccq(&mut coefficients, &quant, false);

        // -40 / 2^(8 - 6) = -40 / 4 = -10
        assert_eq!(coefficients[0], -10);
    }

    #[test]
    fn raw_bit_writer_single_byte() {
        let mut w = RawBitWriter::new();
        w.write_bits(0xA5, 8);
        assert_eq!(w.finish(), vec![0xA5]);
    }

    #[test]
    fn raw_bit_writer_partial_byte_padded() {
        let mut w = RawBitWriter::new();
        w.write_bits(0b101, 3);
        // 3 bits: 101, padded to 10100000 = 0xA0
        assert_eq!(w.finish(), vec![0xA0]);
    }

    #[test]
    fn raw_bit_writer_multi_byte() {
        let mut w = RawBitWriter::new();
        w.write_bits(0xFF, 8);
        w.write_bits(0b1010, 4);
        // First byte: 0xFF, second partial: 1010_0000 = 0xA0
        assert_eq!(w.finish(), vec![0xFF, 0xA0]);
    }

    #[test]
    fn encode_first_pass_produces_output() {
        // Flat tile: all same value, should compress well
        let mut coefficients = [100i16; 4096];
        let mut output = vec![0u8; 8192];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let result = encode_first_pass(&mut coefficients, &mut output, &base_quant, &prog_quant, false);

        assert!(result.is_ok(), "RLGR encode failed: {:?}", result.err());
        let bytes_written = result.unwrap();
        assert!(bytes_written > 0, "expected non-zero encoded output");
        assert!(bytes_written < 8192, "flat tile should compress");
    }

    #[test]
    fn encode_first_pass_reduce_extrapolate() {
        let mut coefficients = [50i16; 4096];
        let mut output = vec![0u8; 8192];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let result = encode_first_pass(
            &mut coefficients,
            &mut output,
            &base_quant,
            &prog_quant,
            true, // reduce-extrapolate mode
        );

        assert!(result.is_ok(), "RLGR encode failed: {:?}", result.err());
        assert!(result.unwrap() > 0);
    }

    #[test]
    fn encode_upgrade_pass_empty_when_no_refinement() {
        let coefficients = [0i16; 4096];
        let prev_coefficients = [0i16; 4096];
        let sign = [SIGN_ZERO; 4096];

        // Same prog_quant for prev and curr -> num_bits = 0, no refinement
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let (srl_data, raw_data) = encode_upgrade_pass(
            &coefficients,
            &prev_coefficients,
            &prog_quant,
            &prog_quant,
            &sign,
            false,
        )
        .unwrap();

        assert!(srl_data.is_empty(), "no refinement bits, SRL should be empty");
        assert!(raw_data.is_empty(), "no refinement bits, raw should be empty");
    }

    // --- B12: Integration / round-trip tests ---

    #[test]
    fn first_pass_encode_decode_round_trip_lossless() {
        // With LOSSLESS quants (all 1s), quantization is a no-op (shift by 0).
        // The only error source is DWT integer truncation (LeGall 5/3).
        //
        // decode_first_pass returns frequency-domain coefficients (post-dequant),
        // so we apply inverse DWT to get back to spatial domain for comparison.
        let original = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut encode_buf = original;
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut encode_buf, &mut output, &base_quant, &prog_quant, false).unwrap();

        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            false,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT to get back to spatial domain
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt::decode(&mut decoded, &mut temp);

        let max_err = original
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(max_err <= 4, "flat data round-trip max error {max_err} exceeds 4");
    }

    #[test]
    fn first_pass_encode_decode_round_trip_reduce_extrapolate() {
        let original = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut encode_buf = original;
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut encode_buf, &mut output, &base_quant, &prog_quant, true).unwrap();

        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            true,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT (reduce-extrapolate variant)
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt_extrapolate::decode(&mut decoded, &mut temp);

        let max_err = original
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(
            max_err <= 6,
            "reduce-extrapolate round-trip max error {max_err} exceeds 6"
        );
    }

    #[test]
    fn first_pass_encode_decode_with_quantization() {
        // Test encode/decode with realistic quantization (non-lossless).
        // Quantization introduces controlled error, so we just verify
        // the pipeline completes and the decoded output is in a sensible range.
        let mut coefficients = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 7,
            lh2: 7,
            hh2: 7,
            hl1: 8,
            lh1: 8,
            hh1: 8,
        };
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut coefficients, &mut output, &base_quant, &prog_quant, false).unwrap();
        assert!(bytes > 0, "should produce encoded output");

        // Quantized data should compress better than lossless
        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            false,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt::decode(&mut decoded, &mut temp);

        // With quantization, values should be approximately the original (42)
        // but with significant quantization noise. Just check within +-200.
        let mean_err: f64 = decoded
            .iter()
            .map(|v| f64::from((i32::from(*v) - 42).unsigned_abs()))
            .sum::<f64>()
            / 4096.0;

        assert!(
            mean_err < 200.0,
            "mean error {mean_err} too large for quantized flat tile"
        );
    }

    #[test]
    #[expect(clippy::similar_names, reason = "y/cb/cr are standard YCbCr component names")]
    fn rgba_ycbcr_reconstruct_round_trip() {
        // RGB -> YCbCr -> RGB. ITU-R BT.601 fixed-point round-trip carries a
        // few units of integer-rounding error per channel. We assert a bounded
        // per-channel max and verify Y/Cb/Cr stay in [-128, 127] in between.
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for i in 0..64 * 64 {
            // Smooth gradient
            let row = i / 64;
            let col = i % 64;
            pixels[i * 4] = (row * 4) as u8; // R
            pixels[i * 4 + 1] = (col * 4) as u8; // G
            pixels[i * 4 + 2] = 128; // B
            pixels[i * 4 + 3] = 255; // A
        }

        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Verify Y is in expected range [-128..127] and Cb/Cr in [-128..127]
        for i in 0..4096 {
            assert!(y[i] >= -128 && y[i] <= 127, "Y[{i}] = {} out of range", y[i]);
            assert!(cb[i] >= -128 && cb[i] <= 127, "Cb[{i}] = {} out of range", cb[i]);
            assert!(cr[i] >= -128 && cr[i] <= 127, "Cr[{i}] = {} out of range", cr[i]);
        }

        // Inverse YCbCr -> RGB using the same BT.601 matrix as
        // TileState::reconstruct_to_rgba (the decode-side counterpart).
        let mut max_err = 0i32;
        for i in 0..64 * 64 {
            let y_val = i32::from(y[i]) + 128;
            let cb_val = i32::from(cb[i]);
            let cr_val = i32::from(cr[i]);

            let r_rec = (y_val + ((cr_val * 91881 + 32768) >> 16)).clamp(0, 255);
            let g_rec = (y_val - ((cb_val * 22554 + cr_val * 46802 + 32768) >> 16)).clamp(0, 255);
            let b_rec = (y_val + ((cb_val * 116130 + 32768) >> 16)).clamp(0, 255);

            let off = i * 4;
            let r_orig = i32::from(pixels[off]);
            let g_orig = i32::from(pixels[off + 1]);
            let b_orig = i32::from(pixels[off + 2]);

            max_err = max_err.max((r_rec - r_orig).abs());
            max_err = max_err.max((g_rec - g_orig).abs());
            max_err = max_err.max((b_rec - b_orig).abs());
        }
        assert!(
            max_err <= 2,
            "RGB -> YCbCr -> RGB max per-channel error {max_err} exceeds 2"
        );
    }

    #[test]
    fn upgrade_pass_encode_decode_round_trip() {
        // Two-pass refinement round-trip on the upgrade-pass wire format. Uses
        // synthetic post-DWT post-quant coefficients to isolate the upgrade-pass
        // mechanism from forward/inverse DWT and RLGR1 framing.
        //
        // The contract under test: encode_upgrade_pass(refined, prev, ...)
        // followed by decode_upgrade_pass applied to prev must not increase the
        // L1 distance to refined. The wire format is monotonic (encoder writes
        // additive magnitude deltas with DAS-determined sign per MS-RDPRFX
        // 3.1.8.1.7.2), so the post-decode distance cannot exceed pre-decode.
        let prev_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 4,
            lh1: 0,
            hh1: 0,
        };
        let curr_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 2,
            lh1: 0,
            hh1: 0,
        };

        // Populate HL1 band (band index 0, offset 0, count 1024) with paired
        // values: prev is coarser (low 4 bits zeroed), refined adds those bits.
        let mut prev_coeffs = vec![0i16; COEFFICIENTS_PER_COMPONENT];
        let mut refined_coeffs = vec![0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = vec![SIGN_ZERO; COEFFICIENTS_PER_COMPONENT];

        for i in 0..1024 {
            let base = ((i as i32) * 5) % 256 - 128;
            let coarse = base & !0x0F;
            let refined = base;
            prev_coeffs[i] = coarse as i16;
            refined_coeffs[i] = refined as i16;
            sign[i] = match prev_coeffs[i].cmp(&0) {
                core::cmp::Ordering::Greater => SIGN_POSITIVE,
                core::cmp::Ordering::Less => SIGN_NEGATIVE,
                core::cmp::Ordering::Equal => SIGN_ZERO,
            };
        }

        let prev_dist: u32 = prev_coeffs
            .iter()
            .zip(refined_coeffs.iter())
            .map(|(p, r)| (i32::from(*p) - i32::from(*r)).unsigned_abs())
            .sum();

        let (srl_data, raw_data) = encode_upgrade_pass(
            &refined_coeffs,
            &prev_coeffs,
            &prev_prog_quant,
            &curr_prog_quant,
            &sign,
            false,
        )
        .unwrap();

        let mut decoded = prev_coeffs.clone();
        let mut decoded_sign = sign.clone();
        decode_upgrade_pass(
            &srl_data,
            &raw_data,
            &prev_prog_quant,
            &curr_prog_quant,
            false,
            &mut decoded,
            &mut decoded_sign,
        )
        .unwrap();

        let post_dist: u32 = decoded
            .iter()
            .zip(refined_coeffs.iter())
            .map(|(d, r)| (i32::from(*d) - i32::from(*r)).unsigned_abs())
            .sum();

        // Upgrade pass must not move further from the refined target.
        assert!(
            post_dist <= prev_dist,
            "upgrade pass must not increase distance to refined: prev_dist={prev_dist} post_dist={post_dist}"
        );
    }

    #[test]
    fn quantize_dequantize_ccq_round_trip() {
        let quant = ComponentCodecQuant {
            ll3: 4,
            hl3: 4,
            lh3: 4,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 7,
        };

        // Start with some known coefficient values
        let original = {
            let mut c = [0i16; COEFFICIENTS_PER_COMPONENT];
            for (i, v) in c.iter_mut().enumerate() {
                *v = ((i * 7 % 256) as i16) - 128;
            }
            c
        };

        let mut coefficients = original;

        // Quantize then dequantize
        quantize_component_ccq(&mut coefficients, &quant, false);
        dequantize_component_ccq(&mut coefficients, &quant, false);

        // Quantization is lossy, but the round-trip should be in the right ballpark.
        // Error bound per coefficient: at most 2^(quant_val-1) per quantization step
        // With quant values 4-7, max error per step is 2^6 = 64
        let max_err = original
            .iter()
            .zip(coefficients.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(
            max_err <= 64,
            "quantize/dequantize round-trip max error {max_err} exceeds 64"
        );
    }

    fn encode_full_quality_component(value: i16) -> Vec<u8> {
        let mut coefficients = [value; COEFFICIENTS_PER_COMPONENT];
        let mut encoded = vec![0; 8192];
        let encoded_len = encode_first_pass(
            &mut coefficients,
            &mut encoded,
            &ComponentCodecQuant::LOSSLESS,
            &ComponentCodecQuant::LOSSLESS,
            false,
        )
        .expect("full-quality component encoding should succeed");
        encoded.truncate(encoded_len);
        encoded
    }

    fn progressive_tile_stream(
        include_context: bool,
        quant_vals: Vec<ComponentCodecQuant>,
        quant_prog_vals: Vec<ProgressiveCodecQuant>,
        tile: ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        let mut blocks = vec![ProgressiveBlock::Sync(ProgressiveSyncPdu)];
        if include_context {
            blocks.push(ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }));
        }

        blocks.extend([
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(ProgressiveRegion {
                tile_size: 0x40,
                rects: vec![RfxRectangle {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                }],
                quant_vals,
                quant_prog_vals,
                flags: 0,
                tiles: vec![tile],
            }),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ]);

        encode_progressive_stream(&blocks).expect("synthetic progressive stream should encode")
    }

    fn simple_tile_stream(flags: u8, components: [i16; 3], include_context: bool) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileSimple};

        let component_data = components.map(encode_full_quality_component);
        progressive_tile_stream(
            include_context,
            vec![ComponentCodecQuant::LOSSLESS],
            vec![],
            ProgressiveTile::Simple(TileSimple {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                flags,
                y_data: &component_data[0],
                cb_data: &component_data[1],
                cr_data: &component_data[2],
                tail_data: &[],
            }),
        )
    }

    fn first_tile_stream(
        flags: u8,
        component_data: &[u8],
        base_quant: ComponentCodecQuant,
        progressive_quant: ComponentCodecQuant,
        include_context: bool,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileFirst};

        progressive_tile_stream(
            include_context,
            vec![base_quant],
            vec![ProgressiveCodecQuant {
                quality: 0,
                y_quant: progressive_quant,
                cb_quant: progressive_quant,
                cr_quant: progressive_quant,
            }],
            ProgressiveTile::First(TileFirst {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                flags,
                quality: 0,
                y_data: component_data,
                cb_data: component_data,
                cr_data: component_data,
                tail_data: &[],
            }),
        )
    }

    fn upgrade_tile_stream(
        raw_data: &[u8],
        base_quant: ComponentCodecQuant,
        first_progressive_quant: ComponentCodecQuant,
        upgrade_progressive_quant: ComponentCodecQuant,
        include_context: bool,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileUpgrade};

        progressive_tile_stream(
            include_context,
            vec![base_quant],
            vec![
                ProgressiveCodecQuant {
                    quality: 0,
                    y_quant: first_progressive_quant,
                    cb_quant: first_progressive_quant,
                    cr_quant: first_progressive_quant,
                },
                ProgressiveCodecQuant {
                    quality: 1,
                    y_quant: upgrade_progressive_quant,
                    cb_quant: upgrade_progressive_quant,
                    cr_quant: upgrade_progressive_quant,
                },
            ],
            ProgressiveTile::Upgrade(TileUpgrade {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                quality: 1,
                y_srl_data: &[],
                y_raw_data: raw_data,
                cb_srl_data: &[],
                cb_raw_data: raw_data,
                cr_srl_data: &[],
                cr_raw_data: raw_data,
            }),
        )
    }

    fn decode_full_quality_components(components: [i16; 3]) -> DecDwtQ {
        let component_data = components.map(encode_full_quality_component);
        let mut state = TileState::new();
        state
            .decode_first(
                [&component_data[0], &component_data[1], &component_data[2]],
                [&ComponentCodecQuant::LOSSLESS; 3],
                [ComponentCodecQuant::LOSSLESS; 3],
                [0; 3],
                0xFF,
                false,
            )
            .expect("full-quality components should decode");
        state.coefficients
    }

    #[test]
    fn difference_tile_adds_to_its_retained_surface_reference() {
        let original_components = [64, -16, 24];
        let other_surface_components = [-48, 8, 40];
        let difference_components = [7, -3, 5];
        let mut decoder = ProgressiveDecoder::new();

        let first_pixels = decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode")
            .pop()
            .expect("original tile should produce an update")
            .pixels;
        let reference = decoder
            .surfaces
            .get(&1)
            .and_then(|surface| surface.get(0, 0))
            .expect("original tile state should be retained")
            .coefficients;

        decoder
            .decode_bitmap(2, 8, 64, 64, &simple_tile_stream(0, other_surface_components, true))
            .expect("other surface tile should decode");
        let other_reference = decoder
            .surfaces
            .get(&2)
            .and_then(|surface| surface.get(0, 0))
            .expect("other surface tile state should be retained")
            .coefficients;

        let expected_delta = decode_full_quality_components(difference_components);

        let difference_pixels = decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode")
            .pop()
            .expect("difference tile should produce an update")
            .pixels;
        assert_ne!(first_pixels, difference_pixels);

        let updated_tile = decoder
            .surfaces
            .get(&1)
            .and_then(|surface| surface.get(0, 0))
            .expect("difference tile state should be retained");
        assert!(updated_tile.is_difference);
        for ((updated_component, reference_component), delta_component) in updated_tile
            .coefficients
            .iter()
            .zip(reference.iter())
            .zip(expected_delta.iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }

        assert_eq!(
            decoder
                .surfaces
                .get(&2)
                .and_then(|surface| surface.get(0, 0))
                .expect("other surface tile state should remain retained")
                .coefficients,
            other_reference
        );
    }

    #[test]
    fn first_difference_tile_adds_to_its_retained_surface_reference() {
        let progressive_quant = ComponentCodecQuant::LOSSLESS;
        let original_data = encode_full_quality_component(64);
        let difference_data = encode_full_quality_component(7);
        let summed_data = encode_full_quality_component(71);
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    0,
                    &original_data,
                    ComponentCodecQuant::LOSSLESS,
                    progressive_quant,
                    true,
                ),
            )
            .expect("original first-pass tile should decode");
        let accumulated = decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    TILE_FLAG_DIFFERENCE,
                    &difference_data,
                    ComponentCodecQuant::LOSSLESS,
                    progressive_quant,
                    false,
                ),
            )
            .expect("difference first-pass tile should decode");

        let mut summed_decoder = ProgressiveDecoder::new();
        let summed = summed_decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(0, &summed_data, ComponentCodecQuant::LOSSLESS, progressive_quant, true),
            )
            .expect("summed first-pass tile should decode");

        assert_eq!(accumulated[0].pixels, summed[0].pixels);
        assert_eq!(
            decoder.references.get(&(1, 0, 0)),
            summed_decoder.references.get(&(1, 0, 0))
        );
        assert!(
            decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("difference tile state should be retained")
                .is_difference
        );
    }

    #[test]
    fn original_tile_replaces_a_retained_surface_reference() {
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];
        let replacement_components = [-48, 8, 40];
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode");
        let replacement = decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, replacement_components, false))
            .expect("replacement tile should decode");

        let mut standalone_decoder = ProgressiveDecoder::new();
        let standalone = standalone_decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, replacement_components, true))
            .expect("standalone replacement tile should decode");

        assert_eq!(replacement[0].pixels, standalone[0].pixels);
        assert_eq!(
            decoder.references.get(&(1, 0, 0)),
            standalone_decoder.references.get(&(1, 0, 0))
        );
        assert!(
            !decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("replacement tile state should be retained")
                .is_difference
        );
    }

    #[test]
    fn difference_tile_uses_the_reference_updated_by_an_upgrade() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };
        let mut progressive_quant = ComponentCodecQuant::LOSSLESS;
        progressive_quant.ll3 = 1;

        let mut original_coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        original_coefficients[4032] = 25;
        let mut difference_coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        difference_coefficients[4032] = 5;
        let original_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &original_coefficients, &mut encoded)
                .expect("original RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let difference_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &difference_coefficients, &mut encoded)
                .expect("difference RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(0, &original_data, base_quant, progressive_quant, true),
            )
            .expect("original first-pass tile should decode");
        let initial_reference = *decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile should retain a reference");
        let raw_data = [0xFF; 8];
        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &upgrade_tile_stream(
                    &raw_data,
                    base_quant,
                    progressive_quant,
                    ComponentCodecQuant::LOSSLESS,
                    false,
                ),
            )
            .expect("upgrade tile should decode");
        let upgraded_reference = *decoder
            .references
            .get(&(1, 0, 0))
            .expect("upgrade should update the retained reference");
        assert_ne!(upgraded_reference[0][4032], initial_reference[0][4032]);

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    TILE_FLAG_DIFFERENCE,
                    &difference_data,
                    base_quant,
                    progressive_quant,
                    false,
                ),
            )
            .expect("difference first-pass tile should decode");
        let updated_reference = decoder
            .references
            .get(&(1, 0, 0))
            .expect("difference tile should update the retained reference");

        let mut delta = TileState::new();
        delta
            .decode_first(
                [&difference_data; 3],
                [&base_quant; 3],
                [progressive_quant; 3],
                [0; 3],
                0,
                false,
            )
            .expect("difference tile payload should decode independently");

        for ((updated_component, upgraded_component), delta_component) in updated_reference
            .iter()
            .zip(upgraded_reference.iter())
            .zip(delta.coefficients.iter())
        {
            for ((updated, upgraded), delta) in updated_component
                .iter()
                .zip(upgraded_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, upgraded.saturating_add(*delta));
            }
        }
    }

    #[test]
    fn upgrade_under_a_new_codec_context_refines_the_surface_tile() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };
        let mut progressive_quant = ComponentCodecQuant::LOSSLESS;
        progressive_quant.ll3 = 1;

        let mut coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        coefficients[4032] = 25;
        let first_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &coefficients, &mut encoded)
                .expect("first-pass RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let raw_data = [0xFF; 8];
        let refine = |upgrade_codec_context_id: u32| {
            let mut decoder = ProgressiveDecoder::new();
            decoder
                .decode_bitmap(
                    1,
                    7,
                    64,
                    64,
                    &first_tile_stream(0, &first_data, base_quant, progressive_quant, true),
                )
                .expect("first-pass tile should decode");
            let first_reference = *decoder
                .references
                .get(&(1, 0, 0))
                .expect("first-pass tile should retain a reference");

            // Windows opens a new codec context and deletes the old one while the
            // tile is still being refined.
            if upgrade_codec_context_id != 7 {
                decoder.delete_context(1, 7);
            }
            let tiles = decoder
                .decode_bitmap(
                    1,
                    upgrade_codec_context_id,
                    64,
                    64,
                    &upgrade_tile_stream(
                        &raw_data,
                        base_quant,
                        progressive_quant,
                        ComponentCodecQuant::LOSSLESS,
                        false,
                    ),
                )
                .expect("upgrade tile should decode");
            let tile_state = decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("upgraded tile state should be retained");
            (
                first_reference,
                tiles.into_iter().map(|tile| tile.pixels).collect::<Vec<_>>(),
                tile_state.coefficients,
                tile_state.pass,
            )
        };

        let (first_reference, pixels, coefficients, pass) = refine(8);
        assert_eq!(pixels.len(), 1, "the upgrade must repaint the tile");
        assert_eq!(
            pass, 2,
            "the upgrade must refine the tile decoded under the previous codec context"
        );
        assert_ne!(coefficients[0][4032], first_reference[0][4032]);

        let (_, same_context_pixels, same_context_coefficients, _) = refine(7);
        assert_eq!(coefficients, same_context_coefficients);
        assert_eq!(pixels, same_context_pixels);
    }

    #[test]
    fn difference_tile_reference_survives_codec_context_deletion() {
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        let reference = *decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder.delete_context(1, 7);
        assert!(decoder.references.contains_key(&(1, 0, 0)));

        decoder
            .decode_bitmap(
                1,
                8,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, true),
            )
            .expect("difference tile should decode with the surface reference");
        let expected_delta = decode_full_quality_components(difference_components);
        let updated = decoder
            .surfaces
            .get(&1)
            .and_then(|surface| surface.get(0, 0))
            .expect("difference tile state should be retained")
            .coefficients;

        for ((updated_component, reference_component), delta_component) in
            updated.iter().zip(reference.iter()).zip(expected_delta.iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }

        assert_eq!(decoder.references.get(&(1, 0, 0)), Some(&updated));

        decoder.delete_surface(1);
        assert!(!decoder.references.contains_key(&(1, 0, 0)));
        assert!(matches!(
            decoder.decode_bitmap(
                1,
                9,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, true),
            ),
            Err(ProgressiveDecodeError::MissingTileReference { x_idx: 0, y_idx: 0 })
        ));
    }

    #[test]
    fn resizing_a_surface_preserves_sub_band_references() {
        let mut decoder = ProgressiveDecoder::new();
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        let reference = *decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder
            .decode_bitmap(1, 7, 128, 64, &minimal_progressive_stream(true))
            .expect("resized surface should decode");
        assert_eq!(decoder.references.get(&(1, 0, 0)), Some(&reference));

        decoder
            .decode_bitmap(
                1,
                7,
                128,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode after resizing");

        let expected_delta = decode_full_quality_components(difference_components);
        let updated = decoder
            .references
            .get(&(1, 0, 0))
            .expect("difference tile should update the retained reference");
        for ((updated_component, reference_component), delta_component) in
            updated.iter().zip(reference.iter()).zip(expected_delta.iter())
        {
            for ((updated_coefficient, reference_coefficient), delta_coefficient) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(
                    *updated_coefficient,
                    reference_coefficient.saturating_add(*delta_coefficient)
                );
            }
        }
    }

    #[test]
    fn difference_tile_requires_a_retained_reference() {
        let mut decoder = ProgressiveDecoder::new();

        assert!(matches!(
            decoder.decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, [7, -3, 5], true),
            ),
            Err(ProgressiveDecodeError::MissingTileReference { x_idx: 0, y_idx: 0 })
        ));
    }

    #[test]
    fn failed_difference_tile_keeps_retained_state() {
        let original_data = [64, -16, 24].map(encode_full_quality_component);
        let difference_data = [7, -3, 5].map(encode_full_quality_component);
        let mut state = TileState::new();
        let base_quants = [&ComponentCodecQuant::LOSSLESS; 3];
        let prog_quants = [ComponentCodecQuant::LOSSLESS; 3];

        state
            .decode_first(
                [&original_data[0], &original_data[1], &original_data[2]],
                base_quants,
                prog_quants,
                [0; 3],
                0xFF,
                false,
            )
            .expect("original tile should decode");

        let coefficients = state.coefficients;
        let sign = state.sign;
        let prog_quant = state.prog_quant;
        let quant_idx = state.quant_idx;
        let base_quant = state.base_quant;
        let pass = state.pass;
        let is_difference = state.is_difference;
        let quality = state.quality;
        let use_reduce_extrapolate = state.use_reduce_extrapolate;

        assert!(
            state
                .decode_first_with_difference(
                    [&difference_data[0], &difference_data[1], &[]],
                    base_quants,
                    prog_quants,
                    Some(&coefficients),
                    FirstPassOptions {
                        quant_idx: [0; 3],
                        quality: 0xFF,
                        use_reduce_extrapolate: false,
                    },
                )
                .is_err(),
            "invalid difference payload should fail"
        );

        assert_eq!(state.coefficients, coefficients);
        assert_eq!(state.sign, sign);
        assert_eq!(state.prog_quant, prog_quant);
        assert_eq!(state.quant_idx, quant_idx);
        assert_eq!(state.base_quant, base_quant);
        assert_eq!(state.pass, pass);
        assert_eq!(state.is_difference, is_difference);
        assert_eq!(state.quality, quality);
        assert_eq!(state.use_reduce_extrapolate, use_reduce_extrapolate);

        let mut delta = TileState::new();
        delta
            .decode_first(
                [&difference_data[0], &difference_data[1], &difference_data[2]],
                base_quants,
                prog_quants,
                [0; 3],
                0xFF,
                false,
            )
            .expect("valid difference payload should decode");
        state
            .decode_first_with_difference(
                [&difference_data[0], &difference_data[1], &difference_data[2]],
                base_quants,
                prog_quants,
                Some(&coefficients),
                FirstPassOptions {
                    quant_idx: [0; 3],
                    quality: 0xFF,
                    use_reduce_extrapolate: false,
                },
            )
            .expect("difference tile after failed decode should use retained state");

        for ((updated_component, retained_component), delta_component) in state
            .coefficients
            .iter()
            .zip(coefficients.iter())
            .zip(delta.coefficients.iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(retained_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }
    }
}

/// NIM: checks of the changes against IronRDP's code, and a timing.
#[cfg(test)]
mod nim_tests {
    use super::*;

    /// IronRDP's raw bit reader.
    struct RawBitReaderIronrdp<'a> {
        data: &'a [u8],
        byte_idx: usize,
        bit_idx: u8,
    }

    impl<'a> RawBitReaderIronrdp<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, byte_idx: 0, bit_idx: 0 }
        }

        fn read_bits(&mut self, count: u32) -> u32 {
            let mut value = 0u32;
            for _ in 0..count {
                value = (value << 1) | u32::from(self.read_bit());
            }
            value
        }

        fn read_bit(&mut self) -> bool {
            if self.byte_idx >= self.data.len() {
                return false;
            }
            let bit = (self.data[self.byte_idx] >> (7 - self.bit_idx)) & 1 != 0;
            self.bit_idx += 1;
            if self.bit_idx >= 8 {
                self.bit_idx = 0;
                self.byte_idx += 1;
            }
            bit
        }
    }

    /// IronRDP's upgrade pass, with IronRDP's SRL decoder.
    pub(super) fn decode_upgrade_pass_ironrdp(
    srl_data: &[u8],
    raw_data: &[u8],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), SrlError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(sign.len() >= COEFFICIENTS_PER_COMPONENT);

    let bands = get_band_layout(use_reduce_extrapolate);
    let zero_counts: [usize; NUM_BANDS] = core::array::from_fn(|band_idx| band_zero_count(sign, &bands[band_idx]));
    let has_srl_values = bands.iter().enumerate().any(|(band_idx, _)| {
        let num_bits = prev_prog_quant
            .for_band(band_idx)
            .saturating_sub(curr_prog_quant.for_band(band_idx));
        band_idx != NUM_BANDS - 1 && num_bits != 0 && zero_counts[band_idx] != 0
    });
    let mut srl_decoder = has_srl_values.then(|| srl::nim_reference::SrlDecoder::new(srl_data)).transpose()?;
    let mut srl_values = Vec::with_capacity(NUM_BANDS);

    for (band_idx, _) in bands.iter().enumerate() {
        let prev_bit_pos = prev_prog_quant.for_band(band_idx);
        let curr_bit_pos = curr_prog_quant.for_band(band_idx);

        // Number of raw bits per coefficient in this band
        let num_bits = prev_bit_pos.saturating_sub(curr_bit_pos);
        if num_bits == 0 {
            srl_values.push(Vec::new());
            continue;
        }

        if band_idx == NUM_BANDS - 1 {
            // LL3 entries are always decoded from the raw stream.
            srl_values.push(Vec::new());
            continue;
        }

        let zero_count = zero_counts[band_idx];
        let values = match srl_decoder.as_mut() {
            Some(decoder) => decoder.decode(zero_count, num_bits)?,
            None => Vec::new(),
        };
        srl_values.push(values);
    }

    let mut raw_reader = RawBitReaderIronrdp::new(raw_data);
    for (band_idx, band) in bands.iter().enumerate() {
        let prev_bit_pos = prev_prog_quant.for_band(band_idx);
        let curr_bit_pos = curr_prog_quant.for_band(band_idx);
        let num_bits = prev_bit_pos.saturating_sub(curr_bit_pos);
        if num_bits == 0 {
            continue;
        }

        let is_ll3 = band_idx == NUM_BANDS - 1;
        let mut srl_idx = 0;

        for i in 0..band.count() {
            let coeff_idx = band.offset + i;

            if !is_ll3 && sign[coeff_idx] == SIGN_ZERO {
                // Zero-DAS: get value from SRL stream
                let value = srl_values[band_idx][srl_idx];
                srl_idx += 1;

                if value != 0 {
                    // Coefficient transitions from zero to non-zero
                    let shifted = i32::from(value) << i32::from(curr_bit_pos);
                    coefficients[coeff_idx] = clamp_i16(i32::from(coefficients[coeff_idx]) + shifted);
                    sign[coeff_idx] = if value > 0 { SIGN_POSITIVE } else { SIGN_NEGATIVE };
                }
            } else {
                // Non-zero DAS: read raw magnitude bits
                let raw_mag = raw_reader.read_bits(u32::from(num_bits));

                if raw_mag != 0 {
                    // raw_mag fits in i32 (at most 2^15 from bit stream)
                    let mag_i32 = i32::try_from(raw_mag).unwrap_or(i32::MAX);
                    let shifted = mag_i32 << i32::from(curr_bit_pos);
                    if is_ll3 || sign[coeff_idx] == SIGN_POSITIVE {
                        // LL3 is always positive; positive DAS adds
                        coefficients[coeff_idx] = clamp_i16(i32::from(coefficients[coeff_idx]) + shifted);
                    } else {
                        // Negative DAS subtracts
                        coefficients[coeff_idx] = clamp_i16(i32::from(coefficients[coeff_idx]) - shifted);
                    }
                }
            }
        }
    }

    Ok(())
}

    /// IronRDP's sign capture.
    fn capture_sign_ironrdp(coefficients: &[i16], sign: &mut [i8]) {
        for (s, &c) in sign.iter_mut().zip(coefficients.iter()) {
            *s = match c.cmp(&0) {
                core::cmp::Ordering::Greater => SIGN_POSITIVE,
                core::cmp::Ordering::Less => SIGN_NEGATIVE,
                core::cmp::Ordering::Equal => SIGN_ZERO,
            };
        }
    }

    #[test]
    fn sign_capture_matches_ironrdp_for_every_value() {
        let values: Vec<i16> = (i16::MIN..=i16::MAX).collect();
        let mut expected = vec![0i8; values.len()];
        let mut actual = vec![0i8; values.len()];
        capture_sign_ironrdp(&values, &mut expected);
        capture_sign(&values, &mut actual);
        assert_eq!(actual, expected);
    }

    fn next(seed: &mut u32) -> u32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed
    }

    #[test]
    fn i32_colour_conversion_matches_ironrdp() {
        let mut seed = 0xDEAD_BEEF;
        let limit = I32_CONVERSION_LIMIT;
        for round in 0..300 {
            let mut sample = || -> i16 {
                let v = next(&mut seed);
                match round % 3 {
                    // Anywhere within the limit, including its ends.
                    0 => (i32::try_from(v % (2 * u32::from(limit.unsigned_abs()) + 1)).unwrap() - i32::from(limit))
                        .try_into()
                        .unwrap(),
                    1 => [-limit, limit, 0, -1, 255, -256][usize::try_from(v % 6).unwrap()],
                    _ => i16::try_from(v % 700).unwrap() - 350,
                }
            };
            let y: Vec<i16> = (0..4096).map(|_| sample()).collect();
            let cb: Vec<i16> = (0..4096).map(|_| sample()).collect();
            let cr: Vec<i16> = (0..4096).map(|_| sample()).collect();
            assert!(fits_i32_conversion(&y) && fits_i32_conversion(&cb) && fits_i32_conversion(&cr));
            let mut actual = vec![0u8; 4096 * 4];
            ycbcr_to_rgba_i32(&y, &cb, &cr, &mut actual);
            for i in 0..4096 {
                let [r, g, b] = ycbcr_to_rgb(y[i], cb[i], cr[i]);
                assert_eq!(actual[i * 4..i * 4 + 4], [r, g, b, 0xFF], "round {round} pixel {i}");
            }
        }
        assert!(!fits_i32_conversion(&[0, limit + 1]));
        assert!(!fits_i32_conversion(&[-limit - 1]));
        assert!(fits_i32_conversion(&[-limit, limit]));
    }

    /// IronRDP's reconstruction: per-pixel 64-bit colour conversion.
    fn reconstruct_ironrdp(tile: &TileState, pixels: &mut [u8]) {
        let mut buffers = tile.coefficients;
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        for (buffer, quant) in buffers.iter_mut().zip(&tile.base_quant) {
            dequantize_component_ccq(buffer, quant, tile.use_reduce_extrapolate);
            if tile.use_reduce_extrapolate {
                crate::dwt_extrapolate::decode(buffer, &mut temp);
            } else {
                crate::dwt::decode(buffer, &mut temp);
            }
        }
        for i in 0..64 * 64 {
            let [r, g, b] = ycbcr_to_rgb(buffers[0][i], buffers[1][i], buffers[2][i]);
            pixels[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, 0xFF]);
        }
    }

    #[test]
    fn reconstruction_matches_ironrdp_on_both_paths() {
        let mut seed = 0x0BAD_F00D;
        for round in 0..60 {
            let mut tile = TileState::new();
            tile.use_reduce_extrapolate = round % 2 == 0;
            for component in &mut tile.coefficients {
                for c in component.iter_mut() {
                    let v = next(&mut seed);
                    // Small coefficients take the 32-bit path; full-range ones
                    // (every fourth round) the 64-bit one.
                    *c = if round % 4 == 3 { v as i16 } else { i16::try_from(v % 64).unwrap() - 32 };
                }
            }
            let mut expected = vec![0u8; 64 * 64 * 4];
            let mut actual = vec![0u8; 64 * 64 * 4];
            reconstruct_ironrdp(&tile, &mut expected);
            tile.reconstruct_to_rgba(&mut actual);
            assert_eq!(actual, expected, "round {round}");
        }
    }

    /// An upgrade pass made with IronRDP's encoder: the tile's state after a
    /// coarse first pass, the upgrade streams, and the quant of each pass.
    pub(super) struct UpgradeCase {
        pub(super) first: TileState,
        pub(super) srl: [Vec<u8>; 3],
        pub(super) raw: [Vec<u8>; 3],
        pub(super) prog: ComponentCodecQuant,
    }

    pub(super) fn upgrade_case(noise: u32, coarse: u8) -> UpgradeCase {
        let mut seed = 99 + noise;
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for y in 0..64 {
            for x in 0..64 {
                let i = (y * 64 + x) * 4;
                let n = usize::try_from(next(&mut seed) % noise.max(1)).unwrap();
                pixels[i] = u8::try_from((x * 3 + n).min(255)).unwrap();
                pixels[i + 1] = u8::try_from((y * 3 + n / 2).min(255)).unwrap();
                pixels[i + 2] = u8::try_from(((x + y) * 2).min(255)).unwrap();
            }
        }
        let quant = ComponentCodecQuant { ll3: 6, hl3: 6, lh3: 6, hh3: 6, hl2: 7, lh2: 7, hh2: 8, hl1: 8, lh1: 8, hh1: 9 };
        let first_prog = ComponentCodecQuant {
            ll3: coarse.min(2),
            hl3: coarse,
            lh3: coarse,
            hh3: coarse,
            hl2: coarse,
            lh2: coarse,
            hh2: coarse,
            hl1: coarse,
            lh1: coarse,
            hh1: coarse,
        };
        let prog = ComponentCodecQuant::LOSSLESS;
        let mut y = [0i16; 4096];
        let mut cb = [0i16; 4096];
        let mut cr = [0i16; 4096];
        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);
        let encode = |prog_quant: &ComponentCodecQuant| -> Vec<Vec<u8>> {
            [y, cb, cr]
                .into_iter()
                .map(|mut c| {
                    let mut out = vec![0u8; 16384];
                    let n = encode_first_pass(&mut c, &mut out, &quant, prog_quant, true).unwrap();
                    out.truncate(n);
                    out
                })
                .collect()
        };
        let decode = |data: &[Vec<u8>], prog_quant: ComponentCodecQuant| {
            let mut tile = TileState::new();
            tile.decode_first([&data[0], &data[1], &data[2]], [&quant; 3], [prog_quant; 3], [0; 3], 0, true)
                .unwrap();
            tile
        };
        let first = decode(&encode(&first_prog), first_prog);
        let full = decode(&encode(&prog), prog);
        let mut srl: [Vec<u8>; 3] = Default::default();
        let mut raw: [Vec<u8>; 3] = Default::default();
        for c in 0..3 {
            let (s, r) = encode_upgrade_pass(
                &full.coefficients[c],
                &first.coefficients[c],
                &first_prog,
                &prog,
                &first.sign[c],
                true,
            )
            .unwrap();
            srl[c] = s;
            raw[c] = r;
        }
        UpgradeCase { first, srl, raw, prog }
    }

    /// The tile after an upgrade pass through IronRDP's code: each component refined
    /// in a copy, kept only if all three succeed.
    fn upgrade_ironrdp(
        tile: &TileState,
        srl: [&[u8]; 3],
        raw: [&[u8]; 3],
        prog: [ComponentCodecQuant; 3],
    ) -> Result<(DecDwtQ, [[i8; COEFFICIENTS_PER_COMPONENT]; 3]), SrlError> {
        let mut coefficients = tile.coefficients;
        let mut sign = tile.sign;
        for c in 0..3 {
            decode_upgrade_pass_ironrdp(
                srl[c],
                raw[c],
                &tile.prog_quant[c],
                &prog[c],
                tile.use_reduce_extrapolate,
                &mut coefficients[c],
                &mut sign[c],
            )?;
        }
        Ok((coefficients, sign))
    }

    fn check_upgrade(tile: &TileState, srl: [&[u8]; 3], raw: [&[u8]; 3], prog: [ComponentCodecQuant; 3], what: &str) {
        let expected = upgrade_ironrdp(tile, srl, raw, prog);
        let mut actual = TileState::new();
        actual.coefficients = tile.coefficients;
        actual.sign = tile.sign;
        actual.prog_quant = tile.prog_quant;
        actual.use_reduce_extrapolate = tile.use_reduce_extrapolate;
        actual.pass = tile.pass;
        let result = actual.decode_upgrade(srl, raw, prog, 0x80);
        match expected {
            Ok((coefficients, sign)) => {
                assert_eq!(result, Ok(()), "{what}");
                assert!(actual.coefficients == coefficients, "{what}: coefficients differ");
                assert!(actual.sign == sign, "{what}: signs differ");
                assert_eq!(actual.prog_quant, prog, "{what}");
            }
            Err(error) => {
                assert_eq!(result, Err(error), "{what}");
                assert!(actual.coefficients == tile.coefficients, "{what}: a failed pass changed the tile");
                assert!(actual.sign == tile.sign, "{what}: a failed pass changed the signs");
            }
        }
    }

    #[test]
    fn upgrade_pass_matches_ironrdp_on_encoded_tiles() {
        for (noise, coarse) in [(40, 4), (8, 3), (2, 6), (60, 9), (0, 1)] {
            let case = upgrade_case(noise, coarse);
            check_upgrade(
                &case.first,
                [&case.srl[0], &case.srl[1], &case.srl[2]],
                [&case.raw[0], &case.raw[1], &case.raw[2]],
                [case.prog; 3],
                &format!("noise {noise}, from bit {coarse}"),
            );
        }
    }

    #[test]
    fn upgrade_pass_matches_ironrdp_on_arbitrary_streams() {
        let mut seed = 0x5EED_1234;
        let quant = |seed: &mut u32| -> ComponentCodecQuant {
            let mut nibble = || u8::try_from(next(seed) % 16).unwrap();
            ComponentCodecQuant {
                ll3: nibble(),
                hl3: nibble(),
                lh3: nibble(),
                hh3: nibble(),
                hl2: nibble(),
                lh2: nibble(),
                hh2: nibble(),
                hl1: nibble(),
                lh1: nibble(),
                hh1: nibble(),
            }
        };
        for round in 0..400 {
            let mut tile = TileState::new();
            tile.use_reduce_extrapolate = round % 2 == 0;
            tile.pass = 1;
            tile.prog_quant = [quant(&mut seed), quant(&mut seed), quant(&mut seed)];
            for c in 0..3 {
                for i in 0..COEFFICIENTS_PER_COMPONENT {
                    let v = next(&mut seed);
                    // Mostly zero, as after a coarse pass.
                    let value = if v % 3 == 0 { i16::try_from(v % 512).unwrap() - 256 } else { 0 };
                    tile.coefficients[c][i] = value;
                    tile.sign[c][i] = i8::from(value > 0) - i8::from(value < 0);
                }
            }
            let prog = [quant(&mut seed), quant(&mut seed), quant(&mut seed)];
            let stream = |seed: &mut u32| -> Vec<u8> {
                let len = usize::try_from(next(seed) % 3000).unwrap();
                (0..len).map(|_| next(seed).to_le_bytes()[0]).collect()
            };
            let srl: [Vec<u8>; 3] = [stream(&mut seed), stream(&mut seed), stream(&mut seed)];
            let raw: [Vec<u8>; 3] = [stream(&mut seed), stream(&mut seed), stream(&mut seed)];
            check_upgrade(
                &tile,
                [&srl[0], &srl[1], &srl[2]],
                [&raw[0], &raw[1], &raw[2]],
                prog,
                &format!("round {round}"),
            );
        }
    }

    #[test]
    fn srl_decoder_matches_ironrdp() {
        let mut seed = 0xC0FF_EE11;
        for round in 0..2000 {
            let len = usize::try_from(next(&mut seed) % 64).unwrap();
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    let v = next(&mut seed);
                    // Sparse bytes give long zero runs, dense ones many values.
                    if round % 2 == 0 { v.to_le_bytes()[0] } else { v.to_le_bytes()[0] & v.to_le_bytes()[1] & v.to_le_bytes()[2] }
                })
                .collect();
            let mut new = srl::SrlDecoder::new(&data).unwrap();
            let mut old = srl::nim_reference::SrlDecoder::new(&data).unwrap();
            for call in 0..6 {
                let count = usize::try_from(next(&mut seed) % 700).unwrap();
                // Bit counts 0 and 16 are invalid.
                let bits = u8::try_from(next(&mut seed) % 17).unwrap();
                let expected = old.decode(count, bits);
                let actual = new.decode(count, bits);
                assert_eq!(actual, expected, "round {round} call {call}: {count} values of {bits} bits");
                if expected.is_err() {
                    break;
                }
            }
        }
    }

    /// Time of updating the references of a 1080p screen's 510 tiles: IronRDP's map
    /// of inline arrays against [`References`].
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn nim_time_references() {
        use std::time::Instant;
        let state: DecDwtQ = [[3; COEFFICIENTS_PER_COMPONENT]; 3];
        let keys: Vec<SubBandDiffingTileKey> = (0..17).flat_map(|y| (0..30).map(move |x| (1, x, y))).collect();
        let frames = 40;
        let mut inline: BTreeMap<SubBandDiffingTileKey, DecDwtQ> = BTreeMap::new();
        let start = Instant::now();
        for _ in 0..frames {
            for &key in &keys {
                inline.insert(key, state);
            }
        }
        let old = start.elapsed().as_secs_f64() / f64::from(frames);
        let mut boxed = References::default();
        let start = Instant::now();
        for _ in 0..frames {
            for &key in &keys {
                boxed.set(key, &state);
            }
        }
        let new = start.elapsed().as_secs_f64() / f64::from(frames);
        std::hint::black_box((&inline, &boxed.len()));
        println!("references for 510 tiles: IronRDP {:.2} ms, NIM {:.2} ms per screen", old * 1e3, new * 1e3);
    }

    /// A progressive stream of one frame with one region holding `tiles`.
    fn region_stream(
        context_flags: Option<u8>,
        quant_vals: Vec<ComponentCodecQuant>,
        quant_prog_vals: Vec<ProgressiveCodecQuant>,
        rects: Vec<ironrdp_pdu::codecs::rfx::RfxRectangle>,
        tiles: Vec<ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>>,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };
        let mut blocks = vec![ProgressiveBlock::Sync(ProgressiveSyncPdu)];
        if let Some(flags) = context_flags {
            blocks.push(ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags,
            }));
        }
        blocks.extend([
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(ProgressiveRegion {
                tile_size: 0x40,
                rects,
                quant_vals,
                quant_prog_vals,
                flags: 0,
                tiles,
            }),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ]);
        encode_progressive_stream(&blocks).expect("synthetic progressive stream should encode")
    }

    /// Everything a decoder holds about a surface, to compare two decoders.
    fn decoder_state(decoder: &ProgressiveDecoder) -> String {
        use core::fmt::Write as _;
        let mut out = String::new();
        for (id, surface) in &decoder.surfaces {
            for (slot, tile) in surface.tiles.iter().enumerate() {
                if let Some(tile) = tile {
                    let _ = write!(
                        out,
                        "s{id} t{slot} pass {} q {} d {} rx {} {:?} {:?} {:?} {:?};",
                        tile.pass,
                        tile.quality,
                        tile.is_difference,
                        tile.use_reduce_extrapolate,
                        tile.prog_quant,
                        tile.base_quant,
                        tile.quant_idx,
                        tile.coefficients
                            .iter()
                            .flatten()
                            .fold(0u64, |h, &c| h.wrapping_mul(31).wrapping_add(u64::from(c.cast_unsigned())))
                    );
                    let signs = tile.sign.iter().flatten().fold(0u64, |h, &c| {
                        h.wrapping_mul(7).wrapping_add(u64::from(c.cast_unsigned()))
                    });
                    let _ = write!(out, "signs {signs};");
                }
            }
        }
        for (key, reference) in &decoder.references.0 {
            let hash = reference
                .iter()
                .flatten()
                .fold(0u64, |h, &c| h.wrapping_mul(31).wrapping_add(u64::from(c.cast_unsigned())));
            let _ = write!(out, "ref {key:?} {hash};");
        }
        let _ = write!(out, "frame {:?}", decoder.frame_tiles);
        out
    }

    /// The parallel decode of a region's tiles gives what IronRDP's one-at-a-time
    /// decode gave: the same tiles, pixels and rectangles, the same errors, and
    /// the same state afterwards, over a run of frames with first, simple,
    /// difference and upgrade tiles and with failures part way through a region.
    #[test]
    fn parallel_region_decode_matches_serial() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileFirst, TileSimple, TileUpgrade};

        let mut seed = 0xA11C_E5ED;
        let quant_vals = vec![
            ComponentCodecQuant { ll3: 6, hl3: 6, lh3: 6, hh3: 6, hl2: 7, lh2: 7, hh2: 8, hl1: 8, lh1: 8, hh1: 9 },
            ComponentCodecQuant::LOSSLESS,
        ];
        let coarse = ComponentCodecQuant { ll3: 2, hl3: 4, lh3: 4, hh3: 4, hl2: 4, lh2: 4, hh2: 4, hl1: 4, lh1: 4, hh1: 4 };
        let middle = ComponentCodecQuant { ll3: 1, hl3: 2, lh3: 2, hh3: 2, hl2: 2, lh2: 2, hh2: 2, hl1: 3, lh1: 3, hh1: 3 };
        let quant_prog_vals = vec![
            ProgressiveCodecQuant { quality: 0, y_quant: coarse, cb_quant: coarse, cr_quant: coarse },
            ProgressiveCodecQuant { quality: 1, y_quant: middle, cb_quant: middle, cr_quant: middle },
        ];
        // Encoded components to draw tile data from: real streams, plus junk.
        let mut components: Vec<Vec<u8>> = Vec::new();
        for round in 0..12 {
            let mut c = [0i16; COEFFICIENTS_PER_COMPONENT];
            for v in &mut c {
                *v = i16::try_from(next(&mut seed) % 200).unwrap() - 100 + i16::try_from(round * 7).unwrap();
            }
            let mut out = vec![0u8; 16384];
            let prog = if round % 2 == 0 { coarse } else { ComponentCodecQuant::LOSSLESS };
            let n = encode_first_pass(&mut c, &mut out, &quant_vals[0], &prog, round % 3 == 0).unwrap();
            out.truncate(n);
            components.push(out);
        }
        let junk: Vec<Vec<u8>> = (0..12)
            .map(|_| (0..usize::try_from(next(&mut seed) % 300).unwrap()).map(|_| next(&mut seed).to_le_bytes()[0]).collect())
            .collect();

        let (tiles_wide, tiles_high) = (8u16, 5u16);
        let (width, height) = (tiles_wide * 64 - 20, tiles_high * 64 - 9);
        // Frames decoded, failures by kind, tiles returned.
        let mut outcomes = (0usize, BTreeMap::<String, usize>::new(), 0usize);
        for scenario in 0..120 {
            let mut serial = ProgressiveDecoder::new();
            serial.serial = true;
            let mut parallel = ProgressiveDecoder::new();
            for frame in 0..8 {
                let rx = Some(u8::from(scenario % 2 == 0));
                // Distinct positions, a few out of the grid now and then.
                let mut positions: Vec<(u16, u16)> =
                    (0..tiles_high).flat_map(|y| (0..tiles_wide).map(move |x| (x, y))).collect();
                for i in (1..positions.len()).rev() {
                    let j = usize::try_from(next(&mut seed)).unwrap() % (i + 1);
                    positions.swap(i, j);
                }
                let count = 2 + usize::try_from(next(&mut seed) % 30).unwrap();
                positions.truncate(count);
                if next(&mut seed) % 20 == 0 {
                    let at = usize::try_from(next(&mut seed)).unwrap() % positions.len();
                    positions.insert(at, (tiles_wide + 1, 0));
                }
                let pick = |seed: &mut u32| -> &[u8] {
                    let v = next(seed);
                    if v % 40 == 0 { &junk[usize::try_from(v % 12).unwrap()] } else { &components[usize::try_from(v % 12).unwrap()] }
                };
                // A third of the frames carry one bad tile somewhere in the region.
                let bad = (next(&mut seed) % 3 == 0).then(|| usize::try_from(next(&mut seed)).unwrap() % positions.len());
                let referenced: BTreeSet<(u16, u16)> =
                    serial.references.0.keys().map(|&(_, x, y)| (x, y)).collect();
                let tiles: Vec<ProgressiveTile<'_>> = positions
                    .iter()
                    .enumerate()
                    .map(|(index, &(x_idx, y_idx))| {
                        let is_bad = bad == Some(index);
                        let kind = next(&mut seed) % 10;
                        // Quant indexes within the table (the stream's decoder checks
                        // them); out-of-table qualities now and then.
                        let q = |seed: &mut u32| u8::try_from(next(seed) % 2).unwrap();
                        // Difference tiles where a reference exists, or as the bad tile.
                        let difference = (referenced.contains(&(x_idx, y_idx)) && next(&mut seed) % 3 == 0)
                            || (is_bad && next(&mut seed) % 2 == 0);
                        let flags = if difference { TILE_FLAG_DIFFERENCE } else { 0 };
                        let quality = |seed: &mut u32, good: &[u8]| -> u8 {
                            if is_bad && next(seed) % 2 == 0 { 7 } else { good[usize::try_from(next(seed)).unwrap() % good.len()] }
                        };
                        if kind < 4 || frame == 0 {
                            ProgressiveTile::First(TileFirst {
                                quant_idx_y: q(&mut seed),
                                quant_idx_cb: q(&mut seed),
                                quant_idx_cr: q(&mut seed),
                                x_idx,
                                y_idx,
                                flags,
                                quality: quality(&mut seed, &[0, 1, 0xFF]),
                                // An empty component fails to decode (after the checks).
                                y_data: if is_bad && next(&mut seed) % 2 == 0 { &[] } else { pick(&mut seed) },
                                cb_data: pick(&mut seed),
                                cr_data: pick(&mut seed),
                                tail_data: &[],
                            })
                        } else if kind < 5 {
                            ProgressiveTile::Simple(TileSimple {
                                quant_idx_y: q(&mut seed),
                                quant_idx_cb: q(&mut seed),
                                quant_idx_cr: q(&mut seed),
                                x_idx,
                                y_idx,
                                flags,
                                y_data: pick(&mut seed),
                                cb_data: pick(&mut seed),
                                cr_data: pick(&mut seed),
                                tail_data: &[],
                            })
                        } else {
                            ProgressiveTile::Upgrade(TileUpgrade {
                                quant_idx_y: 0,
                                quant_idx_cb: 0,
                                quant_idx_cr: 0,
                                x_idx,
                                y_idx,
                                quality: quality(&mut seed, &[1, 0xFF]),
                                y_srl_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                                y_raw_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                                cb_srl_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                                cb_raw_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                                cr_srl_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                                cr_raw_data: &junk[usize::try_from(next(&mut seed) % 12).unwrap()],
                            })
                        }
                    })
                    .collect();
                let rects = vec![RfxRectangle { x: 0, y: 0, width, height }];
                let stream = region_stream(
                    if frame == 0 { rx } else { None },
                    quant_vals.clone(),
                    quant_prog_vals.clone(),
                    rects,
                    tiles,
                );
                let expected = serial.decode_bitmap(1, 0, width, height, &stream);
                let actual = parallel.decode_bitmap(1, 0, width, height, &stream);
                let what = format!("scenario {scenario} frame {frame}");
                match &expected {
                    Ok(tiles) => {
                        outcomes.0 += 1;
                        outcomes.2 += tiles.len();
                    }
                    Err(error) if format!("{error:?}").starts_with("Pdu") && outcomes.1.get("Pdu").is_none() => {
                        println!("first Pdu error: {error:?}");
                        *outcomes.1.entry("Pdu".to_owned()).or_insert(0) += 1;
                    }
                    Err(error) => *outcomes.1.entry(format!("{error:?}").split(['(', ' ', '{']).next().unwrap_or("").to_owned()).or_insert(0) += 1,
                }
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(actual.len(), expected.len(), "{what}");
                        for (a, e) in actual.iter().zip(&expected) {
                            assert_eq!((a.x_idx, a.y_idx), (e.x_idx, e.y_idx), "{what}");
                            assert_eq!(a.update_rectangles, e.update_rectangles, "{what}");
                            assert!(a.pixels == e.pixels, "{what}: pixels of tile {:?}", (a.x_idx, a.y_idx));
                        }
                    }
                    (expected, actual) => assert_eq!(
                        actual.map(|tiles| tiles.len()).map_err(|e| format!("{e:?}")),
                        expected.map(|tiles| tiles.len()).map_err(|e| format!("{e:?}")),
                        "{what}"
                    ),
                }
                let (got, want) = (decoder_state(&parallel), decoder_state(&serial));
                if got != want {
                    let got: Vec<&str> = got.split(';').collect();
                    let want: Vec<&str> = want.split(';').collect();
                    let only_got: Vec<&&str> = got.iter().filter(|g| !want.contains(g)).collect();
                    let only_want: Vec<&&str> = want.iter().filter(|w| !got.contains(w)).collect();
                    panic!("{what}: state differs\nparallel only: {only_got:?}\nserial only: {only_want:?}");
                }
            }
        }
        println!("decoded {} frames ({} tiles); failures {:?}", outcomes.0, outcomes.2, outcomes.1);
        assert!(outcomes.0 >= 100 && outcomes.2 >= 1000, "most frames decode: {outcomes:?}");
        assert!(outcomes.1.len() >= 4, "several kinds of failure: {:?}", outcomes.1);
        assert!(outcomes.1.contains_key("Rlgr"), "a failure while decoding: {:?}", outcomes.1);
    }

    /// Time of decoding a moving 1080p screen: a frame of 510 coarse first passes,
    /// then a frame of 510 upgrades, one tile at a time (IronRDP) and on all cores.
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn nim_time_progressive_screen() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileFirst, TileUpgrade};
        use std::time::Instant;

        let quant = ComponentCodecQuant { ll3: 6, hl3: 6, lh3: 6, hh3: 6, hl2: 7, lh2: 7, hh2: 8, hl1: 8, lh1: 8, hh1: 9 };
        let coarse = ComponentCodecQuant { ll3: 2, hl3: 4, lh3: 4, hh3: 4, hl2: 4, lh2: 4, hh2: 4, hl1: 4, lh1: 4, hh1: 4 };
        // Eight different tiles, each as a coarse first pass and its upgrade.
        let mut seed = 4242;
        let mut kinds = Vec::new();
        for kind in 0..8u32 {
            let mut pixels = vec![0u8; 64 * 64 * 4];
            for (i, p) in pixels.iter_mut().enumerate() {
                let n = next(&mut seed) % (8 + kind * 6);
                *p = u8::try_from((i % 251 + usize::try_from(n).unwrap()).min(255)).unwrap();
            }
            let mut y = [0i16; 4096];
            let mut cb = [0i16; 4096];
            let mut cr = [0i16; 4096];
            rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);
            let encode = |prog: &ComponentCodecQuant| -> Vec<Vec<u8>> {
                [y, cb, cr]
                    .into_iter()
                    .map(|mut c| {
                        let mut out = vec![0u8; 16384];
                        let n = encode_first_pass(&mut c, &mut out, &quant, prog, true).unwrap();
                        out.truncate(n);
                        out
                    })
                    .collect()
            };
            let decode = |data: &[Vec<u8>], prog: ComponentCodecQuant| {
                let mut tile = TileState::new();
                tile.decode_first([&data[0], &data[1], &data[2]], [&quant; 3], [prog; 3], [0; 3], 0, true).unwrap();
                tile
            };
            let first_data = encode(&coarse);
            let first = decode(&first_data, coarse);
            let full = decode(&encode(&ComponentCodecQuant::LOSSLESS), ComponentCodecQuant::LOSSLESS);
            let upgrade: Vec<(Vec<u8>, Vec<u8>)> = (0..3)
                .map(|c| {
                    encode_upgrade_pass(
                        &full.coefficients[c],
                        &first.coefficients[c],
                        &coarse,
                        &ComponentCodecQuant::LOSSLESS,
                        &first.sign[c],
                        true,
                    )
                    .unwrap()
                })
                .collect();
            kinds.push((first_data, upgrade));
        }
        let quant_prog_vals = vec![
            ProgressiveCodecQuant { quality: 0, y_quant: coarse, cb_quant: coarse, cr_quant: coarse },
            ProgressiveCodecQuant {
                quality: 1,
                y_quant: ComponentCodecQuant::LOSSLESS,
                cb_quant: ComponentCodecQuant::LOSSLESS,
                cr_quant: ComponentCodecQuant::LOSSLESS,
            },
        ];
        let positions: Vec<(u16, u16)> = (0..17).flat_map(|y| (0..30).map(move |x| (x, y))).collect();
        let rects = || vec![RfxRectangle { x: 0, y: 0, width: 1920, height: 1080 }];
        let firsts = region_stream(
            Some(1),
            vec![quant],
            quant_prog_vals.clone(),
            rects(),
            positions
                .iter()
                .enumerate()
                .map(|(i, &(x_idx, y_idx))| {
                    let data = &kinds[i % 8].0;
                    ProgressiveTile::First(TileFirst {
                        quant_idx_y: 0,
                        quant_idx_cb: 0,
                        quant_idx_cr: 0,
                        x_idx,
                        y_idx,
                        flags: 0,
                        quality: 0,
                        y_data: &data[0],
                        cb_data: &data[1],
                        cr_data: &data[2],
                        tail_data: &[],
                    })
                })
                .collect(),
        );
        let upgrades = region_stream(
            None,
            vec![quant],
            quant_prog_vals,
            rects(),
            positions
                .iter()
                .enumerate()
                .map(|(i, &(x_idx, y_idx))| {
                    let data = &kinds[i % 8].1;
                    ProgressiveTile::Upgrade(TileUpgrade {
                        quant_idx_y: 0,
                        quant_idx_cb: 0,
                        quant_idx_cr: 0,
                        x_idx,
                        y_idx,
                        quality: 1,
                        y_srl_data: &data[0].0,
                        y_raw_data: &data[0].1,
                        cb_srl_data: &data[1].0,
                        cb_raw_data: &data[1].1,
                        cr_srl_data: &data[2].0,
                        cr_raw_data: &data[2].1,
                    })
                })
                .collect(),
        );
        for serial in [true, false] {
            let mut decoder = ProgressiveDecoder::new();
            decoder.serial = serial;
            let runs = 30;
            let (mut first_time, mut upgrade_time) = (0f64, 0f64);
            for _ in 0..runs {
                let start = Instant::now();
                let tiles = decoder.decode_bitmap(1, 0, 1920, 1080, &firsts).unwrap();
                first_time += start.elapsed().as_secs_f64();
                assert_eq!(tiles.len(), 510);
                let start = Instant::now();
                let tiles = decoder.decode_bitmap(1, 0, 1920, 1080, &upgrades).unwrap();
                upgrade_time += start.elapsed().as_secs_f64();
                assert_eq!(tiles.len(), 510);
            }
            println!(
                "{}: first-pass screen {:.1} ms, upgrade screen {:.1} ms ({} threads)",
                if serial { "tiles one at a time" } else { "tiles on all cores" },
                first_time / f64::from(runs) * 1e3,
                upgrade_time / f64::from(runs) * 1e3,
                rayon::current_num_threads()
            );
        }
    }

    /// Per-tile time of an upgrade pass, on one core.
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn nim_time_upgrade_pass() {
        use std::time::Instant;
        for (noise, coarse) in [(40, 4), (8, 3), (2, 6)] {
            let case = upgrade_case(noise, coarse);
            let mut tile = TileState::new();
            let runs = 5000;
            let mut total = 0f64;
            for _ in 0..runs {
                tile.coefficients = case.first.coefficients;
                tile.sign = case.first.sign;
                tile.prog_quant = case.first.prog_quant;
                tile.use_reduce_extrapolate = true;
                tile.pass = 1;
                let start = Instant::now();
                tile.decode_upgrade(
                    [&case.srl[0], &case.srl[1], &case.srl[2]],
                    [&case.raw[0], &case.raw[1], &case.raw[2]],
                    [case.prog; 3],
                    0xFF,
                )
                .unwrap();
                total += start.elapsed().as_secs_f64();
                std::hint::black_box(&tile);
            }
            let bytes: usize = case.srl.iter().chain(&case.raw).map(Vec::len).sum();
            println!(
                "upgrade pass (noise {noise}, from bit {coarse}, {bytes} bytes): {:.1} us",
                total / f64::from(runs) * 1e6
            );
        }
    }

    /// Per-tile time of a first pass and its reconstruction, on one core.
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn nim_time_progressive_tile() {
        use std::time::Instant;
        let mut seed = 12345;
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for y in 0..64 {
            for x in 0..64 {
                let i = (y * 64 + x) * 4;
                pixels[i] = u8::try_from((x * 3 + usize::try_from(next(&mut seed) % 40).unwrap()).min(255)).unwrap();
                pixels[i + 1] = u8::try_from((y * 3 + usize::try_from(next(&mut seed) % 40).unwrap()).min(255)).unwrap();
                pixels[i + 2] = u8::try_from(((x + y) * 2).min(255)).unwrap();
            }
        }
        // Fine and coarse quantization: a detailed tile, and a small one like
        // Windows sends for moving video.
        let fine = ComponentCodecQuant { ll3: 6, hl3: 6, lh3: 6, hh3: 6, hl2: 7, lh2: 7, hh2: 8, hl1: 8, lh1: 8, hh1: 9 };
        let coarse =
            ComponentCodecQuant { ll3: 8, hl3: 10, lh3: 10, hh3: 11, hl2: 12, lh2: 12, hh2: 13, hl1: 13, lh1: 13, hh1: 14 };
        for (name, quant) in [("fine", fine), ("coarse", coarse)] {
            let mut y = [0i16; 4096];
            let mut cb = [0i16; 4096];
            let mut cr = [0i16; 4096];
            rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);
            let data: Vec<Vec<u8>> = [y, cb, cr]
                .into_iter()
                .map(|mut c| {
                    let mut out = vec![0u8; 16384];
                    let n = encode_first_pass(&mut c, &mut out, &quant, &ComponentCodecQuant::LOSSLESS, true).unwrap();
                    out.truncate(n);
                    out
                })
                .collect();
            let mut tile = TileState::new();
            let mut out = vec![0u8; 16384];
            let runs = 3000;
            let (mut first, mut reconstruct) = (0f64, 0f64);
            for _ in 0..runs {
                let start = Instant::now();
                tile.decode_first(
                    [&data[0], &data[1], &data[2]],
                    [&quant, &quant, &quant],
                    [ComponentCodecQuant::LOSSLESS; 3],
                    [0; 3],
                    0xFF,
                    true,
                )
                .unwrap();
                first += start.elapsed().as_secs_f64();
                let start = Instant::now();
                tile.reconstruct_to_rgba(&mut out);
                reconstruct += start.elapsed().as_secs_f64();
                std::hint::black_box(&out);
            }
            let bytes: usize = data.iter().map(Vec::len).sum();
            println!(
                "{name} tile ({bytes} bytes): first pass {:.1} us, reconstruct {:.1} us; a 1080p screen (510 tiles) {:.1} ms on one core",
                first / f64::from(runs) * 1e6,
                reconstruct / f64::from(runs) * 1e6,
                (first + reconstruct) / f64::from(runs) * 510.0 * 1e3
            );
        }
    }
}
