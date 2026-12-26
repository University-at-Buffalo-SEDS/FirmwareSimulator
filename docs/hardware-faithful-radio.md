# Hardware-faithful radio and station time

Linked simulations used to look healthy while the bench was crippled. There were two causes:

- **Air model.** The medium modeled 64 kbit/s air with a 2 ms idle cutoff and one copy per packet. The deployed
  RFD900x2 ASYNC 4.03 profile (`GroundStation26/backend/comms/rfd-profile.json`,
  `rfd-async-64k-compatible`) uses `SER_BRK_DETMS=50`, `MAX_DATA=3968` and `GLOBAL_RETRIES=10`. The DESTID is
  broadcast, so every packet holds the air for 1 + 10 copies. The UART runs at 115200 without RTS/CTS.
- **Two clocks.** Renode runs 10 to 25 times slower than real time, but the hosted GroundStation runs on wall
  time. Its heartbeat, discovery, time sync, reliable retries, the 2 s `ReadonlyQueryRefresh` and the
  15 s / 5 s freshness TTLs therefore ran 10 to 25 times faster than the boards. `GS_SIM_WALL_FRESHNESS_SCALE`
  stretched the freshness windows another 30 times, so every readback looked fresh.

## Model

`docs/rfd-radio-model-audit.md` checks the medium against the RFDesign documents and the bench, item by item. Since that audit, a
station with a modelled modem (`FIRMWARE_SIM_RFD_MODEM`, or `--rfd-profile drain|field`) uses its own S3/S5/S6/DUTY_CYCLE and
LBT_RSSI, and the medium switches to uncoordinated async access with collisions and half duplex. The variables below
still apply to stations without a modelled modem.

`renode/peripherals/SedsRadioMedium.cs` reads two optional variables. Without them it behaves exactly as before.

| Variable | Meaning |
| --- | --- |
| `FIRMWARE_SIM_RFD_GLOBAL_RETRIES` (0..100) | Each packet occupies the air `(payload*8 + overhead_bits) * (1 + n)` bits. Receivers get one copy. |
| `FIRMWARE_SIM_RFD_DUTY_CYCLE` (1..100 %) | After each packet the sender stays off the air for `duration * (100/duty - 1)`. |

The radio profile fields keep their meaning:
- `packet_idle_us` is `SER_BRK_DETMS`: a packet closes after that much UART idle.
- `max_burst_bytes` is `MAX_DATA`.
- `tx_fifo_bytes` is the modem buffer. A full buffer drops host bytes (refused counter 4) because there is no RTS/CTS.
- `uart_baud` serializes ingress.

Snapshot counter 9 counts packets on air, each counted once regardless of copies.

`renode/peripherals/SedsSimulationClock.cs` reads `FIRMWARE_SIM_WALL_PACE`, the number of wall seconds per
virtual second. It holds the emulation so that virtual time never runs ahead of `wall / pace`. Every 1000 virtual
ms it writes `virtual-clock.txt.pace` with three values: the virtual ms, the wall ms and the largest lag behind
the pace. Run the hosted station with libfaketime at the same factor:

    LD_PRELOAD=/usr/lib/x86_64-linux-gnu/faketime/libfaketimeMT.so.1  FAKETIME="+0 x0.05"   # pace 20

The station's wall timers then age at the boards' rate. Its radio capacity pacing already follows
`GS_SIM_CLOCK_FILE` (100 ms burst, 55 ms gap). Do not set `GS_SIM_WALL_FRESHNESS_SCALE`. The image installs
`libfaketime`. Choose a pace above the bay's natural slowdown. Seven boards on a loaded 24-core host need about
20, and the pace file shows whether the run kept up.

## Scenario

`scripts/test-full-network.py --scenario faithful` (default `--rfd-global-retries 3`, see Calibration) runs the seven-board network in Normal mode at Idle on
`--radio rfd-faithful --faithful-time 20`. It records the counters the Pi exposes every 5 virtual seconds into
`faithful.jsonl`:
- from `/api/network_diagnostics`: `radio_tx_budget`, `queues.tx_len`, `reliable` and per-type tx/retries;
- from `/api/network_topology`: per-board health, including `clock_offset_ms` and DAQ SD status;
- `/api/station-modes`;
- `/api/board-recovery/status`, the action policy and the board aborts.

It then asserts the following, numbered by the bench fault list:

1. The router tx queue does not grow. Refusal spins stay at or below 20 per on-air frame. Reliable pending stays
   at or below 8. HEARTBEAT, TIME_SYNC_ANNOUNCE and DISCOVERY_ANNOUNCE reach the air.
2. After an Abort at Idle, Clear GSE abort succeeds within 60 s.
3. The HITL mode switch is offered at Idle and while Aborted with nothing moving. It is refused while the Abort is
   still in delivery.
6. DAQ SD status is shown and the DAQ readback is confirmed.
8. `clock_offset_ms` is present for every board.
10. All seven boards stay launch-proof fresh (`readback_current`, age at most 5 s) in at least 98 % of samples.
    Launch never reports missing fresh board state.

The dilated station clock starts at the simulation network epoch (`FAKETIME="@2026-01-01 00:00:00 x<1/pace>"`).
Host wall time and the boards' network time then share one base, which the RRLS clock comparison relies on.

`SEDS_UART_GATE` accepts several `machine:peripheral:file` entries separated by `;`.
`stale_auto_abort` uses `gateway:usart2` to take the Gateway Board's Pico-Fi link to the station down, alongside its CAN cut.

The harness stops a run whose virtual clock makes no progress for 900 s of wall time.
Several runs with RF 74e78f4 stalled in Renode's `RunFor` of the tenth sample; see "Known issue" below.

Use `--rrls` to add a hosted RRLS on the same medium (`--scenario pairing` drives UI pairing over the radio).
`--gs-env` passes extra station variables.

More scenarios:

| Scenario | What it asserts |
| --- | --- |
| `mode_switch` | Only an active sequence, cold flow, turbocharge, a pending Launch or T-minus may hold the mode (GS 0be3424 and 322cfd8). The in-process normal/hitl switch must succeed in each of these states: at Idle right after the startup sequence; with DAQ missing (scheduled `dq0`/`dq1` CAN cut); with a board recovery query pending; while Aborted with a board aborted and the AV-bay ABORT undeliverable (`cut0`/`cut1` GS-RF radio cut); after the abort is cleared; after a manual valve command completes. It must be refused while the startup sequence is still moving valves. A pending Launch, the countdown, a running sequence, cold flow and Turbocharge are covered by `gse_flows`. |
| `rrls_faithful` | The RRLS on the same medium (`--rrls`, AV-bay nodes). Pairing over the radio finishes within about 1 s per step. The idle RRLS is seen alive at the primary. An RRLS-issued query reaches the primary within 1 s. There is no relay traffic on a healthy direct path. With the direct path cut, the relay engages at or below a 15 % air share and stops afterwards. The idle RRLS shows live data from every board, and its network clock stays within 1 s of the primary. |
| `gps_time` | `--gps-initial 2`: a cold u-blox receiver (no fix, placeholder date). Every board keeps network UTC, none runs ahead of the station or steps backwards, before and after a valid fix. |
| `clock_steps` | Operator network clock steps (test fire 2026-11-16 failures). Run with `--mode test_fire --nodes gateway,actuator,valve,daq --faithful-time 20 --gs-clock-offset-ms -13680000`: the station boots 3.8 h behind (the offset moves its FAKETIME start and its firmware_sim host time source) and the boards follow it. Then come operator `POST /api/network_time` client sets in `--clock-steps` order (default `forward,backward`): forward sets the true time (network epoch plus virtual time), backward sets the true time minus 4 h. After each set: the station reads the set time within 5 s; the station and every board agree within 2 s by the recording's source stamps; every board stays `readback_current` at the station flight state; valve reports stay fresh (`/api/gse/status` `valve_reports` never stale, no clock-skew refusal, valves confirmed); DAQ_LAUNCH_LOG_STATUS is accepted (`/api/network_topology` DAQ `launch_log` no older than 11 s); and AB applies an operator fill-drive change (`/api/actuator/plumbing/settings`, stepper/auxiliary). Then Reset all, which leaves every board's last Reset stamped after the clock of a following backward set. After a backward set there is also an Abort with single-board recovery of each board. Samples go to `clock-steps.jsonl` and `plumbing.jsonl`. |
| `vent_countdown` | Valve Board post-Launch auto-vent (VB `vent_countdown.h`, `post_launch_vent_rule.h`). Run with `--mode hitl --nodes gateway,actuator,valve,daq --extra-probes g_sim_vent_state --sched '{"gbc0":120,"gbc1":420}'`: the station reaches Armed and Launches at least 25 s before `gbc0`; the GB CAN (the umbilical, the only GS path to the VB here) is cut from `gbc0` to `gbc1`. The VB vents at `vent_due_s` = max(Launch + 240 s, `gbc0` + 150 s, Launch + 60 s): 4 minutes after Launch, at least 150 s after its last heartbeat, never within the burn guard. With the link back more than 10 s after that the VB must start counting about 5 s into the cut (link lost, the time left to `vent_due_s`), close PILOT and open Vent and Dump within 3 s of `vent_due_s`, stay vented and report "auto-vented" once the link is back. A shorter cut (e.g. `gbc1` = `gbc0` + 60) must cancel the countdown once heartbeats return and never vent, checked until `vent_due_s` + 25 s. No Landed reaches the VB during the cut and one told before it is ignored, so the 5 s-after-Landed vent is left to the VB host tests. The VB state comes from the `g_sim_vent_state` probe (state, triggers, remaining s; one sample per virtual second). The launch continuity input is a static pin in the simulator, so only the link-loss trigger is driven. |
| `stale_auto_abort` | A GB CAN cut (`gbc0`/`gbc1`) raises the Normal-mode automatic Abort while the radio is saturated. If GB returns before 30 s, the abort is retired by age with its cause cleared. If GB stays offline (60 s or more), it is not retired by age, and an operator Clear retires it. In both cases the AV bay never aborts afterwards. An automatic Abort leaves the station's flight state alone, so the scenario detects it by `gse.automatic_abort_claimed` (an operator Abort shows as flight_state 15). |
| `gse_flows` | Operator GSE flows (see below). |
| `pyro_paths` | HITL, with `--rrls --radio-trace`: operator Deploy/Expand parachute commands every 5-6.5 s (one Ordered retry window apart) under the normal background load plus a managed-variable query every 3 s, first on the direct GS-RF path, then with the direct path cut (`cut0`) over the RRLS relay, then after it returns (`cut1`). It checks the relay engages within 6 s, an Abort over the relay and over the direct path reaches the AV bay within `--abort-bound-ms`, the relay hands back within 20 s, the RRLS is present and RRLS-issued queries arrive within 1 s. `scripts/analyze-pyro-latency.py <run>` decodes the traces with the SDK and gives per-hop latency to the FC's acknowledgement (see `docs/rfd-radio-model-audit.md`). Schedule: `{"hostrb":s,"cut0":s,"cut1":s}`. |
| `vb_stale` | No Valve Board stale-sensor [S] warning during an outage or within 10 s of the VB coming back. The outage is either a VB power cycle (`vbrb`, a scheduled reboot) or a VB CAN cut (`vbc0`/`vbc1`). An injected F fault inside the grace still warns. |

## Operator GSE flows (`gse_flows`)

`--scenario gse_flows --flows <list>` drives the station API exactly as the operator UI does, in the station
mode under test (`--mode normal|hitl|test_fire`), all seven boards on the faithful radio. Each flow is a step, so a
fault is recorded and the next flow still runs. Flows run in the order given, except that `cold_flow` always runs
before `fill`: its further nitrogen test starts by opening dump and vent for the empty-tank baseline, which
belongs before the tank holds a fill. Without `--flows` the run takes the full operator path for the mode:
`isolation,self_test,nitrogen,cold_flow,fill,turbocharge,manual_switch` (HITL: without `turbocharge`). The
station's tank is the operational flight sim's valve-driven plant (`F.plant_pressure`, `F.plant_mass`) fed from
the station's own AB/VB valve readbacks: nitrogen reaches the tank only after the nitrogen test starts, nitrous
only after the fill starts. The scenario sets the nitrogen target to 50 psi, the ceiling to 150 psi, the
cold-flow target to 40 psi and a 5 kg nitrous fill at a 100 psi nitrous target; `--gse-config` merges more
`gse.json` settings.

| Flow | What it asserts | Regression |
| --- | --- | --- |
| `isolation` | At prelaunch the self-test is held only by the isolation confirmation and `ValveSelfTest` is refused. `POST /api/gse/self-test-confirmation {"confirmed":true}` (the checkbox's request) is accepted, the station reports it confirmed and enables `ValveSelfTest`. | UI 790627f (the UI-side half is the frontend test below), GS 1f3dc40 (HITL 403) |
| `self_test` | The self-test runs and passes, every valve readback opens and closes, the confirmation is consumed, and a mode change is refused while it runs. | |
| `nitrogen` | The stepped nitrogen test passes (dumped at its hold, which ends at the tank's zero band) with the mode change refused while it runs. | GS 0be3424, 586f466 |
| `n2_override` | Instead of `nitrogen`: HITL: `/api/gse/status` has `nitrogen_override`, `StartFill` is refused before it, the override is available at rest, the dialog's `POST /api/gse/cold-flow/override` is accepted and `nitrogen_override.active` follows; `fill` then shows the gated fill running. Normal and test fire use the same route as the operational cold-flow override (after `self_test`). | GS c56bd8c, UI acbc3a2/d8e64fe |
| `fill` | `StartFill` is accepted (HITL included, at the configured nitrous target under the 150 psi ceiling), the nitrous valve readback opens, the fill reaches its mass target, a mode change is refused while it runs, and the settled fill holds without a valve fault. | GS 6b48a14, 74af95e |
| `turbocharge` | When the station offers Turbocharge, a mode change is refused while it runs, and Cancel fill ends it. Otherwise recorded under `not_reached`. | GS 0be3424 |
| `cold_flow` | A further nitrogen test handed to cold flow at its hold; a mode change is refused while cold flow runs (the station names it as a running sequence), and cold flow cancels. | GS 0be3424 |
| `manual_switch` | Two manual Dump commands, then a mode round trip succeeds (the manual-control latch does not hold it). | GS 322cfd8 |
| `challenge` | A mode round trip at rest. | GS f061992 |
| `rules_hitl` | HITL: a mode change is allowed in the NitrogenFill phase and while Aborted; after Launch in Armed it is refused for the pending Launch or the countdown (`launch-mode-gate.jsonl`), then the launch is reset. | GS 0be3424/322cfd8 |
| `dismissals` | After an Abort every shown board has an active error, `dismissible` in HITL on every board and in no other mode (test fire hides AV-bay aborts). Alerts are acknowledged and the acknowledgement comes back on a new websocket. The UI keys a dismissal by (board, `timestamp_ms`); those keys must not change after a websocket reconnect, an AV-bay radio drop (`sched` `cut0`/`cut1`) or a station power cycle (`gsrb`). | GS 8215ce7, UI 5090cf4/69165ff/c280bb7 |

Every mode switch (here and in `mode_switch`) also checks the review challenge and the confirmation receipt
against a mirror of the UI's `station_mode_contract` (a challenge without `"version": 2` is what the UI rejected
as "Unsupported mode challenge"), and saves the live replies to `contract-live/<label>/`. With
`--ui-contract <Seds-Ground-Station-Frontend checkout>` the run then decodes each capture with the UI's own types
(`cargo test live_station_mode`, log in `contract-live/<label>/ui-decode.log`).

Frontend-only faults are covered in Seds-Ground-Station-Frontend against GroundStation26 contract fixtures:
`isolation_checkbox_confirmation_reaches_the_station_as_the_backend_decodes_it` (the checkbox's request leaves the
UI and matches `requests/gse-self-test-confirmation`) and
`hitl_dismissals_cover_every_board_and_survive_a_reload_on_errors_and_connection_status` (on
`board-abort/status-hitl`).

Example (Renode hangs in about half of the runs; retry a run whose virtual clock stalls for 150 s):

    scripts/test-full-network.py --scenario gse_flows --mode hitl \
        --radio rfd-faithful --rfd-global-retries 1 --rfd-modem 0= --faithful-time 20 --ui-contract ../Seds-Ground-Station-Frontend \
        --cohort <seven built boards> --image <firmware-sim image> --evidence runs/fill-hitl

## Calibration

The bench snapshot covers 60 s in Normal mode at Idle, all boards, RRLS off. On rocket_comms it shows:
- about 1,135 rx and 392 tx frames per minute, 346 of them RELIABLE_ACK;
- tx_len growing about 12 frames/s;
- refusals dominated by control_budget.

The seven-board faithful sim on GS aed4351 at pace 20 measured over 95 virtual s:

| Extra copies | rx/min | tx/min | ACK/min | HEARTBEAT/min | tx_len growth/s | Launch-proof fresh |
| ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 0 | 1029 | 549 | 280 | 64 | 0.83 | all boards |
| 3 | 736 | 557 | 246 | 64 | 0.76 | 10-45 % per board |
| 10 | 180 | 410 | 16 | 64 | 0.46 | 0-17 % per board |

Station tx stays at 6.4-9 frames/s on every row, which is the 100 + 55 ms pacing cap. The uplink and ACK volume
come closest to the bench with 0 to 3 extra copies; the default is 3.

Differences from the bench that remain:
- Heartbeat and time sync reach the air in the sim but almost never on the Pi.
- tx_len grows about 15 times faster on the Pi.
- The refusal mix differs: control_budget on the Pi, large_frame_reservation in the sim.

That refusal mix suggests the snapshot came from a station older than aed4351.

## Known issue

About 40 % of the faithful runs with RF 74e78f4 and the RF modem model (`--rfd-modem 0=`) hung in Renode.
- The hang came right after `SEDS_BAY_SAMPLE_DONE 9`: every machine was resumed, but `RunFor` never returned.
- The station stayed responsive.
- The cause is not yet known.
- Runs with the older RF, and other runs with the same heads, completed.

## Continuity and Abort readback

`--scenario faithful_cycles` runs `faithful`, then repeats Reset all, operator Abort and Clear GSE abort until
`--abort-cycles` (default 3) Aborts have been sent. Reset all is retried up to six times. It checks that every Clear
and every Reset all succeeds. Poll `/api/board-recovery/status` during the run for per-board Abort readback.
`--extra-probes g_sim_imu_publish_attempts,g_sim_avionics_telemetry_radio_egress,...` samples additional firmware
symbols as memory probes (SIM_TEST builds expose the stage counters).

Analysis:
- `scripts/analyze-telemetry-continuity.py RUN [--assert-targets]` gives per-stream delivery and receive-gap
  percentiles from the GS recording. The targets are 5 Hz AV-bay gap p95 <= 500 ms with >= 95 % delivered, and 1 Hz
  <= 1.5 s with >= 98 %.
- `scripts/analyze-radio-air-budget.py DECODED FROM TO` gives offered air per packet type and direction (UART bytes +
  20 B framing, x2 copies, over 64 kbit/s), from `decode-radio-trace.py` output.
- `scripts/analyze-radio-stage-loss.py DECODED FROM TO` gives RF-TX unique and copies vs GS-RX per stream, and the RF
  reliable ACK round trip.

On this model with drain registers and S5 proven, the full AV bay offered about 81 % of the air without carrier
sense (about 30 % GS->RF loss, FC IMU 75 % delivered, Reset all refused). With `--rfd-carrier-sense always` it
offered about 59 % (no loss, FC IMU 98 %, gap p95 457 ms, Reset all 3/3).

