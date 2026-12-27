//! The FEL curve fold's RPU writer: Profile 8.1 with the stream's mapping kept and a luma delta added in fixed point.
use aether_dovi::fel::{MappingHistory, Piece};
use aether_dovi::semantic::{EnhancementType, convert_rpu_to_81, convert_rpu_to_81_folded, inspect_rpu};

fn template() -> Vec<u8> {
    let data = include_bytes!("data/fel-template.bin");
    [&[0x7c, 1][..], &data[4..]].concat()
}

fn luma(nal: &[u8]) -> (Vec<u16>, Vec<Piece>, u8) {
    let mut h = MappingHistory::default();
    h.reset(0);
    let p = h.resolve(0, nal).unwrap();
    (p.curves()[0].pivots().to_vec(), p.curves()[0].pieces().to_vec(), p.coefficient_denominator())
}

#[test]
fn the_fold_keeps_the_mapping_and_adds_the_luma_delta() {
    let src = template();
    let before = inspect_rpu(&src).unwrap();
    assert_eq!((before.profile, before.enhancement), (7, EnhancementType::Fel));
    let (pivots, pieces, denom) = luma(&src);

    let kept = convert_rpu_to_81_folded(&src, None).unwrap();
    let k = inspect_rpu(&kept).unwrap();
    assert_eq!(k.profile, 8);
    assert!(k.disable_residual && k.has_mapping);
    assert_eq!(luma(&kept).1, pieces, "the mapping is kept as it is");
    // The plain conversion drops the mapping: an identity luma curve on two pivots.
    assert_ne!(luma(&convert_rpu_to_81(&src).unwrap()).1, pieces);

    let add: Vec<[f64; 3]> = (0..pieces.len()).map(|i| [0.001 * (i as f64 + 1.0), -0.002, 0.0005]).collect();
    let folded = convert_rpu_to_81_folded(&src, Some((&pivots, &add))).unwrap();
    let (p2, pieces2, d2) = luma(&folded);
    assert_eq!((&p2, d2), (&pivots, denom));
    let one = f64::from(1u32 << denom);
    for ((a, b), d) in pieces.iter().zip(&pieces2).zip(&add) {
        let (Piece::Polynomial { order: oa, coefficients: ca }, Piece::Polynomial { order: ob, coefficients: cb }) = (a, b) else { panic!("polynomial luma") };
        assert_eq!(*ob, 2);
        for j in 0..3 {
            let own = if j <= usize::from(*oa) { f64::from(ca[j]) } else { 0.0 };
            assert!((f64::from(cb[j]) - (own + d[j] * one)).abs() <= 1.0, "piece coefficient {j}: {} vs {}", cb[j], own + d[j] * one);
        }
    }
    let mut other = pivots.clone();
    *other.last_mut().unwrap() -= 1;
    assert!(convert_rpu_to_81_folded(&src, Some((&other, &add))).is_err(), "a delta fitted on other pivots is refused");
}
