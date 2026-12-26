use anyhow::Result;
use clap::{Parser, Subcommand};
use firmware_sim::{
    core::{mcu_catalog, ArchitectureKind},
    layout::{BoardLayout, MemoryProbe},
    simulator,
};
use std::path::PathBuf;

fn configure_unacknowledged_can(layout: &mut BoardLayout) -> Result<()> {
    layout.execution.can_acknowledged = false;
    configure_unacknowledged_can_probes(
        &mut layout.execution.memory_probes,
        matches!(
            layout.architecture,
            ArchitectureKind::Stm32g4 | ArchitectureKind::Stm32h5 | ArchitectureKind::Stm32u5
        ),
    );
    firmware_sim::execution::add_unacknowledged_can_probes(layout)
}

fn configure_unacknowledged_can_probes(probes: &mut [MemoryProbe], enqueue_before_ack: bool) {
    for probe in probes {
        if probe.name == "fdcan_tx_fail" {
            // The disconnected-controller model reports the missing ACK as
            // transport backpressure. Require at least one observed attempt
            // while allowing the counter to grow during the profile.
            // Queued FDCAN HALs report acceptance before the bus ACK arrives.
            // Controller TEC and ACK-error status separately prove the fault;
            // retain enqueue activity and every fatal-fault bound.
            probe.minimum = if enqueue_before_ack { None } else { Some(1) };
            probe.maximum = None;
        }
        if probe.name == "fdcan_tx_ok" {
            // A successful enqueue is not guaranteed by the injected model;
            // fdcan_tx_fail above is the proof that TX was exercised.
            probe.minimum = if enqueue_before_ack { Some(1) } else { None };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::configure_unacknowledged_can_probes;
    use firmware_sim::layout::MemoryProbe;

    fn probe(name: &str, minimum: Option<u32>, maximum: Option<u32>) -> MemoryProbe {
        MemoryProbe {
            name: name.into(),
            symbol: name.into(),
            address: None,
            byte_offset: 0,
            minimum,
            maximum,
            max_end_drop: None,
            minimum_interval_gain: None,
            ignore_leading_zeroes: false,
            width: None,
        }
    }

    #[test]
    fn disconnected_can_requires_observed_backpressure() {
        let mut probes = vec![
            probe("fdcan_tx_fail", Some(1), Some(5)),
            probe("fdcan_tx_ok", None, None),
            probe("allocator_failures", None, Some(0)),
        ];

        configure_unacknowledged_can_probes(&mut probes, false);

        assert_eq!(probes[0].minimum, Some(1));
        assert_eq!(probes[0].maximum, None);
        assert_eq!(probes[1].minimum, None);
        assert_eq!(probes[2].maximum, Some(0));
    }

    #[test]
    fn u5_disconnected_can_requires_enqueue_activity_and_keeps_fault_limits() {
        let mut probes = vec![
            probe("fdcan_tx_fail", Some(1), Some(0)),
            probe("fdcan_tx_ok", None, None),
            probe("allocator_failures", None, Some(0)),
        ];
        configure_unacknowledged_can_probes(&mut probes, true);
        assert_eq!(probes[0].minimum, None);
        assert_eq!(probes[0].maximum, None);
        assert_eq!(probes[1].minimum, Some(1));
        assert_eq!(probes[2].maximum, Some(0));
    }

    #[test]
    fn queued_can_controllers_do_not_require_a_synchronous_hal_error() {
        let example = include_str!("../examples/stm32g4-board.json");
        for architecture in [
            firmware_sim::core::ArchitectureKind::Stm32g4,
            firmware_sim::core::ArchitectureKind::Stm32h5,
            firmware_sim::core::ArchitectureKind::Stm32u5,
        ] {
            let mut board: firmware_sim::layout::BoardLayout =
                serde_json::from_str(example).unwrap();
            board.architecture = architecture;
            board.execution.memory_probes = vec![
                probe("fdcan_tx_fail", Some(1), Some(0)),
                probe("fdcan_tx_ok", None, None),
                probe("allocator_failures", None, Some(0)),
            ];
            super::configure_unacknowledged_can(&mut board).unwrap();
            assert_eq!(board.execution.memory_probes[0].minimum, None);
            assert_eq!(board.execution.memory_probes[1].minimum, Some(1));
            assert_eq!(board.execution.memory_probes[2].maximum, Some(0));
        }
    }
}

#[derive(Parser)]
#[command(about = "Deterministic STM32 firmware behavior and update simulator")]
struct Cli {
    /// Emit machine-readable JSON instead of the terminal report matrix.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Validate {
        #[arg(long)]
        layout: PathBuf,
        #[arg(long, default_value = ".")]
        firmware_root: PathBuf,
    },
    Run {
        #[arg(long)]
        layout: PathBuf,
        #[arg(long, default_value = ".")]
        firmware_root: PathBuf,
        #[arg(long, default_value_t = 0x5ed5)]
        seed: u64,
        /// Model an isolated CAN controller receiving no physical-layer ACKs.
        #[arg(long)]
        can_unacknowledged: bool,
    },
    /// Run a longer real-firmware soak with interval allocator sampling.
    Profile {
        #[arg(long)]
        layout: PathBuf,
        #[arg(long, default_value = ".")]
        firmware_root: PathBuf,
        #[arg(long, default_value_t = 10_000)]
        virtual_time_ms: u64,
        #[arg(long, default_value_t = 20)]
        sample_count: usize,
        #[arg(long, default_value_t = 1_000_000)]
        traffic_iterations: usize,
        #[arg(long, default_value_t = 0x5ed5)]
        seed: u64,
        /// Model an isolated CAN controller receiving no physical-layer ACKs.
        #[arg(long)]
        can_unacknowledged: bool,
    },
    /// Execute multiple firmware ELFs in one deterministic, linked avionics bay.
    Bay {
        #[arg(long)]
        topology: PathBuf,
    },
    /// Run the same bay topology with host-compiled firmware (native SITL) on one virtual clock.
    NativeBay {
        #[arg(long)]
        topology: PathBuf,
        /// native/build_board.py outputs, pacing, probes and stimulus (written by the native engine).
        #[arg(long)]
        native: PathBuf,
    },
    /// Recheck retained bay registers and host logs without executing firmware.
    BayCheck {
        #[arg(long)]
        topology: PathBuf,
        #[arg(long)]
        capture: PathBuf,
    },
    SelfTest {
        #[arg(long)]
        arch: ArchitectureKind,
    },
    /// Print the exact STM32 silicon models packaged in this image.
    ListMcus,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Validate {
            layout,
            firmware_root,
        } => {
            let layout = BoardLayout::load(&layout)?;
            simulator::validate(&layout, &firmware_root)?;
            println!("layout and firmware artifacts are valid");
        }
        Command::Run {
            layout,
            firmware_root,
            seed,
            can_unacknowledged,
        } => {
            let mut layout = BoardLayout::load(&layout)?;
            if can_unacknowledged || !layout.execution.can_acknowledged {
                configure_unacknowledged_can(&mut layout)?;
            }
            match simulator::run(&layout, &firmware_root, seed) {
                Ok(report) if cli.json => println!("{}", serde_json::to_string_pretty(&report)?),
                Ok(report) => println!("{}", firmware_sim::report::simulation(&report)),
                Err(error) => {
                    eprintln!(
                        "{}",
                        serde_json::to_string_pretty(&simulator::diagnose(&layout, seed, &error))?
                    );
                    return Err(error);
                }
            }
        }
        Command::Profile {
            layout,
            firmware_root,
            virtual_time_ms,
            sample_count,
            traffic_iterations,
            seed,
            can_unacknowledged,
        } => {
            let mut layout = BoardLayout::load(&layout)?;
            layout.execution.virtual_time_ms = virtual_time_ms;
            layout.execution.sample_count = sample_count;
            layout.traffic.iterations = traffic_iterations;
            if can_unacknowledged || !layout.execution.can_acknowledged {
                configure_unacknowledged_can(&mut layout)?;
            }
            match simulator::run(&layout, &firmware_root, seed) {
                Ok(report) if cli.json => println!("{}", serde_json::to_string_pretty(&report)?),
                Ok(report) => println!("{}", firmware_sim::report::simulation(&report)),
                Err(error) => {
                    eprintln!(
                        "{}",
                        serde_json::to_string_pretty(&simulator::diagnose(&layout, seed, &error))?
                    );
                    return Err(error);
                }
            }
        }
        Command::SelfTest { arch } => {
            simulator::self_test(arch)?;
            println!("{arch} simulator self-test passed");
        }
        Command::Bay { topology } => {
            let report = firmware_sim::bay::run(&topology)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", firmware_sim::report::bay(&report));
            }
        }
        Command::NativeBay { topology, native } => {
            firmware_sim::bay::native::run_native(&topology, &native)?;
        }
        Command::BayCheck { topology, capture } => {
            let report = firmware_sim::bay::check_capture(&topology, &capture)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Retained capture recheck (no firmware executed)\n{}",
                    firmware_sim::report::bay(&report)
                );
            }
        }
        Command::ListMcus => {
            println!("{}", serde_json::to_string_pretty(mcu_catalog())?);
        }
    }
    Ok(())
}
