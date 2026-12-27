# STM32H5 backup registers (TAMP)

`SedsStm32H5Tamp` models the 32 H5 TAMP backup words `BKP0R..BKP31R` at
offsets `0x100..0x17C` (ST RM0481, TAMP chapter). The H523 platform maps it at
`0x44007C00`, the non-secure alias (CMSIS `TAMP_BASE_NS`). The FC is built
without TrustZone, so its `TAMP` is `TAMP_NS`. The secure alias `0x54007C00` is
not mapped.

The FC's operator ABORT latch uses it (FlightComputer26 `Core/Src/cold_ref.c`,
`docs/watchdog.md` "The ABORT latch"). It writes `BKP31R` (the highest record
sequence the Stop covers), then `BKP30R` = `0x53544F50` (`STOP`). Before every
access it sets `PWR_DBPCR.DBP` and `RCC_APB3ENR.RTCAPBEN`. A cold boot refuses
to resume a flight the latch covers. Only a new flight's LAUNCHED write clears
both words.

Register behaviour:

- `RCC_APB3ENR.RTCAPBEN` (bit 21, RCC `0xA8`) clocks the RTC/TAMP APB
  interface. With it off, reads return 0 and writes are dropped. It resets to 0.
- `PWR_DBPCR.DBP` (bit 0, PWR `0x24`) must be set for a write to land. Reads
  need only the bus clock. It resets to 0.
- An allowed `RCC_BDCR.BDRST` (bit 16, RCC `0xF0`, itself DBP-protected)
  clears every word. The words stay in reset (read 0, writes dropped) until
  BDRST is released.
- A system, IWDG or brownout reset (`machine Reset`) keeps the words, because
  the backup domain stays powered. RCC and PWR come back with RTCAPBEN = 0 and
  DBP = 0, so firmware has to turn both on again.
- A power cycle clears the words. The FC has no VBAT, so VDD loss empties the
  backup domain. In the sim a power cycle is a new machine (a scheduled board
  power cycle restarts the node process), and a new instance starts at zero.
- Other TAMP registers are not modelled: tamper inputs, the monotonic counter,
  secure/privilege configuration and tamper-triggered erase. They read 0 and
  ignore writes.

`tests/test_h5_tamp.py` runs the real H523 platform in a cached Renode image
(`FIRMWARE_SIM_RENODE_TEST_IMAGE`, for example
`seds-firmware-simulator:local-dev-v0.4.19`). It replays the FC latch sequence
at the exact MMIO addresses and checks these cases:

- a write without DBP is ignored
- a write without RTCAPBEN is ignored
- the latch is still there after `machine Reset`, but only once RTCAPBEN is set
  again
- a clear without DBP after that reset is ignored
- a new machine (power cycle) reads zero
- a BDRST without DBP is refused, and an allowed BDRST clears the words and
  holds them

The test fails if the DBP gate is removed from the model or the platform entry
is missing. Compiling the H523 models can need more than 1 GiB, so the
container gets 2 GiB.

```sh
FIRMWARE_SIM_RENODE_TEST_IMAGE=seds-firmware-simulator:local-dev-v0.4.19 \
  python3 -m unittest tests.test_h5_tamp -v
```

This is a model contract. It does not run FC firmware. The G4 equivalent is
[g4-backup-registers.md](g4-backup-registers.md).
