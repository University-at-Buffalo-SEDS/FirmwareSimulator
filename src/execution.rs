use crate::{core::ArchitectureKind, layout::BoardLayout};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use std::{
    env, fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Serialize)]
pub struct ExecutionReport {
    pub backend: &'static str,
    pub elf: String,
    pub virtual_time_ms: u64,
    pub instruction_execution_observed: bool,
    pub firmware_boot_reached: bool,
    pub factory_boot_reached: bool,
    pub register_dump: Vec<String>,
    pub memory_profile: Vec<MemoryProbeReport>,
    pub trace: Option<String>,
    pub firmware_driven_ota: bool,
    pub ota_outcome: Option<String>,
    pub flash_operations_observed: Option<u64>,
    pub flash_event_trace: Vec<String>,
    pub ota_power_cuts: Vec<OtaPowerCutReport>,
}

#[derive(Debug, Serialize)]
pub struct OtaPowerCutReport {
    pub after_flash_operation: u64,
    pub power_cut_triggered: bool,
    pub reboot_executed: bool,
    pub outcome: String,
}

#[derive(Debug, Serialize)]
pub struct MemoryProbeReport {
    pub name: String,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<u64>,
    pub byte_offset: u32,
    pub samples: Vec<u32>,
    pub minimum_observed: u32,
    pub maximum_observed: u32,
    pub end_drop: i64,
}

fn unacknowledged_can_controllers(
    architecture: ArchitectureKind,
) -> Result<&'static [(&'static str, u64)]> {
    match architecture {
        ArchitectureKind::Stm32g4 => Ok(&[("fdcan1", 0x4000_6400), ("fdcan2", 0x4000_6800)]),
        ArchitectureKind::Stm32h5 | ArchitectureKind::Stm32u5 => Ok(&[("fdcan1", 0x4000_a400)]),
        _ => bail!("missing-ACK verification requires a modeled FDCAN controller"),
    }
}

/// Observe controller error state directly when missing ACKs are injected.
/// Reading ECR/PSR in the fixed model preserves firmware and bus behavior.
pub fn add_unacknowledged_can_probes(layout: &mut BoardLayout) -> Result<()> {
    if layout.execution.can_acknowledged {
        return Ok(());
    }
    for &(controller, base) in unacknowledged_can_controllers(layout.architecture)? {
        for (field, offset) in [("tec", 0x40), ("psr", 0x44)] {
            let name = format!("__sim_can_unack_{controller}_{field}");
            let address = base + offset;
            if let Some(probe) = layout
                .execution
                .memory_probes
                .iter()
                .find(|probe| probe.name == name)
            {
                ensure!(
                    probe.address == Some(address)
                        && probe.symbol.is_empty()
                        && probe.byte_offset == 0,
                    "conflicting missing-ACK register probe {name}"
                );
                continue;
            }
            layout
                .execution
                .memory_probes
                .push(crate::layout::MemoryProbe {
                    name,
                    symbol: String::new(),
                    address: Some(address),
                    byte_offset: 0,
                    minimum: None,
                    maximum: None,
                    max_end_drop: None,
                    minimum_interval_gain: None,
                    ignore_leading_zeroes: false,
                    width: None,
                });
        }
    }
    Ok(())
}

fn validate_unacknowledged_can_fault(
    layout: &BoardLayout,
    reports: &[MemoryProbeReport],
) -> Result<()> {
    if layout.execution.can_acknowledged {
        return Ok(());
    }
    let mut observed = false;
    for &(controller, base) in unacknowledged_can_controllers(layout.architecture)? {
        let find = |field: &str, offset| -> Result<&MemoryProbeReport> {
            let name = format!("__sim_can_unack_{controller}_{field}");
            let report = reports
                .iter()
                .find(|report| report.name == name)
                .with_context(|| format!("missing controller ACK-fault observation {name}"))?;
            ensure!(
                report.address == Some(base + offset)
                    && report.symbol.is_empty()
                    && report.byte_offset == 0,
                "invalid controller ACK-fault observation {name}"
            );
            Ok(report)
        };
        let tec = find("tec", 0x40)?;
        let psr = find("psr", 0x44)?;
        ensure!(
            tec.samples.len() == psr.samples.len(),
            "unpaired controller ACK-fault observations"
        );
        // The fixed controller increments TEC only after a TX request. Its
        // ACK-error code must be present in the same observation. Include
        // startup samples so successful recovery cannot erase fault evidence.
        observed |= tec
            .samples
            .iter()
            .zip(&psr.samples)
            .any(|(&tec, &psr)| tec & 0xff != 0 && psr & 7 == 3);
    }
    ensure!(
        observed,
        "missing-ACK fault was not exercised: no controller TX error with ACK-error status"
    );
    Ok(())
}

pub fn run(layout: &BoardLayout, root: &Path) -> Result<ExecutionReport> {
    let observed_layout = if !layout.execution.can_acknowledged {
        let mut observed = layout.clone();
        add_unacknowledged_can_probes(&mut observed)?;
        Some(observed)
    } else {
        None
    };
    let layout = observed_layout.as_ref().unwrap_or(layout);
    warn_if_native_executor();
    let elf = root.join(&layout.artifacts.elf);
    let bootloader_elf = root.join(&layout.artifacts.bootloader_elf);
    let factory = root.join(&layout.artifacts.factory);
    let ota_bytes = layout
        .artifacts
        .ota
        .as_ref()
        .map(|path| fs::read(root.join(path)))
        .transpose()
        .context("reading OTA transport artifact")?;
    ensure!(elf.is_file(), "firmware ELF is missing: {}", elf.display());
    let mut sized_layout = layout.clone();
    crate::layout::resolve_probe_widths(&mut sized_layout.execution.memory_probes, &elf)?;
    let layout = &sized_layout;
    ensure!(
        bootloader_elf.is_file(),
        "bootloader ELF is missing: {}",
        bootloader_elf.display()
    );
    ensure!(
        factory.is_file(),
        "factory image is missing: {}",
        factory.display()
    );
    let factory_bytes = fs::read(&factory).context("reading factory reset vector")?;
    ensure!(
        factory_bytes.len() >= 8,
        "factory image has no reset vector"
    );
    let factory_msp = u32::from_le_bytes(factory_bytes[0..4].try_into().unwrap());
    let factory_pc = u32::from_le_bytes(factory_bytes[4..8].try_into().unwrap());
    let firmware_reset = crate::elf::reset_vector(&elf, &layout.memory, "firmware")?;
    ensure!(
        layout
            .execution
            .boot_success_symbol
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "invalid execution success symbol"
    );
    ensure!(
        layout
            .execution
            .factory_boot_success_symbol
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "invalid factory execution success symbol"
    );
    ensure!(
        layout.execution.factory_boot_ms != Some(0),
        "execution factory_boot_ms must be positive"
    );
    ensure!(
        layout.execution.sample_count > 0,
        "execution sample_count must be positive"
    );
    ensure!(
        layout.execution.sample_count as u64 <= layout.execution.virtual_time_ms,
        "execution sample_count cannot exceed virtual_time_ms"
    );
    ensure!(
        layout.execution.memory_probe_warmup_samples < layout.execution.sample_count,
        "execution memory_probe_warmup_samples must be less than sample_count"
    );
    if layout.execution.require_stack_probe {
        ensure!(
            layout.execution.satisfies_stack_probe_requirement(),
            "execution requires a per-thread stack probe with a positive minimum margin"
        );
    }
    ensure!(
        layout.execution.hal_tick_step > 0,
        "execution hal_tick_step must be positive"
    );
    if let Some(address) = layout.execution.hal_tick_address {
        ensure!(
            layout.memory.ram_regions.iter().any(|region| {
                address >= region.base
                    && address
                        .checked_add(4)
                        .is_some_and(|end| end <= region.base + region.size)
            }),
            "execution hal_tick_address 0x{address:08x} is outside physical RAM"
        );
    }
    for probe in &layout.execution.memory_probes {
        ensure!(
            !probe.name.is_empty()
                && probe
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "invalid memory probe name {}",
            probe.name
        );
        ensure!(
            probe.byte_offset % 4 == 0,
            "memory probe offset must be word aligned"
        );
        crate::layout::probe_address(&probe.symbol, probe.address, probe.byte_offset)?;
        ensure!(
            probe.width.is_none_or(|width| matches!(width, 1 | 2 | 4)),
            "memory probe {} width must be 1, 2 or 4",
            probe.name
        );
    }
    let renode = find_renode()?;
    let scratch = tempfile::tempdir().context("creating Renode scratch directory")?;
    let firmware_image = scratch.path().join("firmware-flash.bin");
    fs::write(
        &firmware_image,
        crate::elf::node_flash_image(
            crate::elf::flash_image(&elf, &layout.memory, "firmware")?,
            layout,
            root,
            "firmware",
        )?,
    )
    .context("writing firmware flash image")?;
    let factory_flash = scratch.path().join("factory-flash.bin");
    fs::write(
        &factory_flash,
        crate::elf::node_flash_image(factory_bytes, layout, root, "factory")?,
    )
    .context("writing factory flash image")?;
    let factory = factory_flash;
    let platform = materialize_platform(layout, root, scratch.path())?;
    let peripheral_overlay = scratch.path().join("peripherals.repl");
    fs::write(&peripheral_overlay, render_peripheral_overlay(layout)?)
        .context("writing Renode peripheral overlay")?;
    let script = scratch.path().join("run.resc");
    let trace = scratch.path().join("execution.trace");
    fs::write(
        &script,
        render_script(
            layout,
            &platform,
            &peripheral_overlay,
            ExecutionArtifacts {
                elf: &elf,
                bootloader_elf: &bootloader_elf,
                factory: &factory,
                firmware_image: &firmware_image,
            },
            ExecutionScenario {
                firmware_reset,
                factory_reset: (factory_msp, factory_pc),
                trace: &trace,
                ota: ota_bytes.as_deref(),
                power_cut_after: None,
            },
        ),
    )?;
    let combined = run_renode_script(&renode, &script)?;
    ensure!(
        !combined.contains("SEDS_IWDG_RESET"),
        "firmware reset through IWDG during qualification:\n{}",
        tail(&combined, 80)
    );
    let registers = marker_lines(&combined);
    let memory_profile = parse_memory_profile(layout, &combined)?;
    validate_unacknowledged_can_fault(layout, &memory_profile)?;
    ensure!(
        observed_marker(&combined, "SEDS_FIRMWARE_BOOT_REACHED"),
        "firmware never reached {}; final registers: {}\n{}",
        layout.execution.boot_success_symbol,
        registers.join(", "),
        tail(&combined, 80)
    );
    ensure!(
        observed_marker(&combined, "SEDS_FACTORY_BOOT_REACHED"),
        "factory boot flow never reached {}:\n{}",
        layout.execution.factory_boot_success_symbol,
        tail(&combined, 80)
    );
    ensure!(
        !observed_marker_after(
            &combined,
            "SEDS_FIRMWARE_BOOT_REACHED",
            "SEDS_FIRMWARE_HARDFAULT",
        ),
        "firmware entered HardFault_Handler after its boot marker:\n{}",
        tail(&combined, 80)
    );
    ensure!(
        !observed_marker_after(
            &combined,
            "SEDS_FACTORY_BOOT_REACHED",
            "SEDS_FACTORY_HARDFAULT",
        ),
        "factory image entered HardFault_Handler after its boot marker:\n{}",
        tail(&combined, 80)
    );
    ensure!(
        registers.iter().any(|line| line.contains("PC")),
        "Renode did not return registers:\n{}",
        tail(&combined, 80)
    );
    let trace_path = layout.execution.trace.then(|| trace.display().to_string());
    if layout.execution.trace {
        ensure!(
            trace.is_file(),
            "Renode did not produce the requested instruction trace"
        );
    }
    let post_transfer_output = combined
        .split_once("SEDS_OTA_TRANSFER_BEGIN")
        .map(|(_, output)| output)
        .unwrap_or(&combined);
    let ota_outcome = unique_ota_outcome(layout, post_transfer_output)?;
    let flash_operations_observed = marker_u64(&combined, "SEDS_FLASH_OPERATIONS");
    let flash_event_trace = marker_csv(&combined, "SEDS_FLASH_EVENT_TRACE");
    if layout.ota.firmware_driven {
        ensure!(
            ota_outcome.is_some(),
            "firmware-driven OTA completed without a configured boot outcome:\n{}",
            tail(&combined, 80)
        );
        ensure!(
            flash_operations_observed.unwrap_or(0) > 0,
            "firmware-driven OTA did not perform an emulated flash operation"
        );
    }
    let mut ota_power_cuts = Vec::new();
    if layout.ota.firmware_driven
        && (layout.ota.power_cuts.every_flash_operation || !layout.ota.power_cuts.events.is_empty())
    {
        let operations =
            flash_operations_observed.context("missing baseline flash operation count")?;
        ensure!(
            flash_event_trace.len() as u64 == operations,
            "flash event trace has {} entries for {operations} operations",
            flash_event_trace.len()
        );
        let cut_operations: Vec<u64> = flash_event_trace
            .iter()
            .enumerate()
            .filter(|(_, event)| {
                layout.ota.power_cuts.every_flash_operation
                    || layout.ota.power_cuts.events.iter().any(|selected| {
                        matches!(
                            (selected, event.as_str()),
                            (crate::layout::FlashEventKind::EraseStart, "erase_start")
                                | (
                                    crate::layout::FlashEventKind::EraseComplete,
                                    "erase_complete"
                                )
                                | (crate::layout::FlashEventKind::ProgramUnit, "program_unit")
                        )
                    })
            })
            .map(|(index, _)| index as u64 + 1)
            .collect();
        ensure!(
            !cut_operations.is_empty(),
            "none of the selected power-cut events occurred during firmware OTA"
        );
        for cut in cut_operations {
            let cut_script = scratch.path().join(format!("power-cut-{cut}.resc"));
            let cut_trace = scratch.path().join(format!("power-cut-{cut}.trace"));
            fs::write(
                &cut_script,
                render_script(
                    layout,
                    &platform,
                    &peripheral_overlay,
                    ExecutionArtifacts {
                        elf: &elf,
                        bootloader_elf: &bootloader_elf,
                        factory: &factory,
                        firmware_image: &firmware_image,
                    },
                    ExecutionScenario {
                        firmware_reset,
                        factory_reset: (factory_msp, factory_pc),
                        trace: &cut_trace,
                        ota: ota_bytes.as_deref(),
                        power_cut_after: Some(cut),
                    },
                ),
            )?;
            let cut_output = run_renode_script(&renode, &cut_script)
                .with_context(|| format!("firmware OTA power cut after flash operation {cut}"))?;
            let post_reboot = cut_output
                .split_once("SEDS_POWER_CUT_REBOOT")
                .map(|(_, output)| output)
                .context("power-cut run did not execute a cold reboot")?;
            let outcome = unique_ota_outcome(layout, post_reboot)?
                .with_context(|| format!("no boot outcome after flash operation {cut}"))?;
            let power_cut_triggered = marker_bool(&cut_output, "SEDS_POWER_CUT_TRIGGERED")
                .context("flash model did not report its power-cut latch")?;
            ensure!(
                power_cut_triggered,
                "flash cut after operation {cut} was not triggered"
            );
            ota_power_cuts.push(OtaPowerCutReport {
                after_flash_operation: cut,
                power_cut_triggered,
                reboot_executed: true,
                outcome,
            });
        }
    }
    Ok(ExecutionReport {
        backend: "renode",
        elf: elf.display().to_string(),
        virtual_time_ms: layout.execution.virtual_time_ms,
        instruction_execution_observed: true,
        firmware_boot_reached: true,
        factory_boot_reached: true,
        register_dump: registers,
        memory_profile,
        trace: trace_path,
        firmware_driven_ota: layout.ota.firmware_driven,
        ota_outcome,
        flash_operations_observed,
        flash_event_trace,
        ota_power_cuts,
    })
}

fn unique_ota_outcome(layout: &BoardLayout, output: &str) -> Result<Option<String>> {
    let matches: Vec<_> = layout
        .ota
        .outcomes
        .iter()
        .filter(|outcome| observed_marker(output, &format!("SEDS_OTA_OUTCOME_{}", outcome.name)))
        .map(|outcome| outcome.name.clone())
        .collect();
    ensure!(
        matches.len() <= 1,
        "OTA run reached conflicting boot outcomes: {}",
        matches.join(", ")
    );
    Ok(matches.into_iter().next())
}

fn run_renode_script(renode: &Path, script: &Path) -> Result<String> {
    let mut child = Command::new(renode)
        .args(["--disable-xwt", "--console", "--execute"])
        .arg(format!("include @{}; quit", script.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting Renode at {}", renode.display()))?;
    // Standalone profiles need the same live console pipe as linked runs.
    // An inherited EOF must not terminate the monitor before the last sample.
    let _stdin_guard = crate::bay::keep_console_stdin_open(&mut child)?;

    let (sender, receiver) = mpsc::channel();
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        readers.push(spawn_output_reader(stdout, sender.clone()));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(spawn_output_reader(stderr, sender.clone()));
    }
    drop(sender);

    let mut combined = String::new();
    let mut execution_fault = false;
    let started = Instant::now();
    let mut next_progress = Duration::from_secs(5);
    eprintln!("[SIM] Renode firmware execution started");
    let status = loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let lower = line.to_ascii_lowercase();
                combined.push_str(&line);
                if lower.contains("cpu abort")
                    || lower.contains("fatal error")
                    || lower.contains("there was an error executing command")
                    || lower.contains("no such command or device")
                    || lower.contains("parameters did not match")
                {
                    execution_fault = true;
                    // Renode emits the command heading before the underlying
                    // exception. Let pipe readers capture that diagnostic
                    // before terminating an otherwise idle monitor.
                    std::thread::sleep(Duration::from_millis(250));
                    let _ = child.kill();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let elapsed = started.elapsed();
                if elapsed >= next_progress {
                    eprintln!(
                        "[SIM] Renode firmware execution running ({}s elapsed)",
                        elapsed.as_secs()
                    );
                    next_progress += Duration::from_secs(5);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
        if let Some(status) = child.try_wait().context("polling Renode")? {
            break status;
        }
    };
    for reader in readers {
        let _ = reader.join();
    }
    combined.extend(receiver.try_iter());
    // Opt-in raw transcript for diagnosing missing/interleaved monitor output.
    // Use a fresh filename for each run; never overwrite an existing log.
    if let Some(path) = std::env::var_os("FIRMWARE_SIM_DIAGNOSTICS_DIR") {
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix("renode-")
            .suffix(".log")
            .tempfile_in(&path)
            .context("creating requested Renode diagnostic log")?;
        file.write_all(combined.as_bytes())
            .context("saving Renode diagnostic log")?;
        let (_, saved) = file.keep().context("retaining Renode diagnostic log")?;
        eprintln!("[SIM] raw Renode transcript: {}", saved.display());
    }
    eprintln!(
        "[SIM] Renode firmware execution finished ({}s elapsed)",
        started.elapsed().as_secs()
    );

    if execution_fault {
        bail!("firmware execution faulted:\n{}", tail(&combined, 80));
    }
    if !status.success() {
        bail!("Renode failed ({}):\n{}", status, tail(&combined, 80));
    }
    let lower = combined.to_ascii_lowercase();
    ensure!(
        !lower.contains("fatal error")
            && !lower.contains("cpu abort")
            && !lower.contains("[error]")
            && !lower.contains("there was an error executing command")
            && !lower.contains("no such command or device")
            && !lower.contains("parameters did not match"),
        "firmware execution faulted:\n{}",
        tail(&combined, 80)
    );
    Ok(combined)
}

fn spawn_output_reader<R>(stream: R, sender: mpsc::Sender<String>) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if sender.send(format!("{line}\n")).is_err() {
                break;
            }
        }
    })
}

fn warn_if_native_executor() {
    if !Path::new("/.dockerenv").exists()
        && env::var("FIRMWARE_SIM_CONTAINER").as_deref() != Ok("1")
    {
        eprintln!(
            "warning: native firmware simulation is unsupported and runs at your own risk; \
             use the published Docker image or build.py test --full for validated results"
        );
    }
}

fn find_renode() -> Result<PathBuf> {
    if let Some(path) = env::var_os("RENODE") {
        return Ok(path.into());
    }
    for path in ["/usr/bin/renode", "/opt/renode/renode"] {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "Renode is required for instruction-level execution; set RENODE or use the simulator Docker image"
    )
}
fn platform_path(layout: &BoardLayout, firmware_root: &Path) -> Result<PathBuf> {
    let descriptor = layout.resolve_mcu_descriptor()?;
    Ok(if descriptor.platform_from_firmware {
        firmware_root.join(&descriptor.platform_file)
    } else {
        simulator_root()
            .join("renode/platforms")
            .join(&descriptor.platform_file)
    })
}

pub(crate) fn materialize_platform(
    layout: &BoardLayout,
    firmware_root: &Path,
    directory: &Path,
) -> Result<PathBuf> {
    let descriptor = layout.resolve_mcu_descriptor()?;
    let source = platform_path(layout, firmware_root)?;
    let mut text = fs::read_to_string(&source)
        .with_context(|| format!("reading platform {}", source.display()))?;
    ensure!(
        text.contains(&format!("cpuType: \"{}\"", descriptor.core_model)),
        "MCU catalog core {} does not match platform {}",
        descriptor.core_model,
        source.display()
    );
    if layout.board.clocks.is_empty() && !layout.board.security.trustzone {
        return Ok(source);
    }
    for clock in &layout.board.clocks {
        let header = format!("{}:", clock.peripheral);
        let start = text
            .lines()
            .enumerate()
            .find(|(_, line)| !line.starts_with(char::is_whitespace) && line.starts_with(&header))
            .map(|(index, _)| index)
            .with_context(|| {
                format!(
                    "clock target {} is not in the MCU platform",
                    clock.peripheral
                )
            })?;
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let frequency = lines[start + 1..]
            .iter()
            .position(|line| !line.is_empty() && !line.starts_with(char::is_whitespace))
            .map(|relative| start + 1 + relative)
            .unwrap_or(lines.len());
        let line = lines[start + 1..frequency]
            .iter()
            .position(|line| line.trim_start().starts_with("frequency:"))
            .map(|relative| start + 1 + relative)
            .with_context(|| {
                format!(
                    "clock target {} has no configurable frequency",
                    clock.peripheral
                )
            })?;
        let indentation = lines[line]
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect::<String>();
        lines[line] = format!("{indentation}frequency: {}", clock.frequency_hz);
        text = format!("{}\n", lines.join("\n"));
    }
    if layout.board.security.trustzone {
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let cpu = lines
            .iter()
            .position(|line| line.starts_with("cpu:"))
            .context("MCU platform has no Cortex-M CPU declaration")?;
        let cpu_end = lines[cpu + 1..]
            .iter()
            .position(|line| !line.is_empty() && !line.starts_with(char::is_whitespace))
            .map(|relative| cpu + 1 + relative)
            .unwrap_or(lines.len());
        ensure!(
            lines[cpu + 1..cpu_end]
                .iter()
                .any(|line| line.contains("cortex-m33")),
            "TrustZone requires a Cortex-M33 platform"
        );
        if !lines[cpu + 1..cpu_end]
            .iter()
            .any(|line| line.trim_start().starts_with("enableTrustZone:"))
        {
            lines.insert(cpu + 2, "    enableTrustZone: true".into());
        }
        text = format!("{}\n", lines.join("\n"));
    }
    let output = directory.join("configured-platform.repl");
    fs::write(&output, text).context("writing configured MCU platform")?;
    Ok(output)
}

pub(crate) fn validate_platform_config(layout: &BoardLayout, firmware_root: &Path) -> Result<()> {
    let scratch = tempfile::tempdir().context("validating configured MCU platform")?;
    materialize_platform(layout, firmware_root, scratch.path()).map(|_| ())
}

fn simulator_root() -> PathBuf {
    env::var_os("FIRMWARE_SIM_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

pub(crate) fn render_peripheral_overlay(layout: &BoardLayout) -> Result<String> {
    let source_root = simulator_root().join("renode/peripherals");
    let flash_model = source_root.join("SedsStm32Flash.cs");
    let mut overlay = format!(
        "flashBacking: Memory.MappedMemory @ sysbus 0x{:08x}\n    size: 0x{:x}\nphysicalFlash: MTD.SedsStm32FlashController @ sysbus 0x{:08x}\n    flash: flashBacking\n    mcu: \"{}\"\n    eraseSize: {}\n    writeAlignment: {}\n    flashBase: 0x{:08x}\n    preinit:\n        include @{}\n",
        layout.memory.flash_base,
        layout.memory.flash_size,
        if layout
            .resolve_mcu_descriptor()?
            .flash_profile
            .starts_with("stm32h7")
        {
            0x52002000u64
        } else {
            0x40022000
        },
        layout.resolve_mcu_descriptor()?.flash_profile,
        layout.memory.erase_size,
        layout.memory.write_alignment,
        layout.memory.flash_base,
        flash_model.display(),
    );
    for (index, region) in layout.memory.ram_regions.iter().enumerate() {
        overlay.push_str(&format!(
            "physicalRam{index}: Memory.MappedMemory @ sysbus 0x{:08x}\n    size: 0x{:x}\n",
            region.base, region.size
        ));
    }
    // Group fanout into a single REPL output attribute. Some supported Renode
    // releases replace repeated updating entries for the same GPIO source.
    for (index, connection) in layout.board.connections.iter().enumerate() {
        if connection.active_low {
            overlay.push_str(&format!(
                "layoutSignalInverter{index}: Miscellaneous.SedsSignalInverter\n    preinit:\n        include @{}\n    Output -> {}\n",
                source_root.join("SedsSignalInverter.cs").display(),
                connection.to,
            ));
        }
    }
    for (index, connection) in layout.board.connections.iter().enumerate() {
        if layout.board.connections[..index]
            .iter()
            .any(|prior| prior.from == connection.from)
        {
            continue;
        }
        let targets = layout
            .board
            .connections
            .iter()
            .enumerate()
            .filter(|(_, wire)| wire.from == connection.from)
            .map(|(target_index, wire)| {
                if wire.active_low {
                    format!("layoutSignalInverter{target_index}@0")
                } else {
                    wire.to.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" | ");
        overlay.push_str(&render_wire(&connection.from, &targets));
    }
    for route in &layout.board.dma_routes {
        overlay.push_str(&render_wire(
            &route.request,
            &format!("{}@{}", route.controller, route.channel),
        ));
    }
    let mut flight_sensor_bus_added = false;
    let mut flight_sensor_faults = None;
    let mut g4_adc12_common_added = false;
    let mut g4_adc345_common_added = false;
    for (index, peripheral) in layout.peripherals.iter().enumerate() {
        let stimulus = if let Some(path) = &peripheral.stimulus_path {
            let fixture = std::path::Path::new(path);
            ensure!(
                matches!(
                    peripheral.model.as_deref(),
                    Some("stm32_adc" | "mcp3564r" | "neo_m9n")
                ) && (fixture.starts_with("/simulation") || fixture.starts_with("/diagnostics"))
                    && !fixture
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    && path.len() <= 240,
                "Sensor stimulus must be a bounded /simulation or /diagnostics fixture path"
            );
            format!("    stimulusPath: {}\n", serde_json::to_string(path)?)
        } else {
            String::new()
        };

        let (model, bus) = match (peripheral.model.as_deref(), peripheral.bus.as_deref()) {
            (None, None) => continue,
            (Some(model), Some(bus)) => (model, bus),
            _ => bail!(
                "peripheral {} must specify model and bus together",
                peripheral.name
            ),
        };
        match (layout.architecture, model, bus) {
            (ArchitectureKind::Stm32g4, "neo_m9n", "spi1") => {
                let position = if let Some(position) = &peripheral.position {
                    position.validate()?;
                    format!(
                        "    latitude: {}\n    longitude: {}\n    altitudeM: {}\n",
                        position.latitude, position.longitude, position.altitude_m
                    )
                } else {
                    String::new()
                };
                overlay.push_str(&format!(
                    "layoutDevice{index}: Sensors.SedsNeoM9N @ spi1\n{position}{stimulus}    failureEvery: {}\n    disconnectAfter: {}\n    preinit:\n        include @{}\n",
                    peripheral.failure_every.unwrap_or(0),
                    peripheral.disconnect_after.unwrap_or(u64::MAX),
                    source_root.join("SedsSpiSensors.cs").display(),
                ));
            }
            (ArchitectureKind::Stm32g4, "ltc2990", address)
                if matches!(address, "i2c2@0x4c" | "i2c2@0x4d") =>
            {
                let address = address.rsplit_once('@').unwrap().1;
                overlay.push_str(&format!(
                    "layoutDevice{index}: Sensors.SedsLtc2990 @ i2c2 {address}\n    samples: \"{}\"\n    failureEvery: {}\n    disconnectAfter: {}\n    preinit:\n        include @{}\n",
                    peripheral.channel_samples.iter().map(u32::to_string).collect::<Vec<_>>().join(","),
                    peripheral.failure_every.unwrap_or(0),
                    peripheral.disconnect_after.unwrap_or(u64::MAX),
                    source_root.join("SedsLtc2990.cs").display()
                ));
            }
            (ArchitectureKind::Stm32h5, "bmi088" | "bmp390", "spi1") => {
                let faults = (peripheral.failure_every, peripheral.disconnect_after);
                ensure!(
                    flight_sensor_faults.is_none() || flight_sensor_faults == Some(faults),
                    "H5 SPI1 flight sensors share one physical bus model and must use identical fault schedules"
                );
                flight_sensor_faults = Some(faults);
                if !flight_sensor_bus_added {
                    overlay.push_str(&format!(
                        "layoutFlightSensors: Sensors.SedsFlightSensorBus @ spi1\n    failureEvery: {}\n    disconnectAfter: {}\n    preinit:\n        include @{}\n",
                        peripheral.failure_every.unwrap_or(0),
                        peripheral.disconnect_after.unwrap_or(u64::MAX),
                        source_root.join("SedsSpiSensors.cs").display()
                    ));
                    flight_sensor_bus_added = true;
                }
            }
            (ArchitectureKind::Stm32u5, "mcp3564r", "spi2") => {
                overlay.push_str(&format!(
                    "layoutDevice{index}: Sensors.SedsMcp3564r @ spi2\n    failureEvery: {}\n    disconnectAfter: {}\n    externalChipSelect: {}\n{stimulus}    preinit:\n        include @{}\n",
                    peripheral.failure_every.unwrap_or(0),
                    peripheral.disconnect_after.unwrap_or(u64::MAX),
                    layout.board.connections.iter().any(|wire| wire.to == format!("layoutDevice{index}@0")),
                    source_root.join("SedsSpiSensors.cs").display(),
                ));
            }
            (ArchitectureKind::Stm32g4, "stm32_adc", "adc1" | "adc2" | "adc3") => {
                let address = match bus {
                    "adc1" => 0x5000_0000_u64,
                    "adc2" => 0x5000_0100_u64,
                    "adc3" => 0x5000_0400_u64,
                    _ => unreachable!(),
                };
                overlay.push_str(&format!(
                    "layoutAdc{index}: Sensors.SedsStm32Adc @ sysbus 0x{address:08x}\n    bits: {}\n    channels: {}\n    samples: \"{}\"\n    noiseLsb: {}\n    failureEvery: {}\n    disconnectAfter: {}\n{stimulus}    preinit:\n        include @{}\n",
                    peripheral.bits.unwrap_or(12), peripheral.channels.unwrap_or(1),
                    peripheral.channel_samples.iter().map(u32::to_string).collect::<Vec<_>>().join(","), peripheral.noise_lsb.unwrap_or(0),
                    peripheral.failure_every.unwrap_or(0), peripheral.disconnect_after.unwrap_or(u64::MAX),
                    source_root.join("SedsStm32Adc.cs").display()
                ));
                if matches!(bus, "adc1" | "adc2") && !g4_adc12_common_added {
                    overlay.push_str(&format!(
                        "layoutAdc12Common: Sensors.SedsStm32Adc @ sysbus 0x50000300\n    preinit:\n        include @{}\n",
                        source_root.join("SedsStm32Adc.cs").display()
                    ));
                    g4_adc12_common_added = true;
                }
                if bus == "adc3" && !g4_adc345_common_added {
                    overlay.push_str(&format!(
                        "layoutAdc345Common: Sensors.SedsStm32Adc @ sysbus 0x50000700\n    preinit:\n        include @{}\n",
                        source_root.join("SedsStm32Adc.cs").display()
                    ));
                    g4_adc345_common_added = true;
                }
            }
            (ArchitectureKind::Stm32h5, "stm32_adc", "adc1") => {
                overlay.push_str(&format!(
                    "layoutAdc{index}: Sensors.SedsStm32Adc @ sysbus 0x42228000\n    bits: {}\n    channels: {}\n    samples: \"{}\"\n    noiseLsb: {}\n    failureEvery: {}\n    disconnectAfter: {}\n{stimulus}    preinit:\n        include @{}\n",
                    peripheral.bits.unwrap_or(12), peripheral.channels.unwrap_or(1),
                    peripheral.channel_samples.iter().map(u32::to_string).collect::<Vec<_>>().join(","), peripheral.noise_lsb.unwrap_or(0),
                    peripheral.failure_every.unwrap_or(0), peripheral.disconnect_after.unwrap_or(u64::MAX),
                    source_root.join("SedsStm32Adc.cs").display()
                ));
            }
            (ArchitectureKind::Stm32u5, "stm32_adc", "adc1" | "adc4") => {
                let address = if bus == "adc1" {
                    0x4202_8000_u64
                } else {
                    0x4602_1000_u64
                };
                overlay.push_str(&format!(
                    "layoutAdc{index}: Sensors.SedsStm32Adc @ sysbus 0x{address:08x}\n    bits: {}\n    channels: {}\n    samples: \"{}\"\n    noiseLsb: {}\n    failureEvery: {}\n    disconnectAfter: {}\n{stimulus}    preinit:\n        include @{}\n",
                    peripheral.bits.unwrap_or(12), peripheral.channels.unwrap_or(1),
                    peripheral.channel_samples.iter().map(u32::to_string).collect::<Vec<_>>().join(","), peripheral.noise_lsb.unwrap_or(0),
                    peripheral.failure_every.unwrap_or(0), peripheral.disconnect_after.unwrap_or(u64::MAX),
                    source_root.join("SedsStm32Adc.cs").display()
                ));
            }
            (
                ArchitectureKind::Stm32h5 | ArchitectureKind::Stm32h7 | ArchitectureKind::Stm32u5,
                "sd_card",
                "sdmmc1",
            ) => {
                let controller = if layout.architecture == ArchitectureKind::Stm32h5 {
                    "sdmmc"
                } else {
                    "sdmmc1"
                };
                overlay.push_str(&format!(
                    "{controller}:\n    CardCapacityBytes: {}\n    FailureEvery: {}\n    DisconnectAfter: {}\n",
                    peripheral.capacity_bytes.unwrap_or(4 * 1024 * 1024),
                    peripheral.failure_every.unwrap_or(0),
                    peripheral.disconnect_after.unwrap_or(u64::MAX)
                ));
                if let Some(filesystem) = &peripheral.filesystem {
                    overlay.push_str(&format!(
                        "    FilesystemFixture: {}\n",
                        serde_json::to_string(filesystem)?
                    ));
                }
            }
            _ => bail!(
                "peripheral {} selects unsupported model/bus {model}/{bus} on {:?}",
                peripheral.name,
                layout.architecture
            ),
        }
    }
    Ok(overlay)
}

fn render_wire(source: &str, target: &str) -> String {
    match source.split_once('.') {
        Some((peripheral, output)) => {
            format!("{peripheral}:\n    {output} -> {target}\n")
        }
        None => format!("{source}:\n    -> {target}\n"),
    }
}

#[derive(Clone, Copy)]
struct ExecutionArtifacts<'a> {
    elf: &'a Path,
    bootloader_elf: &'a Path,
    factory: &'a Path,
    firmware_image: &'a Path,
}

#[derive(Clone, Copy)]
struct ExecutionScenario<'a> {
    firmware_reset: (u32, u32, u32),
    factory_reset: (u32, u32),
    trace: &'a Path,
    ota: Option<&'a [u8]>,
    power_cut_after: Option<u64>,
}

/// Virtual time the DAQ Board (STM32U5) factory flow takes to reach the
/// scheduler from blank persistent storage, where it provisions its recovery
/// identity and reads it back through the strict LaunchCore reader. Measured
/// with factory_boot_ms on DAQ 4dbee80: 95 ms stops in that work, 100 ms
/// reaches `_tx_thread_schedule`.
const DAQ_MEASURED_FACTORY_BOOT_MS: u64 = 100;
/// Five times the measured DAQ boot, as for G4: still flags a boot that hangs.
const U5_FACTORY_BOOT_MS: u64 = 5 * DAQ_MEASURED_FACTORY_BOOT_MS;

/// The factory flow's virtual-time budget: the layout's
/// `execution.factory_boot_ms`, else the architecture default.
///
/// H5 bootloader + application startup includes clock, SD-card absence, and
/// TIM6 timebase initialization. A factory-flashed G4 or U5 board starts with
/// blank persistent storage and provisions it before ThreadX starts; the
/// Valve Board needs 20-40 ms of virtual time for that, so G4 gets 200 ms, and
/// the DAQ Board about 100 ms, so U5 gets 500 ms: 5x margin that still flags
/// a hang. Each default leaves the allocator soak unchanged.
pub(crate) fn factory_boot_ms(layout: &BoardLayout) -> u64 {
    layout.execution.factory_boot_ms.unwrap_or(match layout.architecture {
        ArchitectureKind::Stm32h5 => 1_000,
        ArchitectureKind::Stm32g4 => 200,
        ArchitectureKind::Stm32u5 => U5_FACTORY_BOOT_MS,
        _ => 50,
    })
}

/// One monitor command per probe sample that prints one self-delimited
/// record, `SEDS_PROBE|name|sample|0xVALUE|END`. A separate marker line and
/// value line could be split, merged or lost when Renode's asynchronous log
/// interleaved with the monitor output under host load.
fn framed_probe_command(probe: &crate::layout::MemoryProbe, sample: usize) -> String {
    let bus = "monitor.Machine.SystemBus";
    let address = match probe.address {
        Some(address) => crate::layout::probe_address("", Some(address), probe.byte_offset)
            .expect("validated register address"),
        None => format!(
            "{bus}.GetSymbolAddress({}) + {}",
            serde_json::to_string(&probe.symbol).expect("serialize probe symbol"),
            probe.byte_offset
        ),
    };
    let print = format!(
        "print('SEDS_PROBE|{}|{}|0x%08x|END' % {bus}.{}({address}))",
        probe.name,
        sample,
        probe.bus_read()
    );
    format!(
        "python {}\n",
        serde_json::to_string(&print).expect("serialize probe command")
    )
}

/// Renode log records (`[HH:MM:SS.ffff] [LEVEL] text` through the end of its
/// line) can land anywhere in the console stream, even inside a monitor
/// result. Remove each one with its line break so a record it split rejoins.
fn strip_renode_log_records(output: &str) -> String {
    fn record_len(rest: &str) -> Option<usize> {
        let bytes = rest.as_bytes();
        let shape = b"[dd:dd:dd.";
        if bytes.len() < shape.len() {
            return None;
        }
        for (byte, expected) in bytes.iter().zip(shape) {
            let ok = if *expected == b'd' { byte.is_ascii_digit() } else { byte == expected };
            if !ok {
                return None;
            }
        }
        let mut at = shape.len();
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        let level = rest[at..].strip_prefix("] [")?;
        let letters = level.bytes().take_while(u8::is_ascii_uppercase).count();
        if letters == 0 || !level[letters..].starts_with(']') {
            return None;
        }
        let end = rest.find('\n').map_or(rest.len(), |newline| newline + 1);
        Some(end)
    }
    let mut kept = String::with_capacity(output.len());
    let mut rest = output;
    while let Some(open) = rest.find('[') {
        kept.push_str(&rest[..open]);
        rest = &rest[open..];
        match record_len(rest) {
            Some(len) => rest = &rest[len..],
            None => {
                kept.push('[');
                rest = &rest[1..];
            }
        }
    }
    kept.push_str(rest);
    kept
}

/// Complete framed records by probe name; the first copy of a sample wins.
fn framed_probe_records(
    output: &str,
) -> std::collections::HashMap<String, std::collections::BTreeMap<usize, u32>> {
    let mut records: std::collections::HashMap<String, std::collections::BTreeMap<usize, u32>> =
        std::collections::HashMap::new();
    let stream = strip_renode_log_records(output);
    for chunk in stream.split("SEDS_PROBE|").skip(1) {
        let Some(record) = chunk.split("|END").next().filter(|_| chunk.contains("|END")) else {
            continue;
        };
        let mut fields = record.split('|');
        let (Some(name), Some(sample), Some(value), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(sample), Some(Ok(value))) = (
            sample.parse::<usize>(),
            value.strip_prefix("0x").map(|hex| u32::from_str_radix(hex, 16)),
        ) else {
            continue;
        };
        if name.is_empty() || name.contains(char::is_whitespace) {
            continue;
        }
        records.entry(name.to_string()).or_default().entry(sample).or_insert(value);
    }
    records
}

fn render_script(
    layout: &BoardLayout,
    platform: &Path,
    peripheral_overlay: &Path,
    artifacts: ExecutionArtifacts<'_>,
    scenario: ExecutionScenario<'_>,
) -> String {
    let ExecutionArtifacts {
        elf,
        bootloader_elf,
        factory,
        firmware_image,
    } = artifacts;
    let ExecutionScenario {
        firmware_reset,
        factory_reset,
        trace,
        ota,
        power_cut_after,
    } = scenario;
    let (firmware_msp, firmware_pc, firmware_vtor) = firmware_reset;
    let (factory_msp, factory_pc) = factory_reset;
    let sample_count = layout.execution.sample_count;
    let base_ms = layout.execution.virtual_time_ms / sample_count as u64;
    let remainder_ms = layout.execution.virtual_time_ms % sample_count as u64;
    let mut profile_script = String::new();
    for sample in 0..sample_count {
        let duration_ms = base_ms + u64::from((sample as u64) < remainder_ms);
        profile_script.push_str(&format!(
            "emulation RunFor \"{}s\"\n",
            duration_ms as f64 / 1000.0
        ));
        for probe in &layout.execution.memory_probes {
            profile_script.push_str(&framed_probe_command(probe, sample));
        }
    }
    if let Some(directory) = std::env::var_os("FIRMWARE_SIM_DIAGNOSTICS_DIR") {
        if layout
            .peripherals
            .iter()
            .any(|p| p.model.as_deref() == Some("bmp390"))
        {
            profile_script.push_str("sysbus.spi1.layoutFlightSensors GetAcquisitionState\n");
        }
        if layout
            .peripherals
            .iter()
            .any(|p| p.model.as_deref() == Some("sd_card"))
        {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path =
                PathBuf::from(directory).join(format!("sd-{}-{stamp}.img", std::process::id()));
            let controller = if layout.architecture == ArchitectureKind::Stm32h5 {
                "sdmmc"
            } else {
                "sdmmc1"
            };
            profile_script.push_str(&format!(
                "{controller} SaveCardImage {}\n",
                serde_json::to_string(&path.to_string_lossy())
                    .expect("serializing SD capture path")
            ));
        }
    }
    let factory_ms = factory_boot_ms(layout);
    let factory_seconds = factory_ms as f64 / 1000.0;
    let tracing = if layout.execution.trace {
        format!(
            "cpu CreateExecutionTracing \"seds-execution\" \"{}\" PC true\ncpu LogFunctionNames true true\n",
            trace.display()
        )
    } else {
        String::new()
    };
    let tick_hook = layout
        .execution
        .hal_tick_address
        .map(|address| {
            let step = layout.execution.hal_tick_step;
            format!(
                "set sedsTickHook\n\"\"\"\nbus = machine[\"sysbus\"]\nbus.WriteDoubleWord(0x{address:08x}, (bus.ReadDoubleWord(0x{address:08x}) + {step}) & 0xffffffff)\n\"\"\"\ncpu AddHook `sysbus GetSymbolAddress \"HAL_GetTick\" 0` $sedsTickHook\n"
            )
        })
        .unwrap_or_default();
    let name = layout.name.replace('"', "_");
    let symbol = &layout.execution.boot_success_symbol;
    let factory_symbol = &layout.execution.factory_boot_success_symbol;
    let firmware_fault_hook = "cpu AddHook `sysbus GetSymbolAddress \"HardFault_Handler\" 0` 'self.InfoLog(\"SEDS_FIRMWARE_HARDFAULT\")'\n";
    let factory_fault_hook = "cpu AddHook `sysbus GetSymbolAddress \"HardFault_Handler\" 0` 'self.InfoLog(\"SEDS_FACTORY_HARDFAULT\")'\n";
    let ota_script = render_ota_script(layout, ota, power_cut_after);
    let outcome_hooks = layout
        .ota
        .outcomes
        .iter()
        .map(|outcome| {
            format!(
        "cpu AddHook `sysbus GetSymbolAddress \"{}\" 0` 'self.InfoLog(\"SEDS_OTA_OUTCOME_{}\")'\n",
        outcome.symbol, outcome.name
    )
        })
        .collect::<String>();
    let strict_mmio = if layout.board.strict_mmio {
        "sysbus UnhandledAccessBehaviour ThrowException\n"
    } else {
        ""
    };
    let security = render_security_script(layout);
    let board_initialization = render_board_initialization_script(layout);
    let firmware_reset_macro = format!(
        "macro reset\n\"\"\"\nsysbus LoadSymbolsFrom @{}\nsysbus LoadBinary @{} 0x{:08x}\ncpu SetRegister 13 0x{firmware_msp:08x}\ncpu PC 0x{firmware_pc:08x}\ncpu VectorTableOffset 0x{firmware_vtor:08x}\n\"\"\"\n",
        elf.display(),
        firmware_image.display(),
        layout.memory.flash_base
    );
    let factory_reset_macro = format!(
        "macro reset\n\"\"\"\nsysbus LoadSymbolsFrom @{}\nsysbus LoadSymbolsFrom @{}\nsysbus LoadBinary @{} 0x{:08x}\ncpu SetRegister 13 0x{factory_msp:08x}\ncpu PC 0x{factory_pc:08x}\ncpu VectorTableOffset 0x{:08x}\n\"\"\"\n",
        elf.display(),
        bootloader_elf.display(),
        firmware_image.display(),
        layout.memory.flash_base,
        layout.memory.flash_base
    );
    format!(
        "mach create \"{}_firmware\"\nmachine LoadPlatformDescription @{}\nmachine LoadPlatformDescription @{}\n{}{}{}sysbus LoadSymbolsFrom @{}\nsysbus LoadBinary @{} {}\nphysicalFlash EndHostLoading\n{}{}cpu SetRegister 13 0x{:08x}\ncpu PC 0x{:08x}\ncpu VectorTableOffset 0x{:08x}\ncpu AddHook `sysbus GetSymbolAddress \"{}\"` 'self.InfoLog(\"SEDS_FIRMWARE_BOOT_REACHED\")'\n{}{}{}{}echo \"SEDS_REG FIRMWARE_PC\"\ncpu PC\necho \"SEDS_REG FIRMWARE_SP\"\ncpu GetRegister 13\necho \"SEDS_REG FIRMWARE_LR\"\ncpu GetRegister 14\nmach clear\nmach create \"{}_factory\"\nmachine LoadPlatformDescription @{}\nmachine LoadPlatformDescription @{}\n{}{}{}sysbus LoadSymbolsFrom @{}\nsysbus LoadSymbolsFrom @{}\nsysbus LoadBinary @{} {}\nphysicalFlash EndHostLoading\n{}{}cpu SetRegister 13 0x{:08x}\ncpu PC 0x{:08x}\ncpu AddHook `sysbus GetSymbolAddress \"{}\" 0` 'self.InfoLog(\"SEDS_FACTORY_BOOT_REACHED\")'\n{}{}{}emulation RunFor \"{}s\"\n{}echo \"SEDS_FLASH_OPERATIONS\"\nphysicalFlash GetOperationCount\necho \"SEDS_FLASH_EVENT_TRACE\"\nphysicalFlash GetOperationTrace\necho \"SEDS_REG FACTORY_PC\"\ncpu PC\necho \"SEDS_REG FACTORY_SP\"\ncpu GetRegister 13\necho \"SEDS_REG FACTORY_LR\"\ncpu GetRegister 14\necho \"SEDS_EXECUTION_COMPLETE\"\n",
        name,
        platform.display(),
        peripheral_overlay.display(),
        strict_mmio,
        security,
        board_initialization,
        elf.display(),
        firmware_image.display(),
        layout.memory.flash_base,
        firmware_reset_macro,
        crate::elf::dfu_handoff_script(layout),
        firmware_msp,
        firmware_pc,
        firmware_vtor,
        symbol,
        firmware_fault_hook,
        tick_hook,
        tracing,
        profile_script,
        name,
        platform.display(),
        peripheral_overlay.display(),
        strict_mmio,
        security,
        board_initialization,
        elf.display(),
        bootloader_elf.display(),
        factory.display(),
        layout.memory.flash_base,
        factory_reset_macro,
        crate::elf::dfu_handoff_script(layout),
        factory_msp,
        factory_pc,
        factory_symbol,
        factory_fault_hook,
        tick_hook,
        outcome_hooks,
        factory_seconds,
        ota_script
    )
}

pub(crate) fn render_board_initialization_script(layout: &BoardLayout) -> String {
    let mut script: String = layout
        .board
        .pins
        .iter()
        .map(|pin| match pin.initial {
            crate::layout::PinState::Low => format!("{} DrivePin {} false\n", pin.gpio, pin.pin),
            crate::layout::PinState::High => format!("{} DrivePin {} true\n", pin.gpio, pin.pin),
            crate::layout::PinState::Floating => format!("{} ReleasePin {}\n", pin.gpio, pin.pin),
        })
        .collect();
    let acknowledged = if layout.execution.can_acknowledged {
        "true"
    } else {
        "false"
    };
    match layout.architecture {
        ArchitectureKind::Stm32g4 => script.push_str(&format!(
            "fdcan1 Acknowledged {acknowledged}\nfdcan2 Acknowledged {acknowledged}\n"
        )),
        ArchitectureKind::Stm32h5 | ArchitectureKind::Stm32u5 => {
            script.push_str(&format!("fdcan1 Acknowledged {acknowledged}\n"))
        }
        ArchitectureKind::Stm32 | ArchitectureKind::Stm32h7 => {}
    }
    script
}

pub(crate) fn non_secure_regions(layout: &BoardLayout) -> Vec<(u64, u64)> {
    let mut physical = vec![(
        layout.memory.flash_base,
        layout.memory.flash_base + layout.memory.flash_size,
    )];
    physical.extend(
        layout
            .memory
            .ram_regions
            .iter()
            .map(|region| (region.base, region.base + region.size)),
    );
    let secure = &layout.board.security.secure_regions;
    let mut result = Vec::new();
    for (start, end) in physical {
        let mut cursor = start;
        let mut inside = secure
            .iter()
            .filter(|region| region.base >= start && region.base < end)
            .collect::<Vec<_>>();
        inside.sort_by_key(|region| region.base);
        for region in inside {
            if cursor < region.base {
                result.push((cursor, region.base));
            }
            cursor = cursor.max(region.base + region.size);
        }
        if cursor < end {
            result.push((cursor, end));
        }
    }
    result
}

fn render_security_script(layout: &BoardLayout) -> String {
    if layout.board.security.secure_regions.is_empty() {
        return String::new();
    }
    let mut script = String::new();
    for (index, (base, end)) in non_secure_regions(layout).iter().enumerate() {
        script.push_str(&format!(
            "cpu SAURegionNumber {index}\ncpu SAURegionBaseAddress 0x{base:08x}\ncpu SAURegionLimitAddress 0x{:08x}\n",
            (end - 1) | 1
        ));
    }
    script.push_str("cpu SAUControl 1\n");
    script
}

fn render_ota_script(
    layout: &BoardLayout,
    ota: Option<&[u8]>,
    power_cut_after: Option<u64>,
) -> String {
    if !layout.ota.firmware_driven {
        return String::new();
    }
    let transport = layout
        .ota
        .transport
        .as_ref()
        .expect("validated OTA transport");
    let payload = ota.expect("validated OTA artifact");
    let mut script = format!(
        "emulation RunFor \"{}s\"\necho \"SEDS_OTA_TRANSFER_BEGIN\"\n",
        layout.ota.start_after_ms as f64 / 1000.0
    );
    if let Some(operation) = power_cut_after {
        script.push_str(&format!("physicalFlash ArmPowerCut {operation}\n"));
    }
    match transport.kind {
        crate::layout::OtaTransportKind::Uart => {
            for chunk in payload.chunks(layout.ota.chunk_size) {
                for byte in chunk {
                    script.push_str(&format!(
                        "{} WriteChar 0x{:02x}\n",
                        transport.peripheral, byte
                    ));
                }
                script.push_str(&format!(
                    "emulation RunFor \"{}s\"\n",
                    (layout.ota.inter_byte_us * chunk.len() as u64) as f64 / 1_000_000.0
                ));
            }
        }
        crate::layout::OtaTransportKind::Can => {
            let id = transport.can_id.expect("validated CAN identifier");
            let mtu = transport.mtu.unwrap_or(64);
            for frame in payload.chunks(mtu) {
                let bytes = frame
                    .iter()
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                script.push_str(&format!(
                    "python \"from Antmicro.Renode.Core.CAN import CANMessageFrame; monitor.Machine['sysbus.{}'].OnFrameReceived(CANMessageFrame(0x{id:x}, System.Array[System.Byte]([{bytes}])))\"\n",
                    transport.peripheral
                ));
                script.push_str(&format!(
                    "emulation RunFor \"{}s\"\n",
                    (layout.ota.inter_byte_us * frame.len() as u64) as f64 / 1_000_000.0
                ));
            }
        }
        crate::layout::OtaTransportKind::Usb => {
            let endpoint = transport.endpoint.unwrap_or(1);
            for packet in payload.chunks(layout.ota.chunk_size) {
                let bytes = packet
                    .iter()
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                script.push_str(&format!(
                    "python \"monitor.Machine['sysbus.{}'].InjectPacket(System.Array[System.Byte]([{bytes}]), {endpoint})\"\n",
                    transport.peripheral
                ));
                script.push_str(&format!(
                    "emulation RunFor \"{}s\"\n",
                    (layout.ota.inter_byte_us * packet.len() as u64) as f64 / 1_000_000.0
                ));
            }
        }
        crate::layout::OtaTransportKind::Sdmmc => {
            script.push_str(&format!(
                "python \"monitor.Machine['sysbus.{}'].BeginCardImage()\"\n",
                transport.peripheral
            ));
            for chunk in payload.chunks(layout.ota.chunk_size) {
                let bytes = chunk
                    .iter()
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                script.push_str(&format!(
                    "python \"monitor.Machine['sysbus.{}'].AppendCardBytes(System.Array[System.Byte]([{bytes}]))\"\n",
                    transport.peripheral
                ));
            }
            script.push_str(&format!(
                "python \"monitor.Machine['sysbus.{}'].MountCardImage()\"\n",
                transport.peripheral
            ));
        }
    }
    script.push_str(&format!(
        "emulation RunFor \"{}s\"\n",
        layout.ota.power_cuts.reboot_time_ms as f64 / 1000.0
    ));
    if power_cut_after.is_some() {
        script.push_str(&format!(
            "echo \"SEDS_POWER_CUT_TRIGGERED\"\nphysicalFlash GetPowerCutTriggered\necho \"SEDS_POWER_CUT_REBOOT\"\npython \"[(e.Peripheral.Reset() if hasattr(e.Peripheral, 'Reset') else None) for e in monitor.Machine.GetRegisteredPeripherals() if e.Name not in ('sysbus', 'flashBacking')]\"\nphysicalFlash DisarmPowerCut\ncpu SetRegister 13 `sysbus ReadDoubleWord 0x{:08x}`\ncpu PC `sysbus ReadDoubleWord 0x{:08x}`\nemulation RunFor \"{}s\"\n",
            layout.memory.flash_base,
            layout.memory.flash_base + 4,
            layout.ota.power_cuts.reboot_time_ms as f64 / 1000.0
        ));
    }
    script
}

fn parse_memory_profile(layout: &BoardLayout, output: &str) -> Result<Vec<MemoryProbeReport>> {
    let lines: Vec<_> = output.lines().collect();
    let framed = framed_probe_records(output);
    let mut reports = Vec::new();
    for probe in &layout.execution.memory_probes {
        let prefix = format!("SEDS_PROBE {} ", probe.name);
        let mut indexed = Vec::new();
        if let Some(samples) = framed.get(&probe.name) {
            indexed.extend(samples.iter().map(|(sample, value)| (*sample, *value)));
        }
        // Legacy two-line markers (echo, then the bus read on a later line).
        for (index, line) in lines.iter().enumerate().filter(|_| !framed.contains_key(&probe.name)) {
            let Some(marker_start) = line.find(&prefix) else {
                continue;
            };
            let marker = &line[marker_start..];
            let sample_text = marker[prefix.len()..].trim_start();
            let sample_digits = sample_text
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            let sample: usize = sample_digits
                .parse()
                .with_context(|| format!("parsing probe marker {marker}"))?;
            let value = lines[index + 1..]
                .iter()
                .take_while(|line| !line.contains("SEDS_PROBE "))
                .map(|line| line.trim())
                .find_map(|line| {
                    // Renode and Docker can coalesce an asynchronous log
                    // prefix with a monitor result on the same line. Accept
                    // the first complete hexadecimal token instead of
                    // requiring the value to begin at column zero.
                    line.split_whitespace().find_map(|token| {
                        let token = token
                            .trim_matches(|c: char| !c.is_ascii_hexdigit() && c != 'x' && c != 'X');
                        let hex = token
                            .strip_prefix("0x")
                            .or_else(|| token.strip_prefix("0X"))?;
                        (!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
                            .then_some(hex)
                    })
                })
                .context("memory probe value is missing")?;
            indexed.push((sample, u32::from_str_radix(value, 16)?));
        }
        indexed.sort_unstable_by_key(|(sample, _)| *sample);
        ensure!(
            indexed.len() == layout.execution.sample_count,
            "probe {} returned {} of {} samples",
            probe.name,
            indexed.len(),
            layout.execution.sample_count
        );
        let samples: Vec<u32> = indexed.into_iter().map(|(_, value)| value).collect();
        // Samples before the declared warm-up boundary can contain reset-time
        // sentinel values (commonly zero) before ThreadX creates its pools.
        // Thresholds qualify steady-state firmware, just like end-drop does.
        let mut qualified_samples = &samples[layout.execution.memory_probe_warmup_samples..];
        if probe.ignore_leading_zeroes {
            let first_initialized = qualified_samples
                .iter()
                .position(|value| *value != 0)
                .with_context(|| {
                    format!("probe {} never produced an initialized value", probe.name)
                })?;
            qualified_samples = &qualified_samples[first_initialized..];
        }
        let minimum_observed = *qualified_samples
            .iter()
            .min()
            .context("empty probe samples")?;
        let maximum_observed = *qualified_samples
            .iter()
            .max()
            .context("empty probe samples")?;
        let end_drop = sustained_end_drop(qualified_samples);
        validate_counter_progress(&probe.name, qualified_samples, probe.minimum_interval_gain)?;
        if let Some(minimum) = probe.minimum {
            ensure!(
                minimum_observed >= minimum,
                "probe {} fell below {}: {:?}",
                probe.name,
                minimum,
                samples
            );
        }
        if let Some(maximum) = probe.maximum {
            ensure!(
                maximum_observed <= maximum,
                "probe {} exceeded {}: {:?}",
                probe.name,
                maximum,
                samples
            );
        }
        if let Some(max_end_drop) = probe.max_end_drop {
            ensure!(
                end_drop <= i64::from(max_end_drop),
                "probe {} sustained a {} byte lower steady-state floor: {:?}",
                probe.name,
                end_drop,
                samples
            );
        }
        reports.push(MemoryProbeReport {
            name: probe.name.clone(),
            symbol: probe.symbol.clone(),
            address: probe.address,
            byte_offset: probe.byte_offset,
            samples,
            minimum_observed,
            maximum_observed,
            end_drop,
        });
    }
    Ok(reports)
}

/// Compare the low-water floors in the first and second halves of the
/// qualified sample window. Pools naturally oscillate as periodic work owns
/// temporary allocations, so comparing two arbitrary endpoints produces
/// false leak reports. A real leak instead lowers the sustained floor in the
/// later half of the run.
pub(crate) fn validate_counter_progress(
    name: &str,
    samples: &[u32],
    minimum: Option<u32>,
) -> Result<()> {
    if let Some(minimum) = minimum {
        ensure!(
            samples.len() >= 2,
            "probe {name} needs at least two qualified samples to check progress"
        );
        for (interval, pair) in samples.windows(2).enumerate() {
            let gain = pair[1].wrapping_sub(pair[0]);
            ensure!(
                gain >= minimum && gain <= i32::MAX as u32,
                "probe {name} stalled or reset at interval {interval}: {} -> {} (required gain {minimum})",
                pair[0],
                pair[1]
            );
        }
    }
    Ok(())
}

pub(crate) fn sustained_end_drop(samples: &[u32]) -> i64 {
    if samples.len() < 2 {
        return 0;
    }
    let midpoint = samples.len() / 2;
    let early_floor = samples[..midpoint].iter().copied().min().unwrap();
    let late_floor = samples[midpoint..].iter().copied().min().unwrap();
    let early_ceiling = samples[..midpoint].iter().copied().max().unwrap();
    let late_ceiling = samples[midpoint..].iter().copied().max().unwrap();
    // A bounded in-flight buffer can lower a sampled floor and later release
    // all its memory. Call a loss sustained only when the entire free-memory
    // envelope shifts downward. Absolute minimum/allocation-fault guards are
    // checked separately, so a recovered transient cannot hide exhaustion.
    let floor_drop = i64::from(early_floor) - i64::from(late_floor);
    let ceiling_drop = i64::from(early_ceiling) - i64::from(late_ceiling);
    floor_drop.min(ceiling_drop).max(0)
}
fn marker_lines(output: &str) -> Vec<String> {
    let lines: Vec<_> = output.lines().collect();
    let mut result = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().starts_with("SEDS_REG ") {
            result.push(line.trim().to_string());
            if let Some(value) = lines.get(index + 1) {
                result.push(value.trim().to_string());
            }
        }
    }
    result
}
fn observed_marker(output: &str, marker: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim();
        line == marker || (line.ends_with(marker) && line.contains("[INFO]"))
    })
}

fn observed_marker_after(output: &str, preceding: &str, marker: &str) -> bool {
    let mut preceding_seen = false;
    for line in output.lines().map(str::trim) {
        let matches =
            |wanted: &str| line == wanted || (line.ends_with(wanted) && line.contains("[INFO]"));
        if matches(preceding) {
            preceding_seen = true;
        } else if preceding_seen && matches(marker) {
            return true;
        }
    }
    false
}
fn marker_u64(output: &str, marker: &str) -> Option<u64> {
    let lines: Vec<_> = output.lines().collect();
    let index = lines.iter().position(|line| line.trim() == marker)?;
    lines[index + 1..].iter().find_map(|line| {
        let value = line.trim();
        value
            .strip_prefix("0x")
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .or_else(|| value.parse().ok())
    })
}
fn marker_bool(output: &str, marker: &str) -> Option<bool> {
    let lines: Vec<_> = output.lines().collect();
    let index = lines.iter().position(|line| line.trim() == marker)?;
    lines[index + 1..]
        .iter()
        .find_map(|line| match line.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
}
fn marker_csv(output: &str, marker: &str) -> Vec<String> {
    let lines: Vec<_> = output.lines().collect();
    let Some(index) = lines.iter().position(|line| line.trim() == marker) else {
        return Vec::new();
    };
    lines[index + 1..]
        .iter()
        .map(|line| line.trim().trim_matches('"'))
        .find(|line| {
            !line.is_empty()
                && line
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_' || c == ',')
        })
        .map(|line| line.split(',').map(str::to_owned).collect())
        .unwrap_or_default()
}
fn tail(value: &str, count: usize) -> String {
    value
        .lines()
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::{factory_boot_ms, DAQ_MEASURED_FACTORY_BOOT_MS, U5_FACTORY_BOOT_MS};
    use super::{
        marker_csv, marker_u64, materialize_platform, observed_marker_after, parse_memory_profile,
        render_board_initialization_script, render_ota_script, render_peripheral_overlay,
        render_script, render_security_script, sustained_end_drop, ExecutionArtifacts,
        ExecutionScenario,
    };
    use crate::{
        core::ArchitectureKind,
        layout::{BoardLayout, MemoryProbe},
    };

    fn layout(architecture: &str, peripherals: &str) -> BoardLayout {
        let mcu = match architecture {
            "stm32g4" => "stm32g491",
            "stm32h5" => "stm32h523",
            "stm32u5" => "stm32u585",
            _ => unreachable!(),
        };
        serde_json::from_str(&format!(
            r#"{{
                "name":"test",
                "architecture":"{architecture}",
                "mcu":"{mcu}",
                "memory":{{
                    "flash_base":134217728,"flash_size":524288,
                    "ram_regions":[{{"name":"sram","base":536870912,"size":114688}}],
                    "bootloader_size":16384,"slot_a_base":134234112,
                    "slot_a_size":475136,"erase_size":2048,
                    "write_alignment":8,"sedsnet_pool":4096
                }},
                "artifacts":{{
                    "elf":"fw.elf","bootloader_elf":"boot.elf",
                    "firmware":"fw.bin","bootloader":"boot.bin",
                    "factory":"factory.bin"
                }},
                "peripherals":{peripherals}
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn missing_ack_proof_requires_joint_controller_error_and_rejects_zero_fault() {
        let mut board = layout("stm32g4", "[]");
        board.execution.can_acknowledged = false;
        board.execution.sample_count = 2;
        super::add_unacknowledged_can_probes(&mut board).unwrap();
        let count = board.execution.memory_probes.len();
        super::add_unacknowledged_can_probes(&mut board).unwrap();
        assert_eq!(board.execution.memory_probes.len(), count);
        for (tec, psr, expected) in [
            ([0, 0], [3, 3], false),
            ([8, 0], [0, 3], false),
            ([8, 0], [3, 0], true),
        ] {
            let mut output = String::new();
            for probe in &board.execution.memory_probes {
                let values = if probe.name.ends_with("fdcan2_tec") {
                    tec
                } else if probe.name.ends_with("fdcan2_psr") {
                    psr
                } else {
                    [0, 0]
                };
                for (sample, value) in values.iter().enumerate() {
                    output.push_str(&format!(
                        "SEDS_PROBE {} {}\n0x{:08x}\n",
                        probe.name, sample, value
                    ));
                }
            }
            let reports = parse_memory_profile(&board, &output).unwrap();
            assert_eq!(
                super::validate_unacknowledged_can_fault(&board, &reports).is_ok(),
                expected
            );
        }
        board.execution.memory_probes[0].address = Some(0x2000_0000);
        assert!(super::add_unacknowledged_can_probes(&mut board).is_err());
    }

    #[test]
    fn h7_overlay_uses_h7_flash_register_base_and_exact_ram_banks() {
        for d in crate::core::mcu_catalog()
            .iter()
            .filter(|d| d.architecture == ArchitectureKind::Stm32h7)
        {
            let mut board = layout("stm32g4", "[]");
            board.architecture = ArchitectureKind::Stm32h7;
            board.mcu = crate::core::McuKind::new(&d.name);
            board.memory.flash_size = d.flash_size;
            board.memory.erase_size = d.erase_size;
            board.memory.write_alignment = d.write_alignment;
            board.memory.ram_regions = d.ram_regions.clone();
            let overlay = render_peripheral_overlay(&board).unwrap();
            assert!(overlay.contains("SedsStm32FlashController @ sysbus 0x52002000"));
            assert!(overlay.contains(&format!("mcu: \"{}\"", d.flash_profile)));
            for bank in &d.ram_regions {
                assert!(overlay.contains(&format!("@ sysbus 0x{:08x}", bank.base)));
            }
        }
    }

    #[test]
    fn overlay_contains_only_layout_selected_g4_devices() {
        let board = layout(
            "stm32g4",
            r#"[
                {"type":"gps","name":"gps","model":"neo_m9n","bus":"spi1"},
                {"type":"adc","name":"rail","model":"ltc2990","bus":"i2c2@0x4c"}
            ]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("flashBacking: Memory.MappedMemory @ sysbus 0x08000000"));
        assert!(overlay.contains("physicalFlash: MTD.SedsStm32FlashController"));
        assert!(include_str!("../renode/peripherals/SedsStm32Flash.cs")
            .contains("mcu == \"stm32g4\" && flash.Size / eraseSize > 128"));
        assert!(overlay.contains("physicalRam0: Memory.MappedMemory @ sysbus 0x20000000"));
        assert!(overlay.contains("size: 0x1c000"));
        assert!(overlay.contains("SedsNeoM9N @ spi1"));
        assert!(overlay.contains("SedsLtc2990 @ i2c2 0x4c"));
        assert!(!overlay.contains("SedsFlightSensorBus"));
        assert!(!overlay.contains("SedsStm32Adc"));
    }

    #[test]
    fn isolated_can_configuration_disables_ack_on_each_physical_controller() {
        let mut g4 = layout("stm32g4", "[]");
        g4.execution.can_acknowledged = false;
        let g4_script = render_board_initialization_script(&g4);
        assert!(g4_script.contains("fdcan1 Acknowledged false"));
        assert!(g4_script.contains("fdcan2 Acknowledged false"));

        let mut h5 = layout("stm32h5", "[]");
        h5.execution.can_acknowledged = false;
        let h5_script = render_board_initialization_script(&h5);
        assert!(h5_script.contains("fdcan1 Acknowledged false"));
        assert!(!h5_script.contains("fdcan2"));
        let h5_model = include_str!("../renode/peripherals/SedsStm32H5Fdcan.cs");
        assert!(h5_model.contains("SimulatedUnacknowledgedSlots = 1u"));
        assert!(h5_model.contains("free == 0 ? 1u << 21"));
    }

    #[test]
    fn h5_sensor_declarations_share_one_physical_spi_model() {
        let board = layout(
            "stm32h5",
            r#"[
                {"type":"imu","name":"imu","model":"bmi088","bus":"spi1"},
                {"type":"barometer","name":"baro","model":"bmp390","bus":"spi1"}
            ]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert_eq!(overlay.matches("SedsFlightSensorBus @ spi1").count(), 1);
    }

    #[test]
    fn u5_external_loadcell_adc_uses_spi_wire_model() {
        let mut board = layout(
            "stm32u5",
            r#"[{"type":"adc","name":"loadcell","model":"mcp3564r","bus":"spi2","bits":24,"channel_samples":[1048576]}]"#,
        );
        board
            .board
            .connections
            .push(crate::layout::ConnectionConfig {
                from: "gpio.28".into(),
                to: "layoutDevice0@0".into(),
                active_low: false,
            });
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("SedsMcp3564r @ spi2"));
        assert!(overlay.contains("externalChipSelect: true"));
        assert!(overlay.contains("28 -> layoutDevice0@0"));
        assert!(include_str!("../renode/peripherals/SedsSpiSensors.cs")
            .contains("public sealed class SedsMcp3564r"));
        assert!(
            include_str!("../renode/peripherals/SedsStm32Adc.cs").contains("value &= ~(1u << 2)")
        );
    }

    #[test]
    fn shared_h5_sensor_bus_rejects_conflicting_fault_schedules() {
        let board = layout(
            "stm32h5",
            r#"[
                {"type":"imu","name":"imu","model":"bmi088","bus":"spi1","failure_every":3},
                {"type":"barometer","name":"baro","model":"bmp390","bus":"spi1","failure_every":4}
            ]"#,
        );
        assert!(render_peripheral_overlay(&board).is_err());
    }

    #[test]
    fn gps_overlay_uses_explicit_site_and_keeps_legacy_default() {
        let board = layout(
            "stm32g4",
            r#"[{"type":"gps","name":"gps","model":"neo_m9n","bus":"spi1",
            "position":{"latitude":31.758,"longitude":-102.046,"altitude_m":890.016}}]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(
            overlay.contains("latitude: 31.758\n    longitude: -102.046\n    altitudeM: 890.016\n")
        );
        let board = layout(
            "stm32g4",
            r#"[{"type":"gps","name":"gps","model":"neo_m9n","bus":"spi1"}]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(!overlay.contains("latitude:"));
    }

    #[test]
    fn gps_fix_stimulus_is_opt_in_and_confined_to_fixture_mounts() {
        let mut board = layout(
            "stm32g4",
            r#"[{"type":"gps","name":"gps","model":"neo_m9n","bus":"spi1"}]"#,
        );
        assert!(!render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath:"));
        board.peripherals[0].stimulus_path = Some("/diagnostics/gps.fix".into());
        assert!(render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath: \"/diagnostics/gps.fix\""));
        board.peripherals[0].stimulus_path = Some("/etc/gps.fix".into());
        assert!(render_peripheral_overlay(&board).is_err());
    }

    #[test]
    fn invalid_architecture_bus_combination_is_rejected() {
        let board = layout(
            "stm32h5",
            r#"[{"type":"gps","name":"gps","model":"neo_m9n","bus":"spi1"}]"#,
        );
        assert!(render_peripheral_overlay(&board).is_err());
    }

    #[test]
    fn external_spi_adc_passes_only_explicit_fixture_path() {
        let mut board = layout(
            "stm32u5",
            r#"[{"type":"adc","name":"loadcell","model":"mcp3564r","bus":"spi2","bits":24}]"#,
        );
        assert!(!render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath:"));
        board.peripherals[0].stimulus_path = Some("/diagnostics/sequence/loadcell.raw".into());
        assert!(render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath: \"/diagnostics/sequence/loadcell.raw\""));
    }

    #[test]
    fn adc_stimulus_is_opt_in_and_confined_to_simulator_fixture_mounts() {
        let mut board = layout(
            "stm32g4",
            r#"[{"type":"adc","name":"pressure","model":"stm32_adc","bus":"adc3","bits":12,"channels":1,"channel_samples":[0]}]"#,
        );
        assert!(!render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath:"));
        board.peripherals[0].stimulus_path = Some("/diagnostics/sequence/pressure.raw".into());
        assert!(render_peripheral_overlay(&board)
            .unwrap()
            .contains("stimulusPath: \"/diagnostics/sequence/pressure.raw\""));
        for path in [
            "/etc/private",
            "relative.raw",
            "/diagnostics/../private",
            "/diagnostics-too/fixture",
        ] {
            board.peripherals[0].stimulus_path = Some(path.into());
            assert!(render_peripheral_overlay(&board).is_err(), "{path}");
        }
        board.peripherals[0].stimulus_path = Some("/simulation/pressure.raw".into());
        board.peripherals[0].model = Some("ltc2990".into());
        assert!(render_peripheral_overlay(&board).is_err());
    }

    #[test]
    fn g4_adc_instances_have_independent_register_maps() {
        let board = layout(
            "stm32g4",
            r#"[
                {"type":"adc","name":"adc1","model":"stm32_adc","bus":"adc1"},
                {"type":"adc","name":"adc2","model":"stm32_adc","bus":"adc2"},
                {"type":"adc","name":"adc3","model":"stm32_adc","bus":"adc3"}
            ]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("sysbus 0x50000000"));
        assert!(overlay.contains("sysbus 0x50000100"));
        assert!(overlay.contains("sysbus 0x50000400"));
        assert_eq!(overlay.matches("layoutAdc12Common").count(), 1);
        assert_eq!(overlay.matches("layoutAdc345Common").count(), 1);
    }

    #[test]
    fn u5_adc_instances_are_selected_by_layout() {
        let board = layout(
            "stm32u5",
            r#"[
                {"type":"adc","name":"adc1","model":"stm32_adc","bus":"adc1"},
                {"type":"adc","name":"adc4","model":"stm32_adc","bus":"adc4"}
            ]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("sysbus 0x42028000"));
        assert!(overlay.contains("sysbus 0x46021000"));
    }

    #[test]
    fn u5_sd_card_is_selected_by_layout() {
        let board = layout(
            "stm32u5",
            r#"[{"type":"storage","name":"sd","model":"sd_card","bus":"sdmmc1"}]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("sdmmc1:"));
    }

    #[test]
    fn prepared_large_sd_fixture_is_explicit_in_the_generated_platform() {
        let board = layout(
            "stm32h5",
            r#"[{"type":"storage","name":"sd","model":"sd_card","bus":"sdmmc1","capacity_bytes":68719476736,"filesystem":"fat32:SEDSDAQ.ID"}]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("CardCapacityBytes: 68719476736"));
        assert!(overlay.contains("FilesystemFixture: \"fat32:SEDSDAQ.ID\""));
        let blank = render_peripheral_overlay(&layout(
            "stm32h5",
            r#"[{"type":"storage","name":"sd","model":"sd_card","bus":"sdmmc1"}]"#,
        ))
        .unwrap();
        assert!(!blank.contains("FilesystemFixture:"));
    }

    #[test]
    fn h5_sd_card_maps_logical_bus_to_platform_controller() {
        let board = layout(
            "stm32h5",
            r#"[{"type":"storage","name":"sd","model":"sd_card","bus":"sdmmc1"}]"#,
        );
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("sdmmc:"));
        assert!(!overlay.contains("sdmmc1:"));
        assert!(overlay.contains("FailureEvery: 0"));
    }

    #[test]
    fn factory_boot_uses_binary_vectors_and_symbol_only_elf_loading() {
        let mut board = layout("stm32g4", "[]");
        board.execution.trace = true;
        let script = render_script(
            &board,
            std::path::Path::new("platform.repl"),
            std::path::Path::new("overlay.repl"),
            ExecutionArtifacts {
                elf: std::path::Path::new("firmware.elf"),
                bootloader_elf: std::path::Path::new("bootloader.elf"),
                factory: std::path::Path::new("factory.bin"),
                firmware_image: std::path::Path::new("firmware-flash.bin"),
            },
            ExecutionScenario {
                firmware_reset: (0x2001_bff0, 0x0800_4001, 0x0800_4200),
                factory_reset: (0x2001_c000, 0x0800_0001),
                trace: std::path::Path::new("trace.bin"),
                ota: None,
                power_cut_after: None,
            },
        );
        let firmware = script.split("_firmware\"").nth(1).unwrap();
        assert!(firmware.contains("cpu SetRegister 13 0x2001bff0"));
        assert!(firmware.contains("cpu PC 0x08004001"));
        assert!(firmware.contains("cpu VectorTableOffset 0x08004200"));
        assert!(firmware
            .contains("cpu CreateExecutionTracing \"seds-execution\" \"trace.bin\" PC true"));
        assert!(firmware.contains("cpu LogFunctionNames true true"));
        assert!(script.contains("cpu GetRegister 14\nmach clear\nmach create \"test_factory\""));
        let factory = script.split("_factory\"").nth(1).unwrap();
        assert!(factory.contains("LoadSymbolsFrom @firmware.elf"));
        assert!(factory.contains("LoadSymbolsFrom @bootloader.elf"));
        assert!(factory.contains("sysbus LoadBinary @factory.bin 134217728"));
        assert!(factory.contains("macro reset\n\"\"\"\nsysbus LoadSymbolsFrom @firmware.elf"));
        assert!(factory.contains("sysbus LoadBinary @firmware-flash.bin 0x08000000"));
        assert!(factory.contains("cpu SetRegister 13 0x2001c000"));
        assert!(factory.contains("cpu PC 0x08000001"));
    }

    #[test]
    fn layout_sets_the_factory_boot_budget_and_architectures_keep_their_defaults() {
        assert_eq!(factory_boot_ms(&layout("stm32h5", "[]")), 1_000);
        assert_eq!(factory_boot_ms(&layout("stm32g4", "[]")), 200);
        let mut board = layout("stm32u5", "[]");
        assert_eq!(factory_boot_ms(&board), U5_FACTORY_BOOT_MS);
        board.execution.factory_boot_ms = Some(1_234);
        assert_eq!(factory_boot_ms(&board), 1_234);
        let parsed: crate::layout::ExecutionConfig =
            serde_json::from_str(r#"{"factory_boot_ms": 750}"#).unwrap();
        assert_eq!(parsed.factory_boot_ms, Some(750));
    }

    #[test]
    fn u5_factory_flow_has_time_to_provision_blank_persistent_storage() {
        // A factory-flashed DAQ Board (STM32U5) starts with an erased
        // persistent region and, before ThreadX schedules, provisions its
        // recovery identity and reads it back through the strict LaunchCore
        // reader: about 100 ms. 50 ms stopped it inside read_data.
        assert!(U5_FACTORY_BOOT_MS >= 5 * DAQ_MEASURED_FACTORY_BOOT_MS);
        assert!(factory_boot_ms(&layout("stm32u5", "[]")) >= 5 * DAQ_MEASURED_FACTORY_BOOT_MS);
    }

    #[test]
    fn g4_factory_flow_has_time_to_provision_blank_persistent_storage() {
        // A factory-flashed Valve Board starts with an erased persistent
        // region. Its boot provisions the boot identity and then reads every
        // critical key back through the strict LaunchCore reader, which takes
        // 20-40 ms of virtual time at the model's 100 MIPS before ThreadX
        // schedules. A 10 ms budget stopped it in strict_erased.
        let board = layout("stm32g4", "[]");
        let script = render_script(
            &board,
            std::path::Path::new("platform.repl"),
            std::path::Path::new("overlay.repl"),
            ExecutionArtifacts {
                elf: std::path::Path::new("firmware.elf"),
                bootloader_elf: std::path::Path::new("bootloader.elf"),
                factory: std::path::Path::new("factory.bin"),
                firmware_image: std::path::Path::new("firmware-flash.bin"),
            },
            ExecutionScenario {
                firmware_reset: (0x2001_bff0, 0x0800_4001, 0x0800_4200),
                factory_reset: (0x2001_c000, 0x0800_0001),
                trace: std::path::Path::new("trace.bin"),
                ota: None,
                power_cut_after: None,
            },
        );
        let factory = script.split("_factory\"").nth(1).unwrap();
        let seconds: f64 = factory
            .split("emulation RunFor \"")
            .nth(1)
            .and_then(|rest| rest.split("s\"").next())
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            seconds >= 0.2,
            "G4 factory flow runs for {seconds}s, less than 5x the measured blank-storage boot"
        );
    }

    /// Value a rendered probe command reads from `memory` (based at `base`),
    /// honouring the bus read width the command uses.
    fn probe_read_value(command: &str, address: u32, base: u32, memory: &[u8]) -> u32 {
        let width = if command.contains(".ReadByte(") {
            1
        } else if command.contains(".ReadWord(") {
            2
        } else {
            assert!(command.contains(".ReadDoubleWord("), "{command}");
            4
        };
        let start = (address - base) as usize;
        let mut value = [0u8; 4];
        value[..width].copy_from_slice(&memory[start..start + width]);
        u32::from_le_bytes(value)
    }

    #[test]
    fn odd_address_byte_probe_reads_only_its_own_byte() {
        // Synthetic layout: floor_state is a uint8_t at an odd address, packed
        // between neighbours whose bytes are nonzero.
        let base = 0x2000_0010;
        let memory = [
            0xaa, 0xbb, 0xcc, 0x03, 0x01, 0x02, 0x01, 0xee, 0x34, 0x12, 0x56, 0x78,
        ];
        let scratch = tempfile::tempdir().unwrap();
        let elf = scratch.path().join("firmware.elf");
        std::fs::write(
            &elf,
            crate::elf::test_elf_with_symbols(&[
                ("g_word", base, 4),
                ("floor_state", base + 3, 1),
                ("controls_ready", base + 4, 1),
                ("g_half", base + 8, 2),
            ]),
        )
        .unwrap();
        let mut probes: Vec<_> = [
            ("word", "g_word"),
            ("floor", "floor_state"),
            ("ready", "controls_ready"),
            ("half", "g_half"),
        ]
        .into_iter()
        .map(|(name, symbol)| MemoryProbe {
            symbol: symbol.into(),
            maximum: Some(3),
            ..framed_probe(name)
        })
        .collect();
        crate::layout::resolve_probe_widths(&mut probes, &elf).unwrap();
        let addresses = [base, base + 3, base + 4, base + 8];
        let values: Vec<_> = probes
            .iter()
            .zip(addresses)
            .map(|(probe, address)| {
                probe_read_value(
                    &super::framed_probe_command(probe, 0),
                    address,
                    base,
                    &memory,
                )
            })
            .collect();
        assert_eq!(values, [0x03cc_bbaa, 0x03, 0x01, 0x1234]);

        // An explicit width wins; an illegal one is refused.
        let mut explicit = vec![MemoryProbe {
            symbol: "floor_state".into(),
            width: Some(4),
            ..framed_probe("floor")
        }];
        crate::layout::resolve_probe_widths(&mut explicit, &elf).unwrap();
        assert!(super::framed_probe_command(&explicit[0], 0).contains(".ReadDoubleWord("));
        explicit[0].width = Some(3);
        assert!(crate::layout::resolve_probe_widths(&mut explicit, &elf).is_err());
    }

    fn framed_probe(name: &str) -> MemoryProbe {
        MemoryProbe {
            name: name.into(),
            symbol: format!("{name}_symbol"),
            address: None,
            byte_offset: 0,
            minimum: None,
            maximum: None,
            max_end_drop: None,
            minimum_interval_gain: None,
            ignore_leading_zeroes: false,
            width: None,
        }
    }

    #[test]
    fn each_probe_sample_is_one_framed_monitor_record() {
        // A marker line and a separate value line can be split, merged or
        // lost when Renode's asynchronous log interleaves under host load.
        let mut board = layout("stm32g4", "[]");
        board.execution.sample_count = 2;
        board.execution.virtual_time_ms = 2;
        board.execution.memory_probes.push(framed_probe("pool"));
        let mut offset = framed_probe("word");
        offset.byte_offset = 4;
        board.execution.memory_probes.push(offset);
        let mut register = framed_probe("reg");
        register.symbol.clear();
        register.address = Some(0x4000_6400);
        board.execution.memory_probes.push(register);
        let script = render_script(
            &board,
            std::path::Path::new("platform.repl"),
            std::path::Path::new("overlay.repl"),
            ExecutionArtifacts {
                elf: std::path::Path::new("firmware.elf"),
                bootloader_elf: std::path::Path::new("bootloader.elf"),
                factory: std::path::Path::new("factory.bin"),
                firmware_image: std::path::Path::new("firmware-flash.bin"),
            },
            ExecutionScenario {
                firmware_reset: (0x2001_bff0, 0x0800_4001, 0x0800_4200),
                factory_reset: (0x2001_c000, 0x0800_0001),
                trace: std::path::Path::new("trace.bin"),
                ota: None,
                power_cut_after: None,
            },
        );
        assert!(!script.contains("echo \"SEDS_PROBE"));
        for (name, sample) in [("pool", 0), ("pool", 1), ("word", 1), ("reg", 0)] {
            assert_eq!(
                script.matches(&format!("SEDS_PROBE|{name}|{sample}|0x%08x|END")).count(),
                1,
                "{name} sample {sample}"
            );
        }
        assert!(script.contains("GetSymbolAddress(\\\"word_symbol\\\") + 4"));
        assert!(script.contains("ReadDoubleWord(0x40006400)"));
    }

    #[test]
    fn framed_probe_records_survive_split_merged_and_duplicated_output() {
        let mut board = layout("stm32g4", "[]");
        board.execution.sample_count = 3;
        board.execution.virtual_time_ms = 3;
        board.execution.memory_probes.push(framed_probe("pool"));
        board.execution.memory_probes.push(framed_probe("peer_mask"));
        let output = concat!(
            // A timestamped Renode log record lands inside a record.
            "SEDS_PROBE|pool|0|0x0000[23:28:41.1234] [INFO] sysbus: write ignored\n1234|END\n",
            // Two records coalesce on one line with a log suffix.
            "SEDS_PROBE|peer_mask|0|0x00000005|ENDSEDS_PROBE|pool|1|0x00001235|END[23:28:41.2000] [WARNING] x\n",
            // A torn record without its terminator is ignored, not misread.
            "SEDS_PROBE|peer_mask|1|0x0000\n",
            "SEDS_PROBE|peer_mask|1|0x00000007|END\n",
            // A repeated record does not double count.
            "SEDS_PROBE|peer_mask|1|0x00000007|END\n",
            "[23:28:42.0000] [INFO] Machine paused.\n",
            "SEDS_PROBE|pool|2|0x00001236|END\nSEDS_PROBE|peer_mask|2|0x00000007|END\n",
        );
        let reports = parse_memory_profile(&board, output).unwrap();
        assert_eq!(reports[0].samples, vec![0x1234, 0x1235, 0x1236]);
        assert_eq!(reports[1].samples, vec![5, 7, 7]);
        // A truly lost sample is still reported, never invented.
        let lost = output.replace("SEDS_PROBE|pool|2|0x00001236|END\n", "");
        let error = parse_memory_profile(&board, &lost).unwrap_err().to_string();
        assert!(error.contains("pool returned 2 of 3 samples"), "{error}");
    }

    #[test]
    fn memory_probe_parser_tolerates_asynchronous_renode_logs() {
        let mut board = layout("stm32g4", "[]");
        board.execution.memory_probes.push(MemoryProbe {
            name: "pool".into(),
            symbol: "pool_available".into(),
            address: None,
            byte_offset: 0,
            minimum: None,
            maximum: None,
            max_end_drop: None,
            minimum_interval_gain: None,
            ignore_leading_zeroes: false,
            width: None,
        });
        let report = parse_memory_profile(
            &board,
            "SEDS_PROBE pool 0\n[INFO] asynchronous peripheral message\n0x1234\n",
        )
        .unwrap();
        assert_eq!(report[0].samples, vec![0x1234]);
    }

    #[test]
    fn steady_state_pool_oscillation_is_not_reported_as_a_leak() {
        let samples = [
            33_632, 29_800, 28_020, 30_436, 28_020, 30_156, 30_436, 28_020,
        ];
        assert_eq!(sustained_end_drop(&samples), 0);
    }

    #[test]
    fn sustained_pool_floor_loss_is_reported() {
        let samples = [
            32_000, 31_500, 31_000, 31_500, 28_000, 27_500, 27_000, 27_500,
        ];
        assert_eq!(sustained_end_drop(&samples), 4_000);
    }

    #[test]
    fn captured_valve_temporary_working_buffer_recovers_without_a_leak() {
        let samples = [
            26_480, 26_468, 22_044, 26_192, 26_420, 26_404, 26_392, 26_316, 22_492, 22_492, 22_076,
            26_460,
        ];
        // The recorded three-sample warm-up excluded an earlier, even lower
        // trough. The old floor-only comparison then reported 4,116 lost bytes
        // although the final free memory recovered to within 20 bytes of start.
        assert_eq!(sustained_end_drop(&samples[3..]), 0);
        let mut leaking = samples;
        for value in &mut leaking[6..] {
            *value -= 5_000;
        }
        assert!(sustained_end_drop(&leaking[3..]) > 4_096);
    }

    #[test]
    fn counter_progress_rejects_plateaus_and_unexpected_resets() {
        use super::validate_counter_progress;
        assert!(validate_counter_progress("adc", &[10, 20, 30], Some(1)).is_ok());
        assert!(validate_counter_progress("adc", &[10, 20, 20], Some(1)).is_err());
        assert!(validate_counter_progress("adc", &[20, 0, 10], Some(1)).is_err());
        assert!(validate_counter_progress("adc", &[10], Some(1)).is_err());
        assert!(validate_counter_progress("adc", &[u32::MAX - 1, 2, 5], Some(1)).is_ok());
        assert!(validate_counter_progress("gauge", &[20, 10], None).is_ok());
    }

    #[test]
    fn memory_probe_parser_tolerates_log_text_joined_to_marker() {
        let mut board = layout("stm32g4", "[]");
        board.execution.memory_probes.push(MemoryProbe {
            name: "pool".into(),
            symbol: "pool_available".into(),
            address: None,
            byte_offset: 0,
            minimum: None,
            maximum: None,
            max_end_drop: None,
            minimum_interval_gain: None,
            ignore_leading_zeroes: false,
            width: None,
        });
        let report = parse_memory_profile(
            &board,
            "SEDS_PROBE pool 0[19:31:53.5528] [INFO] Machine paused.\n0x1234\n",
        )
        .unwrap();
        assert_eq!(report[0].samples, vec![0x1234]);
    }

    #[test]
    fn memory_probe_parser_accepts_value_after_async_log_prefix() {
        let mut board = layout("stm32g4", "[]");
        board.execution.memory_probes.push(MemoryProbe {
            name: "pool".into(),
            symbol: "pool_available".into(),
            address: None,
            byte_offset: 0,
            minimum: None,
            maximum: None,
            max_end_drop: None,
            minimum_interval_gain: None,
            ignore_leading_zeroes: false,
            width: None,
        });
        let report = parse_memory_profile(
            &board,
            "SEDS_PROBE pool 0\n[INFO] monitor output 0x00001234\n",
        )
        .unwrap();
        assert_eq!(report[0].samples, vec![0x1234]);
    }

    #[test]
    fn firmware_ota_uses_real_uart_receive_method_and_virtual_time() {
        let mut board = layout("stm32g4", "[]");
        board.ota.firmware_driven = true;
        board.ota.chunk_size = 2;
        board.ota.transport = Some(crate::layout::OtaTransport {
            kind: crate::layout::OtaTransportKind::Uart,
            peripheral: "uart4".into(),
            can_id: None,
            mtu: None,
            endpoint: None,
        });
        let script = render_ota_script(&board, Some(&[0x12, 0x34, 0x56]), None);
        assert!(script.contains("uart4 WriteChar 0x12"));
        assert!(script.contains("uart4 WriteChar 0x56"));
        assert!(script.contains("SEDS_OTA_TRANSFER_BEGIN"));
    }

    #[test]
    fn flash_counter_parser_accepts_renode_hex_output() {
        assert_eq!(
            marker_u64(
                "SEDS_FLASH_OPERATIONS\n0x000000000000002a\n",
                "SEDS_FLASH_OPERATIONS"
            ),
            Some(42)
        );
        assert_eq!(
            marker_csv(
                "SEDS_FLASH_EVENT_TRACE\nprogram_unit,erase_complete\n",
                "SEDS_FLASH_EVENT_TRACE"
            ),
            vec!["program_unit", "erase_complete"]
        );
    }

    #[test]
    fn firmware_ota_can_frames_enter_the_real_controller() {
        let mut board = layout("stm32g4", "[]");
        board.ota.firmware_driven = true;
        board.ota.transport = Some(crate::layout::OtaTransport {
            kind: crate::layout::OtaTransportKind::Can,
            peripheral: "fdcan1".into(),
            can_id: Some(0x321),
            mtu: Some(2),
            endpoint: None,
        });
        let script = render_ota_script(&board, Some(&[1, 2, 3]), None);
        assert_eq!(script.matches("OnFrameReceived").count(), 2);
        assert!(script.contains("CANMessageFrame(0x321"));
        assert!(script.contains("System.Array[System.Byte]([1,2])"));
    }

    #[test]
    fn firmware_ota_usb_packets_enter_the_selected_endpoint() {
        let mut board = layout("stm32u5", "[]");
        board.ota.firmware_driven = true;
        board.ota.chunk_size = 2;
        board.ota.transport = Some(crate::layout::OtaTransport {
            kind: crate::layout::OtaTransportKind::Usb,
            peripheral: "usb".into(),
            can_id: None,
            mtu: None,
            endpoint: Some(3),
        });
        let script = render_ota_script(&board, Some(&[1, 2, 3]), None);
        assert_eq!(script.matches("InjectPacket").count(), 2);
        assert!(script.contains("System.Array[System.Byte]([1,2]), 3"));
    }

    #[test]
    fn firmware_ota_sdmmc_mounts_a_chunked_card_image() {
        let mut board = layout("stm32h5", "[]");
        board.ota.firmware_driven = true;
        board.ota.chunk_size = 2;
        board.ota.transport = Some(crate::layout::OtaTransport {
            kind: crate::layout::OtaTransportKind::Sdmmc,
            peripheral: "sdmmc".into(),
            can_id: None,
            mtu: None,
            endpoint: None,
        });
        let script = render_ota_script(&board, Some(&[1, 2, 3]), None);
        assert!(script.contains("BeginCardImage"));
        assert_eq!(script.matches("AppendCardBytes").count(), 2);
        assert!(script.contains("MountCardImage"));
    }

    #[test]
    fn board_clock_rewrites_the_real_platform_constructor() {
        let mut board = layout("stm32g4", "[]");
        board.board.clocks.push(crate::layout::ClockConfig {
            peripheral: "uart4".into(),
            frequency_hz: 80_000_000,
        });
        board.board.clocks.push(crate::layout::ClockConfig {
            peripheral: "usart2".into(),
            frequency_hz: 85_000_000,
        });
        let scratch = tempfile::tempdir().unwrap();
        let configured = materialize_platform(&board, scratch.path(), scratch.path()).unwrap();
        let platform = std::fs::read_to_string(configured).unwrap();
        let uart = platform
            .split("uart4:")
            .nth(1)
            .unwrap()
            .split("usart2:")
            .next()
            .unwrap();
        assert!(uart.starts_with(" UART.STM32F7_USART"));
        assert!(uart.contains("frequency: 80000000"));
        assert!(!uart.contains("frequency: 170000000"));
        let usart = platform
            .split("usart2:")
            .nth(1)
            .unwrap()
            .split("usart1:")
            .next()
            .unwrap();
        assert!(usart.starts_with(" UART.SedsStm32Uart"));
        assert!(usart.contains("frequency: 85000000"));
        assert!(!usart.contains("frequency: 170000000"));
    }

    #[test]
    fn power_cut_script_reboots_from_persistent_factory_vectors() {
        let mut board = layout("stm32g4", "[]");
        board.ota.firmware_driven = true;
        board.ota.transport = Some(crate::layout::OtaTransport {
            kind: crate::layout::OtaTransportKind::Uart,
            peripheral: "uart4".into(),
            can_id: None,
            mtu: None,
            endpoint: None,
        });
        let script = render_ota_script(&board, Some(&[1, 2]), Some(7));
        assert!(script.contains("physicalFlash ArmPowerCut 7"));
        assert!(script.contains("GetRegisteredPeripherals"));
        assert!(script.contains("e.Name not in ('sysbus', 'flashBacking')"));
        assert!(script.contains("physicalFlash DisarmPowerCut"));
        assert!(script.contains("cpu SetRegister 13 `sysbus ReadDoubleWord 0x08000000`"));
        assert!(script.contains("cpu PC `sysbus ReadDoubleWord 0x08000004`"));
    }

    #[test]
    fn m33_platform_enables_trustzone_when_board_requests_it() {
        let mut board = layout("stm32u5", "[]");
        board.board.security.trustzone = true;
        let scratch = tempfile::tempdir().unwrap();
        let configured = materialize_platform(&board, scratch.path(), scratch.path()).unwrap();
        let platform = std::fs::read_to_string(configured).unwrap();
        let cpu = platform.split("cpu:").nth(1).unwrap();
        assert!(cpu.contains("cpuType: \"cortex-m33\""));
        assert!(cpu.contains("enableTrustZone: true"));
    }

    #[test]
    fn firmware_repository_can_supply_an_exact_mcu_platform() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            scratch.path().join("custom.repl"),
            "nvic: IRQControllers.NVIC @ sysbus 0xE000E000\n    IRQ -> cpu@0\ncpu: CPU.CortexM @ sysbus\n    cpuType: \"cortex-m7\"\n    nvic: nvic\n",
        )
        .unwrap();
        let mut board = layout("stm32g4", "[]");
        board.architecture = ArchitectureKind::Stm32;
        board.mcu = crate::core::McuKind::new("stm32f777");
        board.mcu_descriptor = Some(crate::core::McuDescriptor {
            name: "stm32f777".into(),
            architecture: ArchitectureKind::Stm32,
            core_model: "cortex-m7".into(),
            platform_file: "custom.repl".into(),
            platform_from_firmware: true,
            flash_profile: "stm32g4".into(),
            flash_base: 0x0800_0000,
            flash_size: 0x20_0000,
            ram_regions: vec![],
            ram_base: 0x2000_0000,
            ram_size: 0x8_0000,
            erase_size: 0x800,
            write_alignment: 8,
            trustzone_capable: false,
            uart_ota: vec![],
            can_ota: vec![],
            usb_ota: vec![],
            sdmmc_ota: vec![],
            board_validated: false,
        });
        let configured = materialize_platform(&board, scratch.path(), scratch.path()).unwrap();
        assert_eq!(configured, scratch.path().join("custom.repl"));
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("mcu: \"stm32g4\""));
    }

    #[test]
    fn gpio_fanout_emits_one_attribute_for_input_and_exti() {
        let mut board = layout("stm32u5", "[]");
        for (to, active_low) in [("gpio@26", false), ("exti@26", false), ("gpio@27", true)] {
            board
                .board
                .connections
                .push(crate::layout::ConnectionConfig {
                    from: "layoutDevice0.IRQ".into(),
                    to: to.into(),
                    active_low,
                });
        }
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert_eq!(overlay.matches("IRQ ->").count(), 1);
        assert!(overlay.contains("IRQ -> gpio@26 | exti@26 | layoutSignalInverter2@0"));
        assert!(overlay.contains("Output -> gpio@27"));
    }

    #[test]
    fn secure_regions_generate_real_sau_non_secure_complements() {
        let mut board = layout("stm32u5", "[]");
        board.board.security.trustzone = true;
        board
            .board
            .security
            .secure_regions
            .push(crate::layout::MemoryRegion {
                name: "secure_boot".into(),
                base: 0x0800_0000,
                size: 0x2000,
            });
        let script = render_security_script(&board);
        assert!(!script.contains("SAURegionBaseAddress 0x08000000"));
        assert!(script.contains("SAURegionBaseAddress 0x08002000"));
        assert!(script.contains("cpu SAUControl 1"));
    }

    #[test]
    fn board_wires_support_numbered_outputs_and_active_low_routes() {
        let mut board = layout("stm32g4", "[]");
        board
            .board
            .connections
            .push(crate::layout::ConnectionConfig {
                from: "gpio.0".into(),
                to: "gpio@1".into(),
                active_low: true,
            });
        let overlay = render_peripheral_overlay(&board).unwrap();
        assert!(overlay.contains("SedsSignalInverter"));
        assert!(overlay.contains("Output -> gpio@1"));
        assert!(overlay.contains("gpio:\n    0 -> layoutSignalInverter0@0"));
    }

    #[test]
    fn hardfault_is_only_fatal_after_a_successful_boot_marker() {
        let transient = "[INFO] SEDS_FACTORY_HARDFAULT\n[INFO] SEDS_FACTORY_BOOT_REACHED\n";
        assert!(!observed_marker_after(
            transient,
            "SEDS_FACTORY_BOOT_REACHED",
            "SEDS_FACTORY_HARDFAULT"
        ));

        let fatal = "[INFO] SEDS_FACTORY_BOOT_REACHED\n[INFO] SEDS_FACTORY_HARDFAULT\n";
        assert!(observed_marker_after(
            fatal,
            "SEDS_FACTORY_BOOT_REACHED",
            "SEDS_FACTORY_HARDFAULT"
        ));
    }
}
