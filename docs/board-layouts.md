# Board layouts

Each firmware repository owns `sim/board.json`. The file and its referenced artifacts are mounted together; paths under `artifacts` are relative to `--firmware-root`.

Required top-level fields are `name`, `architecture`, `mcu`, `memory`, and
`artifacts`. The remaining sections are optional and use deterministic defaults:

- `architecture`: execution profile (`stm32g4`, `stm32h5`, `stm32u5`, or `stm32` for an exact repository-supplied platform)
- `mcu`: exact silicon line from `firmware-sim list-mcus`, or the name of an inline `mcu_descriptor`; it must match `architecture` and selects the platform at runtime
- `memory`: BSP flash base/size, every physical RAM bank, bootloader and application partitions, erase/program alignment, and the independent SEDSNet main-pool budget
- `artifacts`: linked firmware and bootloader ELFs, packaged application, bootloader binary, exact combined factory image, and optional `.seds` OTA file
- `execution`: virtual runtime, optional PC tracing, memory/stack probes, and the symbol proving firmware startup completed (defaults to ThreadX `_tx_thread_schedule`)
- `traffic`: deterministic packet count, maximum payload, and dispatch policy
- `board`: optional clock overrides, signal connections, DMA routing declarations,
  strict-MMIO policy, and security attribution requested by the board
- `ota`: transport timing, firmware-observable boot outcomes, and power-cut policy
- `peripherals`: devices, their optional instruction-coupled `model`/`bus`, and
  configured failure behavior the board must survive

Peripheral implementation code belongs to FirmwareSimulator. Firmware repos
select it only through `sim/board.json`; the simulator generates and loads the
per-board Renode overlay at runtime, so an architecture definition does not
silently provide devices absent from the board configuration.

Use decimal JSON integers even when the BSP header uses hexadecimal constants. Copy partition values from `Bootloader/board_config.h`; do not infer them from a generated linker script. Validate a layout with:

```sh
firmware-sim validate --layout sim/board.json --firmware-root .
```

The authoritative schema is `schema/board-layout.schema.json` and `examples/stm32g4-board.json` is a complete example.

The direct run loads the firmware ELF and requires `execution.boot_success_symbol` (normally the scheduler) to execute. The factory run loads ELF symbols without loading ELF bytes, maps only the exact generated factory binary at the BSP flash base, initializes MSP and PC from its vector table, and requires `execution.factory_boot_success_symbol` (default `main`). It has `execution.factory_boot_ms` of virtual time to get there; unset, that is 1000 ms on STM32H5, 200 ms on STM32G4, 500 ms on STM32U5 and 50 ms otherwise. Each default is about five times the slowest measured factory boot from blank persistent storage, so a boot that hangs still fails. Validation rejects vectors outside declared flash/RAM.

Boards using LaunchCore persistent settings declare `memory.persistent_data_base`
and `memory.persistent_data_size`. Validation requires an erase-aligned region
containing at least two erase units, rejects overlap with the bootloader,
application, delta, or secondary-slot ranges, and rejects a factory binary that
extends into it. This models the storage boundary that lets OTA and normal
factory reflashes preserve settings; a programmer-issued whole-chip mass erase
is intentionally outside that guarantee.

Set `artifacts.updated_firmware` to the unpackaged next application image when supplying `artifacts.ota`. The flash interruption model then uses the real old/new image pair. Without it, a deterministic one-bit mutation is retained only as a structural self-test and `updated_image_from_artifact` is false in the report.

If a Renode architecture model cannot deliver its HAL timebase interrupt efficiently, set `execution.hal_tick_address` to the linked `uwTick` address. The simulator then advances that word whenever firmware calls `HAL_GetTick`, preserving timeout and delay progress without inventing a board-wide timer peripheral. `hal_tick_step` defaults to one millisecond and may be increased to accelerate long startup delays. The address must come from the current ELF/map and remain inside a declared physical RAM region.

Define `memory.ram_regions` from the exact part/BSP linker map, including separate DMA or retention banks. The simulator creates only those flash and RAM mappings and rejects any firmware or bootloader ELF `PT_LOAD` virtual/load range that crosses a physical boundary. The sum of allocator pools is not a substitute for the chip RAM size.

Exact-MCU validation also checks the physical flash base, SRAM address window, total capacity, erase size, and programming alignment. A family-compatible but different part cannot silently reuse one of these platforms.

## DFU factory flash

Boards that are flashed only through the STM32 ROM DFU loader
(`dfu-util -a 0 -s 0x08000000:leave -D <board>.factory.bin`) do not start from
a factory image placed on a blank part. Set `dfu_factory_flash` to start from
the state that command leaves:

```json
"dfu_factory_flash": {"handoff_flash_status": 32768}
```

DfuSe erases and programs only the erase pages the factory image covers, so
every later page (the second metadata copy, the persistent store) keeps what the
part held before: a blank part by default, or `retained_image`, a
firmware-root-relative image of the whole part. `:leave` jumps to the image
without a reset, so the flash controller status register starts with
`handoff_flash_status` (STM32G4 FLASH_SR: 0x8000 OPTVERR, 0x80 PGSERR). HAL
reports any error bit that is set when an erase or program starts as a failure
of that operation, which is what first-boot storage provisioning meets on these
boards. A later reset clears the bits.

`scripts/test-av-bay-flow.py` runs RF, Power Board and Flight Computer from
their layouts with the GroundStation on the RF radio, starts the GroundStation
recording and checks it with `scripts/check-av-bay-flow.py`: RF and PB
BOARD_HEALTH report no failed router service (word 6 bits 16..23), FC telemetry
reaches the ground through RF, and RF BOARD_HEALTH and FC packets keep arriving
over at least 60 s of firmware time. The firmware assertions also require
`service_faults` to stay 0 on RF and PB.

## Firmware-driven OTA

Set `ota.firmware_driven` and provide both `artifacts.ota` and at least one
observable outcome. UART bytes are delivered through the selected STM32
USART's receive interface, while CAN/CAN-FD frames enter the selected MCAN
controller, so the firmware's MMIO, interrupt, parser, and flash-writing paths
execute:

```json
"ota": {
  "firmware_driven": true,
  "chunk_size": 128,
  "start_after_ms": 250,
  "inter_byte_us": 100,
  "transport": {"kind": "uart", "peripheral": "uart4"},
  "outcomes": [
    {"name": "old", "symbol": "BootOldImage", "image": "old"},
    {"name": "new", "symbol": "BootUpdatedImage", "image": "new"},
    {"name": "recovery", "symbol": "EnterRecovery", "image": "recovery"}
  ],
  "power_cuts": {"every_flash_operation": true, "reboot_time_ms": 500}
}
```

Transport names and outcome symbols are validated. CAN/CAN-FD uses `can_id`
and an optional `mtu` up to 64 bytes and injects frames through the selected
real FDCAN/MCAN receive method. USB uses `endpoint` (default 1) and packetizes
the artifact through the G4 PMA or H5/U5 OTG receive FIFO. SDMMC mounts the OTA
artifact as a block-aligned removable-card image; firmware must perform normal
card discovery and read it through FIFO or IDMA.

## Adding STM32 parts

Boards and chips are separate descriptions. A new pin/memory variant can reuse
an existing STM32 IP-family model, but it still needs a catalog/platform entry
with its exact Cortex-M core, capacities, IRQ numbers, peripheral addresses,
and flash geometry. A part with a different peripheral generation also needs a
behavioral model for that IP block. Do not alias a new ordering code to a
nearby part merely because its firmware links.

The checked-in MCU catalog records, in one descriptor, the exact core model,
platform file, flash/SRAM limits, flash geometry, TrustZone capability, and OTA
controller names. A firmware repository can instead include that object as
`mcu_descriptor`, set `platform_from_firmware` to `true`, and point
`platform_file` at a repository-relative Renode platform. This permits new
Cortex-M0/M0+/M3/M4/M7/M23/M33/M55 CPU and memory variants without rebuilding
the simulator; use the generic `stm32` architecture profile for these external
platforms. The descriptor must select an implemented `flash_profile`
(`stm32g4`, `stm32h5`, or `stm32u5`); a different flash-controller generation
still requires a simulator model before firmware-driven erase/program behavior
can be claimed.

For example, a repository-owned Cortex-M7 platform can be selected without a
new container build:

```json
"architecture": "stm32",
"mcu": "stm32custom",
"mcu_descriptor": {
  "name": "stm32custom",
  "architecture": "stm32",
  "core_model": "cortex-m7",
  "platform_file": "sim/stm32custom.repl",
  "platform_from_firmware": true,
  "flash_profile": "stm32g4",
  "flash_base": 134217728,
  "flash_size": 2097152,
  "ram_base": 536870912,
  "ram_size": 524288,
  "erase_size": 2048,
  "write_alignment": 8,
  "trustzone_capable": false
}
```

The values above demonstrate the schema, not a real-device hardware claim; copy
the actual part values and platform MMIO map from its reference manual. The
selected flash profile must match its controller behavior, not merely its CPU.

## Board clocks and wires

`board.clocks` targets a named MCU peripheral. Because Renode frequencies are
constructor parameters, the simulator materializes a per-run copy of the MCU
platform and substitutes the validated value before creating the machine.
Unknown targets and peripherals without a frequency fail validation/loading.

`board.connections` carries digital signals between Renode endpoints. A source
such as `gpio.0` means numbered output zero; a target such as `gpio@1` means
input one. With `active_low`, the generated board contains an explicit signal
inverter. The STM32 GPIO model exposes every port pin, drives wires from
ODR/BSRR/BRR, and merges external input state into IDR according to MODER.

`board.dma_routes` uses the same named-output form, for example
`{"request":"spi1.DMAReceive","controller":"dmamux","channel":11}`.
G4 routes target `dma1`/`dma2` through DMAMUX. H5/U5 routes target `gpdma`;
linear blocks move bytes through the real system bus and expose channel
completion/error state and interrupts. Linked-list registers are retained, but
complex linked-list execution remains outside the current contract.
`strict_mmio` changes the Renode system bus to throw an address fault for every
unmapped read or write.

For H523/U585, `board.security.trustzone` enables the Cortex-M33 TrustZone
execution mode in the generated platform. `secure_regions` must be 32-byte
aligned flash/RAM ranges. The simulator subtracts them from the physical memory
map and programs the remaining ranges into the Cortex-M33 SAU as non-secure,
leaving the requested ranges secure; layouts needing more than eight SAU
regions fail validation. This enforces CPU attribution, but is not a complete
model of STM32 GTZC peripheral and MPC register programming.

`board.pins` establishes initial external GPIO states before either firmware
image starts, for example `{"gpio":"gpio","pin":17,"initial":"high"}`.
Use `floating` to let firmware PUPDR configuration determine the input. GPIO
IDR also observes open-drain release and internal pulls. ADC declarations may
set deterministic `channel_samples` and bounded `noise_lsb`; these are digital
stimuli, not an electrical SPICE model.

For soak profiling, set `execution.sample_count` and add `execution.memory_probes`. Each probe reads an exported firmware symbol at equal virtual-time intervals, at the symbol's exact address and at its own size from the ELF symbol table: a one-byte static (`bool`, `uint8_t`) reads one byte and a two-byte static reads a halfword, so packed neighbours never leak into the value. Word and larger symbols, `byte_offset` array reads and `address` register probes read 32 bits. Set `width` (1, 2 or 4) to override; a name with symbols of several sizes must set it. `minimum`, `maximum`, and `max_end_drop` turn allocator reserve, failure counters, panic counters, and sustained pool loss into hard failures. Set `memory_probe_warmup_samples` to exclude reset-time samples from qualification. End drop compares both the low and high free-memory levels in the first and second halves of the qualified window. It records a sustained drop only when both decrease; a temporary allocation that is later freed is not a leak. Absolute minimum bounds, low-water probes, allocation/panic counters and watchdog checks remain independent hard failures. Probe real allocator state; the synthetic `memory.sedsnet_pool` traffic budget is complementary, is reported as `behavioral_pool_model`, and is not evidence about the firmware's ThreadX pools or total physical RAM. To exercise network traffic through firmware, connect real nodes in a bay topology; bay execution samples and enforces each node's probes while the CAN/UART link is active.

At the bay-topology level, `reboots` entries select a node and a one-based
`after_sample`. The reset retains the node's physical flash and SRAM and keeps
other nodes running. `"cause": "watchdog"` also records an IWDG reset cause in
RCC for the firmware to read. Persistence layouts should probe both a boot-only restored value
and any later network-converged value; see `docs/usage.md` for a complete example.

Set `execution.require_stack_probe` to `true` for RTOS firmware. The layout is then rejected unless at least one probe whose name contains `stack` has a positive `minimum`. Export a high-water remaining-byte counter from each critical task; aggregate ELF RAM and allocator-pool checks cannot detect a single task crossing its stack boundary.

Set `execution.can_acknowledged` to `false` to qualify an isolated H5 board.
The FDCAN model then retains an unacknowledged TX request and reports the same
FIFO-full HAL status as hardware instead of declaring transmission complete.
This fault-injection mode accelerates saturation to one retained slot because
Renode executes ThreadX turns much more slowly than the MCU; normal linked-bay
mode retains the native three-entry H5 layout. Stack, allocator, panic,
backpressure, unexpected-error, and liveness probes must remain healthy while
firmware handles the full FIFO.

For continuous acquisition or storage counters, set `minimum_interval_gain`
to a positive integer. Every adjacent pair of post-warmup observations must
advance by at least that amount; a nonzero counter that later stalls fails.
At least two qualified observations are required. Normal 32-bit counter wrap
is accepted, but a backwards reset is rejected. Do not apply this constraint
across intentional firmware resets. Choose observation spacing longer than
the task's normal batch/flush interval. Network-only outage tests should keep
onboard ADCs connected and enforce these probes for acquisition and SD writes,
without requiring network-send counters to advance during the outage itself.

### Recheck a retained linked capture

`firmware-sim --json bay-check --topology topology.json --capture capture-directory`
reuses the production memory, link, and host-log validators without executing
firmware. Keep the original topology/layouts, `renode.log`, `memory-probes.txt`
and every `<host>-host.log` together; preserve the layout paths through the
same Docker mounts. The result sets `capture_recheck: true` so it cannot be
mistaken for a fresh execution. Incomplete runs, missing boot/probe observations,
allocation faults, unsafe memory minima and watchdog errors still fail.

The 4.2 qualification caught a floor-only false positive in the saved valve
trace: a temporary 4,116-byte drop recovered at the final observation. Tests
retain that exact trace, reject an injected sustained leak, and separately
verify the hard fault/minimum/completion guards. The 4 KiB tolerance is unchanged.
