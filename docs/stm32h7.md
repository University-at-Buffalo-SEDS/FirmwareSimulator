# STM32H7 support

Use `architecture: "stm32h7"` and an exact silicon-line name in `mcu`. The catalog includes all 20 lines:

| Lines | Internal flash maximum | Erase unit | Program unit |
| --- | --- | --- | --- |
| H723, H725, H733, H735 | 1 MiB | 128 KiB | 32 bytes |
| H730, H750 | 128 KiB | 128 KiB | 32 bytes |
| H742, H743, H745, H747, H753, H755, H757 | 2 MiB | 128 KiB | 32 bytes |
| H7A3, H7B3 | 2 MiB | 8 KiB | 16 bytes |
| H7B0 | 128 KiB | 8 KiB | 16 bytes |
| H7R3, H7R7, H7S3, H7S7 | 64 KiB | 8 KiB | 16 bytes |

Names use lowercase, for example `stm32h743` or `stm32h7s3`. As with the other families, these are silicon lines rather than individual package/order codes. Select the actual part's capacity in the board layout, within the catalog maximum.

The profiles execute Cortex-M7 instructions and expose RCC/PWR startup status, GPIO, USART1, TIM6, SPI1, configurable-message-RAM FDCAN1/2, USB FS and SDMMC1. Flash models implement bank-local unlock, sector erase, aligned programming, status clearing, operation tracing, power-cut injection and reset persistence. Classic H7, H7A/B and H7R/S use separate register layouts. H7R/S peripheral interrupts use their own platform profile.

The catalog's `ram_regions` records physical RAM banks. Board layouts can select banks or subranges; gaps and capacity overruns are rejected. H742 uses its smaller AXI SRAM and separated SRAM1/SRAM2. H72x/H73x and H7R/S use the maximum AXI allocation with minimum TCM allocation; runtime TCM repartitioning and ECC capacity changes are not modeled.

Example H743 memory layout for a 2 MiB part:

```json
{
  "flash_base": 134217728,
  "flash_size": 2097152,
  "ram_regions": [
    {"name": "dtcm", "base": 536870912, "size": 131072},
    {"name": "axi", "base": 603979776, "size": 524288},
    {"name": "ahb", "base": 805306368, "size": 294912}
  ],
  "bootloader_size": 131072,
  "slot_a_base": 134348800,
  "slot_a_size": 1966080,
  "erase_size": 131072,
  "write_alignment": 32,
  "sedsnet_pool": 4096
}
```

These are functional profiles, not board-qualified H7 firmware targets. H745/H747/H755/H757 execute only the M7 image: the M4, hardware semaphores and inter-core synchronization are not implemented. External XIP flash, DMA, cache coherency/timing, graphics, Ethernet, cryptographic accelerators, flash option bytes, bank swapping and partial flash-word force writes are outside these profiles. Native H7 FDCAN completes transmissions without modeling missing bus acknowledgments. H730/H750's single internal sector cannot independently hold an erasable bootloader and application. H7R/S bootflash support does not imply support for an application's external memory device.

## H72x/H73x OCTOSPI and HyperBus overlay

`renode/platforms/stm32h72x-73x-octospi.repl` adds, on top of `stm32h743.repl`, the parts an H723/H725/H730/H733/H735 board with HyperBus memory needs:

- `octospi1`/`octospi2` (`SedsStm32Octospi`, RM0468 ch. 25): indirect read/write, memory-mapped mode, HyperBus latency (HLCR), the BUSY rules (BUSY rises on the first memory-mapped access, register writes while BUSY are ignored, ABORT clears it), and DEVSIZE. An access to the mapped window outside memory-mapped mode is logged as `SEDS_OCTOSPI<n>_AXI_ERROR`. The kernel clock comes from the RCC registers. Not modelled: regular-command (SPI/OPI) protocols, automatic status polling, DMA, timeout counter, DLYB tuning, signal timing.
- `octospim` (RM0468 ch. 26): port routing check only.
- `iwdg1` at 0x58004800 and RCC_RSR reset flags (RM0468 8.7.38): power-on value 0x00FA0000, SFTRSTF/IWDG1RSTF on later resets, RMVF clear. The RCC_RSR flags live in the RCC model (`SedsStm32System`), so they apply on every profile with the `h7` RCC variant (`stm32h743.repl` and the H7 parts built on it, with or without this overlay; not H7R/S): RCC_RSR (0x0D0) and RCC_C1_RSR (0x130) are no longer plain register storage; bits 30:17 are read-only flags and only RMVF (bit 16) is stored.
- `vrefbuf` guard at 0x58003C00: any write is logged as `SEDS_VREFBUF_WRITE` (for boards whose VREF+ is driven externally).
- `usart2`.
- `hash` (`SedsStm32Hash`, RM0468 ch. 37): SHA-1, MD5, SHA-224 and SHA-256 with DATATYPE swaps, NBLW/DCAL and the digest registers. HMAC, DMA, interrupts and context swap are not modelled.
- `rng` (`SedsStm32Rng`, RM0468 ch. 36): DRDY whenever RNGEN is set. The numbers are a fixed pseudo-random sequence; no generation delay, health tests or interrupts.
- `rtc` (`SedsStm32H7Rtc`, RM0468 ch. 50): the INIT/INITF/RSF handshake only. The calendar does not run; alarms, wake-up, timestamp and tamper are not modelled.
- RCC (H7 variant): RCC_CR ready bits follow their ON bits and are never latched by a read-modify-write (RM0468 8.7.2); LSERDY and LSIRDY follow LSEON and LSION at once (8.7.23, 8.7.24). Oscillator start-up times are not modelled.

Renode drops a memory's content when its last bus registration is removed, so each OCTOSPI array also stays registered at an alias in the reserved 0xA0000000-0xBFFFFFFF range. That alias is a simulator artefact: on hardware an access there faults.

Board files attach the memories with `SedsHyperBusMemories.cs`:

- `SedsHyperFlashS26HL` (Infineon S26HL512T, datasheet 002-12337): ID/CFI, status, word and buffer program, sector/chip erase, suspend/resume, typical or worst-case busy times. There is no read-while-write: array reads during program or erase return busy data and are counted. `hyperBusDefaultBoot: false` models the "x1 default boot" ordering option, which starts in SPI mode. `eraseTimeScale` shortens erase busy time for long runs; it is a simulation-speed setting, logged as `SEDS_NOT_MODELLED`.
- `SedsHyperRam`: CR0/CR1, latency, deep power-down, CS# low time against REFRESH. The generic HyperRAM register layout is used, not a specific datasheet.

`SedsRegisterStore` is a placeholder for an unmodelled peripheral. Registers read back what was written (or an optional `presets` reset value), and the first access is logged as `SEDS_NOT_MODELLED`.

`renode/tests/h7-octospi.resc` checks these contracts.

Validation includes every catalog entry's geometry and RAM boundaries, overlay generation, and Renode instruction-level flash contracts for all three flash profiles (`renode/tests/h7-flash.resc`, `h7ab-flash.resc`, and `h7rs-flash.resc`). Run `cargo test` and `scripts/test-image.sh IMAGE` against a newly built image.

Hardware references: [ST H7 family overview](https://www.st.com/en/microcontrollers-microprocessors/stm32h7-series.html), [ST H7 CMSIS headers](https://github.com/STMicroelectronics/cmsis-device-h7/tree/master/Include), [ST H7RS CMSIS headers](https://github.com/STMicroelectronics/cmsis-device-h7rs/tree/main/Include), [H742/H743 datasheet, memory map](https://www.st.com/resource/en/datasheet/stm32h742vi.pdf), and [H7S3/S7 datasheet, embedded SRAM](https://www.st.com/resource/en/datasheet/stm32h7s3v8.pdf).
