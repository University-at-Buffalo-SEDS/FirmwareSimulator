// The plant flies GroundStation26's made-up motor when no motor data files are offered (bay::native_physics).
#[cfg(not(feature = "synthetic-motor-data"))]
compile_error!(
    "firmware-sim needs its default `synthetic-motor-data` feature: the plant's no-data motor"
);

pub mod bay;
mod bounded_diagnostics;
#[path = "../core/mod.rs"]
pub mod core;
mod elf;
pub mod execution;
pub mod layout;
#[path = "../peripherals/mod.rs"]
pub mod peripherals;
pub mod report;
pub mod simulator;
pub mod traffic;
pub mod update;
