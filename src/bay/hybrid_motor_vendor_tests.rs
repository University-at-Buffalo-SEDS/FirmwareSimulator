//! hybrid_motor.rs, its tests and GroundStation26's made-up test motor are vendored from GroundStation26
//! shared/flight_predictor/src/{hybrid.rs,hybrid/}; the copies must stay byte-identical so the planner and the plant
//! fly the same motor. The model's data files are private and in neither repository (GroundStation26
//! docs/motor-data.md). Skipped without a GroundStation26 checkout: `GS_REPO`, else `../GroundStation26`.
use std::path::PathBuf;

const FILES: [(&str, &str); 6] = [
    (
        "src/bay/hybrid_motor.rs",
        "shared/flight_predictor/src/hybrid.rs",
    ),
    (
        "src/bay/hybrid/tests.rs",
        "shared/flight_predictor/src/hybrid/tests.rs",
    ),
    (
        "src/bay/hybrid/synthetic/motor.json",
        "shared/flight_predictor/src/hybrid/synthetic/motor.json",
    ),
    (
        "src/bay/hybrid/synthetic/cea.json",
        "shared/flight_predictor/src/hybrid/synthetic/cea.json",
    ),
    (
        "src/bay/hybrid/synthetic/grain.json",
        "shared/flight_predictor/src/hybrid/synthetic/grain.json",
    ),
    (
        "src/bay/model/testfire_20261116.csv",
        "shared/flight_predictor/src/model/testfire_20261116.csv",
    ),
];

fn gs_repo() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gs = std::env::var_os("GS_REPO")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("../GroundStation26"));
    gs.join(FILES[0].1).is_file().then_some(gs)
}

#[test]
fn vendored_hybrid_motor_matches_the_groundstation_copy() {
    let Some(gs) = gs_repo() else {
        eprintln!(
            "skipped: no GroundStation26 checkout with {} (set GS_REPO)",
            FILES[0].1
        );
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for (mine, theirs) in FILES {
        let a = std::fs::read(root.join(mine)).unwrap();
        let b = std::fs::read(gs.join(theirs))
            .unwrap_or_else(|e| panic!("{}: {e}", gs.join(theirs).display()));
        assert!(
            a == b,
            "{mine} differs from GroundStation26 {theirs}: copy it again"
        );
    }
}
