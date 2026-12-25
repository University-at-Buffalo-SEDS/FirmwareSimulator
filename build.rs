//! Hybrid motor data source. The team's motor data (src/bay/model/{hybrid_motor,sweet_v6_cea,sweet_v6_grain,
//! hybrid_vectors}.json) stays out of git; with all four files present the build uses them (cfg `real_motor_data`),
//! without them it uses the committed synthetic placeholders in src/bay/model/synthetic/.
use std::path::Path;

const REAL: [&str; 4] = [
    "hybrid_motor.json",
    "sweet_v6_cea.json",
    "sweet_v6_grain.json",
    "hybrid_vectors.json",
];

fn main() {
    println!("cargo::rustc-check-cfg=cfg(real_motor_data)");
    println!("cargo::rerun-if-changed=build.rs");
    let dir = Path::new("src/bay/model");
    println!("cargo::rerun-if-changed={}", dir.display());
    let present: Vec<&str> = REAL
        .iter()
        .copied()
        .filter(|f| dir.join(f).is_file())
        .collect();
    for f in REAL {
        println!("cargo::rerun-if-changed={}", dir.join(f).display());
    }
    if present.len() == REAL.len() {
        println!("cargo::rustc-cfg=real_motor_data");
    } else if !present.is_empty() {
        let missing: Vec<&str> = REAL
            .iter()
            .copied()
            .filter(|f| !present.contains(f))
            .collect();
        panic!("src/bay/model has only part of the real motor data; missing {}: add them or remove the others", missing.join(", "));
    } else {
        println!("cargo::warning=hybrid motor: real data absent, using the SYNTHETIC placeholders in src/bay/model/synthetic/");
    }
}
