//! hybrid_motor.rs and model/ are vendored from GroundStation26 backend/src/apogee_planner/{hybrid.rs,model/} so the
//! planner and the plant fly the same motor. The code is compared with the data-source lines (the synthetic fallback,
//! see build.rs) and the tests left out, whichever data the build uses; the data copies must be byte-identical and are
//! compared only when the build uses the real files. Skipped without a GroundStation26 checkout that has the file:
//! `GS_REPO`, else `../GroundStation26`.
use std::path::PathBuf;

const CODE: (&str, &str) = (
    "src/bay/hybrid_motor.rs",
    "backend/src/apogee_planner/hybrid.rs",
);

const DATA: [(&str, &str); 5] = [
    (
        "src/bay/model/hybrid_motor.json",
        "backend/src/apogee_planner/model/hybrid_motor.json",
    ),
    (
        "src/bay/model/sweet_v6_cea.json",
        "backend/src/apogee_planner/model/sweet_v6_cea.json",
    ),
    (
        "src/bay/model/sweet_v6_grain.json",
        "backend/src/apogee_planner/model/sweet_v6_grain.json",
    ),
    (
        "src/bay/model/hybrid_vectors.json",
        "backend/src/apogee_planner/model/hybrid_vectors.json",
    ),
    (
        "src/bay/model/testfire_20261116.csv",
        "backend/src/apogee_planner/model/testfire_20261116.csv",
    ),
];

fn gs_repo() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gs = std::env::var_os("GS_REPO")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("../GroundStation26"));
    gs.join(CODE.1).is_file().then_some(gs)
}

/// The model code without its tests and without the data-source block: the `*_JSON` constants with their doc
/// comments and cfg attributes (GS: the committed files; here: the real files or the synthetic fallback).
fn code_of(text: &str) -> String {
    let body = text
        .split("\n#[cfg(test)]\nmod tests {")
        .next()
        .unwrap_or(text);
    let lines: Vec<&str> = body.lines().collect();
    let is_data =
        |l: &str| l.contains("_JSON: &str = include_str!(") || l.contains("SYNTHETIC_DATA");
    let (Some(first), Some(last)) = (
        lines.iter().position(|l| is_data(l)),
        lines.iter().rposition(|l| is_data(l)),
    ) else {
        return body.to_string();
    };
    let mut start = first;
    while start > 0
        && (lines[start - 1].starts_with("///") || lines[start - 1].starts_with("#[cfg"))
    {
        start -= 1;
    }
    let mut out: Vec<&str> = lines[..start].to_vec();
    out.extend_from_slice(&lines[last + 1..]);
    out.join("\n")
}

#[test]
fn vendored_hybrid_motor_matches_the_groundstation_copy() {
    let Some(gs) = gs_repo() else {
        eprintln!(
            "skipped: no GroundStation26 checkout with {} (set GS_REPO)",
            CODE.1
        );
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mine = std::fs::read_to_string(root.join(CODE.0)).unwrap();
    let theirs = std::fs::read_to_string(gs.join(CODE.1)).unwrap();
    assert!(
        code_of(&mine) == code_of(&theirs),
        "{} differs from GroundStation26 {}: copy it again",
        CODE.0,
        CODE.1
    );
    if super::hybrid_motor::SYNTHETIC_DATA {
        eprintln!("data copies not compared: the build uses the synthetic motor data");
        return;
    }
    for (mine, theirs) in DATA {
        let a = std::fs::read(root.join(mine)).unwrap();
        let b = std::fs::read(gs.join(theirs))
            .unwrap_or_else(|e| panic!("{}: {e}", gs.join(theirs).display()));
        assert!(
            a == b,
            "{mine} differs from GroundStation26 {theirs}: copy it again"
        );
    }
}

#[test]
fn the_code_comparison_ignores_only_the_data_source() {
    let gs_style = "fn a() {}\n\n/// The committed copies.\npub const SPEC_JSON: &str = include_str!(\"model/x.json\");\n#[cfg(test)]\npub const VECTORS_JSON: &str = include_str!(\"model/v.json\");\n\nfn b() {}\n#[cfg(test)]\nmod tests {\n    fn gs() {}\n}\n";
    let fs_style = "fn a() {}\n\n/// The local copies.\n#[cfg(real_motor_data)]\npub const SPEC_JSON: &str = include_str!(\"model/x.json\");\n/// Without them.\n#[cfg(not(real_motor_data))]\npub const SPEC_JSON: &str = include_str!(\"model/synthetic/x.json\");\n/// Synthetic?\npub const SYNTHETIC_DATA: bool = cfg!(not(real_motor_data));\n\nfn b() {}\n#[cfg(test)]\nmod tests {\n    fn fs() {}\n}\n";
    assert_eq!(code_of(gs_style), code_of(fs_style));
    assert_ne!(
        code_of(gs_style),
        code_of(&fs_style.replace("fn b()", "fn c()")),
        "code changes still count"
    );
    // this repository's own copy: the data-source block goes, the model stays
    let mine = code_of(include_str!("hybrid_motor.rs"));
    assert!(!mine.contains("include_str!(\"model/") && !mine.contains("SYNTHETIC_DATA"));
    assert!(mine.contains("pub fn spec()") && mine.contains("pub fn simulate("));
}
