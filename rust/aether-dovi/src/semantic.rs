//! Semantic RPU inspection after CRC and conservative known-panic-path preflight.
//! The only writer is `convert_rpu_to_81`, and it runs on an RPU that passed the same checks.
//! Guard coverage is not a full safety proof.
use dolby_vision::rpu::{ConversionMode, dovi_rpu::DoviRpu, rpu_data_nlq::DoviELType};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticError {
    TooLarge,
    CrcOrEnvelope,
    UnsupportedOrHostileSyntax,
    ParseRejected,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnhancementType {
    Unknown,
    Fel,
    Mel,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpuSummary {
    pub profile: u8,
    pub enhancement: EnhancementType,
    pub disable_residual: bool,
    pub use_previous_mapping: bool,
    pub has_mapping: bool,
    pub has_display_metadata: bool,
    pub base_bit_depth: u32,
    pub enhancement_bit_depth: u32,
    pub vdr_bit_depth: u32,
    pub coefficient_log2_denom: u32,
}
/// Retain the parsed mapping after the same bounded CRC and known-path preflight.
/// This guard is conservative and is not an exhaustive parser safety proof.
pub fn parse_rpu_checked(nal: &[u8]) -> Result<DoviRpu, SemanticError> {
    if nal.len() > 64 * 1024 {
        return Err(SemanticError::TooLarge);
    }
    let unescaped = crate::rpu::verified_unescaped(nal).ok_or(SemanticError::CrcOrEnvelope)?;
    if !crate::rpu_guard::accepts(&unescaped) {
        return Err(SemanticError::UnsupportedOrHostileSyntax);
    }
    DoviRpu::parse_unspec62_nalu(nal).map_err(|_| SemanticError::ParseRejected)
}
/// One type-62 RPU NAL rewritten to Profile 8.1 (libdovi conversion mode 2), for a Profile 7 base layer shown without its
/// enhancement layer. AetherEngine's native route does the same, so both players reach Apple's Dolby Vision pipeline with one RPU.
pub fn convert_rpu_to_81(nal: &[u8]) -> Result<Vec<u8>, SemanticError> {
    let mut rpu = parse_rpu_checked(nal)?;
    rpu.convert_with_mode(ConversionMode::To81).map_err(|_| SemanticError::ParseRejected)?;
    rpu.write_hevc_unspec62_nalu().map_err(|_| SemanticError::ParseRejected)
}

/// The FEL curve fold's writer (upstream AetherEngine 7.61.0): Profile 8.1 that keeps the stream's mapping (libdovi's
/// mode 2 with the mapping preserved, not `convert_rpu_to_81`'s identity), with `luma_add` added to the luma polynomial piece
/// by piece: `[c0, c1, c2]` in the mapping's normalised units (`fel::fold::residual_curve`), fitted on the absolute luma
/// `pivots` given (upstream adds a scene's delta only to a frame whose own pivots are the same). Without `luma_add`, or when
/// the RPU reuses the previous mapping, the mapping is kept as it is. A luma curve that is not a polynomial on the same pivots,
/// or uses linear interpolation, is refused.
pub fn convert_rpu_to_81_folded(nal: &[u8], luma_add: Option<(&[u16], &[[f64; 3]])>) -> Result<Vec<u8>, SemanticError> {
    let mut rpu = parse_rpu_checked(nal)?;
    rpu.convert_with_mode(ConversionMode::To81MappingPreserved).map_err(|_| SemanticError::ParseRejected)?;
    let denom = rpu.header.coefficient_log2_denom;
    if let (Some((pivots, add)), Some(mapping)) = (luma_add, rpu.rpu_data_mapping.as_mut()) {
        if !(1..=32).contains(&denom) || rpu.header.coefficient_data_type != 0 {
            return Err(SemanticError::UnsupportedOrHostileSyntax);
        }
        let one = 1i128 << denom;
        let curve = &mut mapping.curves[0];
        let poly = curve.polynomial.as_mut().ok_or(SemanticError::UnsupportedOrHostileSyntax)?;
        let pieces = curve.num_pivots_minus2 as usize + 1;
        let mut sum = 0u32;
        let own: Vec<u32> = curve.pivots.iter().map(|&v| { sum += u32::from(v); sum }).collect();
        if own.len() != pivots.len() || own.iter().zip(pivots).any(|(&a, &b)| a != u32::from(b)) {
            return Err(SemanticError::UnsupportedOrHostileSyntax);
        }
        if add.len() != pieces || poly.poly_order_minus1.len() < pieces || poly.linear_interp_flag.iter().take(pieces).any(|&f| f) {
            return Err(SemanticError::UnsupportedOrHostileSyntax);
        }
        for (i, delta) in add.iter().enumerate() {
            let order = poly.poly_order_minus1[i] as usize + 1;
            let mut fixed = [0i128; 3];
            for (j, f) in fixed.iter_mut().enumerate().take(order + 1) {
                *f = i128::from(poly.poly_coef_int[i][j]) * one + i128::from(poly.poly_coef[i][j]);
            }
            for j in 0..3 {
                let d = (delta[j] * one as f64).round();
                if !d.is_finite() || d.abs() > 1e30 {
                    return Err(SemanticError::UnsupportedOrHostileSyntax);
                }
                fixed[j] += d as i128;
            }
            let new_order = if fixed[2] != 0 { 2 } else { order };
            poly.poly_order_minus1[i] = new_order as u64 - 1;
            poly.poly_coef_int[i].clear();
            poly.poly_coef[i].clear();
            for f in fixed.iter().take(new_order + 1) {
                let int = f.div_euclid(one);
                if int.abs() > i128::from(i32::MAX) {
                    return Err(SemanticError::UnsupportedOrHostileSyntax);
                }
                poly.poly_coef_int[i].push(int as i64);
                poly.poly_coef[i].push(f.rem_euclid(one) as u64);
            }
        }
    }
    rpu.write_hevc_unspec62_nalu().map_err(|_| SemanticError::ParseRejected)
}

pub fn inspect_rpu(nal: &[u8]) -> Result<RpuSummary, SemanticError> {
    let rpu = parse_rpu_checked(nal)?;
    Ok(RpuSummary {
        profile: rpu.dovi_profile,
        enhancement: match rpu.el_type {
            Some(DoviELType::FEL) => EnhancementType::Fel,
            Some(DoviELType::MEL) => EnhancementType::Mel,
            None => EnhancementType::Unknown,
        },
        disable_residual: rpu.header.disable_residual_flag,
        use_previous_mapping: rpu.header.use_prev_vdr_rpu_flag,
        has_mapping: rpu.rpu_data_mapping.is_some(),
        has_display_metadata: rpu.vdr_dm_data.is_some(),
        base_bit_depth: rpu.header.bl_bit_depth_minus8 as u32 + 8,
        enhancement_bit_depth: rpu.header.el_bit_depth_minus8 as u32 + 8,
        vdr_bit_depth: rpu.header.vdr_bit_depth_minus8 as u32 + 8,
        coefficient_log2_denom: rpu.header.coefficient_log2_denom as u32,
    })
}
