#!/usr/bin/env python3
"""FC watchdog reset in flight: retained RAM, resume, one drogue.

Runs the real Flight Computer image alone in the bay on the deterministic
flight profile (scripts/flight_profile.py, read by the Renode BMP390/BMI088
models). The FC image carries the sim-only
scripts/fixtures/fc-sim-inflight-launch.patch hook: on a power-on boot it
delivers Postinit and then Launch like accepted network commands at
SIM_SELF_LAUNCH_MS, and it keeps the ground heartbeat fresh in place of the
station. A watchdog boot sends nothing. Such an image must never be flashed:
--fc-checkout builds it with scripts/build-fc-sim-image.py in a throwaway copy
inside the evidence folder (SEDS_FIRMWARE_SIM_TEST=1); --flight reuses a tree
that helper built, and refuses any other.

Between liftoff and apogee (default T+12 s, in coast) the bay resets the FC
with an IWDG cause (topology reboot `"cause": "watchdog"`): RCC keeps
IWDGRSTF, SRAM and the RTC backup domain keep their contents. The run then
continues past apogee and the drogue, and stops long before the main
altitude, so the only deployment the window allows is the drogue.

PASS needs every check below:
  - before the reset the FC flew (Ascent or Coast, never Apogee) and had
    committed watchdog checkpoints into the retained record, with no
    deployment yet;
  - retained RAM survived: right after the reset the retained record still
    holds a sealed flight checkpoint whose sequence is not older than the
    last one seen before the reset, and the FC read IWDGRSTF;
  - the FC resumed (g_fc_watchdog_resumed 1, rejected 0) in flight: no
    sample after the reset shows Startup, Postinit, Armed or Launch, the
    state never goes backwards, and it reaches Descent;
  - the drogue fired exactly once: one pulse after the reset, none before,
    the deployment journal holds the drogue bit only and Parachute_Deployed
    is set.

usage: test-fc-inflight-watchdog.py EVIDENCE (--fc-checkout FC_CHECKOUT [--fc-ref HEAD] | --flight SIM_FC_TREE)
       --image IMAGE [--launch-ms 30000] [--reset-t-plus-s 12] [--after-apogee-s 30]
       [--reset-cause watchdog|cold]

--reset-cause cold is the negative control: the same reset without the IWDG
cause starts the FC cold, which must fail the checks.
"""
import argparse, json, os, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
STATES = ['Startup', 'Postinit', 'Armed', 'Launch', 'Ascent', 'Coast', 'Apogee', 'Descent', 'Reefing', 'Landed',
          'Recovery']
ASCENT, COAST, APOGEE, DESCENT = 4, 5, 6, 7
LAUNCH_REQUESTED, PARACHUTE_DEPLOYED = 1 << 9, 1 << 10
IWDGRSTF = 1 << 29  # RCC_RSR on STM32H5
# fc_watchdog_recovery.c `retained`: stop_seal, flight_record[2] (7 words +
# 2048-byte payload), action_record[2] (5 words).
FLIGHT_RECORD = 7 * 4 + 2048
RECORD_SEAL, ACTION_SEAL = 0x46575231, 0x46414331
RETAINED = {'retained_stop_seal': 0,
            'retained_flight0_seal': 4, 'retained_flight0_sequence': 8,
            'retained_flight1_seal': 4 + FLIGHT_RECORD, 'retained_flight1_sequence': 8 + FLIGHT_RECORD,
            'retained_action0_seal': 4 + 2 * FLIGHT_RECORD, 'retained_action0_actions': 16 + 2 * FLIGHT_RECORD,
            'retained_action0_sequence': 8 + 2 * FLIGHT_RECORD,
            'retained_action1_seal': 24 + 2 * FLIGHT_RECORD, 'retained_action1_actions': 36 + 2 * FLIGHT_RECORD,
            'retained_action1_sequence': 28 + 2 * FLIGHT_RECORD}
PROBES = [('fc_state', 'sm'), ('fc_config_flags', 'g_conf'),
          ('fc_deployment_pulses', 'g_deployment_pulse_completions'),
          ('fc_watchdog_resumed', 'g_fc_watchdog_resumed'),
          ('fc_watchdog_resume_rejected', 'g_fc_watchdog_resume_rejected'),
          ('fc_watchdog_checkpoints', 'g_fc_watchdog_checkpoints'),
          ('fc_watchdog_resume_gap_ms', 'g_fc_watchdog_resume_gap_ms'),
          ('fc_reset_flags', 'g_watchdog_reset_flags'),
          ('fc_watchdog_feeds', 'g_watchdog_feed_count'),
          ('fc_watchdog_missing', 'g_watchdog_missing_mask'),
          ('hal_milliseconds', 'uwTick')]
OPTIONAL_PROBES = [('fc_watchdog_resume_check', 'g_fc_watchdog_resume_check')]


def symbols(elf):
    out = subprocess.run(['arm-none-eabi-nm', str(elf)], check=True, capture_output=True, text=True).stdout
    return {line.split()[2] for line in out.splitlines() if len(line.split()) == 3}


def artifact_layout(root):
    """sim/board.json with the artifacts in the folder the sim build used:
    build/Release-SimTest for FC trees that keep simulator images there
    (scripts/build-fc-sim-image.py), else build/Release."""
    layout = json.loads((root / 'sim' / 'board.json').read_text())
    if (root / 'build' / 'Release-SimTest').is_dir():
        for key, value in layout.get('artifacts', {}).items():
            parts = Path(value).parts
            if len(parts) >= 3 and parts[:2] == ('build', 'Release'):
                layout['artifacts'][key] = str(Path('build', 'Release-SimTest', *parts[2:]))
    return layout


def flight_layout(root):
    layout = artifact_layout(root)
    names = symbols(root / layout['artifacts']['elf'])
    probes = [p for p in layout['execution'].get('memory_probes', [])
              if 'stack' in p['name'] and p.get('symbol') in names]
    wanted = PROBES + [p for p in OPTIONAL_PROBES if p[1] in names]
    missing = [symbol for _, symbol in wanted if symbol not in names] + (['retained'] if 'retained' not in names else [])
    if missing:
        raise SystemExit(f'FC ELF lacks probe symbols {missing}')
    probes += [{'name': n, 'symbol': s} for n, s in wanted]
    probes += [{'name': n, 'symbol': 'retained', 'byte_offset': o} for n, o in RETAINED.items()]
    layout['execution']['memory_probes'] = probes
    layout['execution']['memory_probe_warmup_samples'] = 3
    return layout


def samples(diagnostics):
    """Every probe's samples, by name, from the finished bay probe dump."""
    dumps = sorted(d for d in diagnostics.glob('bay-*') if not d.name.startswith('bay-live-'))
    if not dumps or not (dumps[-1] / 'memory-probes.txt').exists():
        return None
    found, lines = {}, (dumps[-1] / 'memory-probes.txt').read_text().splitlines()
    for head, value in zip(lines, lines[1:]):
        parts = head.split()
        if len(parts) == 4 and parts[0] == 'SEDS_BAY_PROBE' and parts[1] == 'flight':
            found.setdefault(parts[2], {})[int(parts[3])] = int(value, 16)
    return {name: [values.get(i) for i in range(max(values) + 1)] for name, values in found.items()}


def newest_sealed(series, index):
    """Sequence of the newest sealed flight checkpoint at one sample, or None."""
    sealed = [series[f'retained_flight{slot}_sequence'][index] for slot in (0, 1)
              if series[f'retained_flight{slot}_seal'][index] == RECORD_SEAL]
    return max(sealed, key=lambda s: (s - sealed[0]) & 0xFFFFFFFF) if sealed else None


def journal_actions(series, index):
    """Actions of the newest valid-looking deployment journal record."""
    records = [(series[f'retained_action{slot}_sequence'][index], series[f'retained_action{slot}_actions'][index])
               for slot in (0, 1) if series[f'retained_action{slot}_seal'][index] == ACTION_SEAL]
    return max(records)[1] if records else None


def check(series, reset_index):
    """(failures, summary). reset_index: first sample taken after the reset."""
    def at(name, index):
        return series[name][index]
    state = [None if v is None else v & 0xFF for v in series['fc_state']]
    before, after = range(0, reset_index), range(reset_index, len(state))
    last = reset_index - 1
    checks = []
    checks.append(('FC was in Ascent or Coast at the reset, never past it',
                   state[last] in (ASCENT, COAST) and all(s is not None and s < APOGEE for s in state[:reset_index])))
    checks.append(('FC had launched before the reset', bool(at('fc_config_flags', last) & LAUNCH_REQUESTED)))
    checks.append(('watchdog checkpoints were committed before the reset', (at('fc_watchdog_checkpoints', last) or 0) > 0))
    checks.append(('no deployment before the reset',
                   all((at('fc_deployment_pulses', i) or 0) == 0 for i in before) and journal_actions(series, last) == 0))
    sealed_before, sealed_after = newest_sealed(series, last), newest_sealed(series, reset_index)
    checks.append(('retained RAM kept the sealed flight checkpoint across the reset',
                   sealed_before is not None and sealed_after is not None
                   and ((sealed_after - sealed_before) & 0xFFFFFFFF) < 0x80000000))
    checks.append(('FC read an IWDG reset cause', bool((at('fc_reset_flags', reset_index) or 0) & IWDGRSTF)))
    checks.append(('FC resumed the flight (resumed 1, rejected 0)',
                   at('fc_watchdog_resumed', len(state) - 1) == 1 and at('fc_watchdog_resume_rejected', len(state) - 1) == 0))
    post = [state[i] for i in after]
    checks.append(('no re-arm or re-launch: no Startup/Postinit/Armed/Launch after the reset',
                   all(s is not None and s >= ASCENT for s in post)))
    checks.append(('state never went backwards after the reset', all(b >= a for a, b in zip(post, post[1:]))))
    checks.append(('FC reached Descent', bool(post) and post[-1] >= DESCENT))
    end = len(state) - 1
    pulses_after = at('fc_deployment_pulses', end) or 0
    checks.append(('drogue fired exactly once (one pulse after the reset, journal drogue only, Parachute_Deployed)',
                   pulses_after == 1 and journal_actions(series, end) == 1
                   and bool(at('fc_config_flags', end) & PARACHUTE_DEPLOYED)))
    summary = {
        'reset_index': reset_index,
        'states': [STATES[s] if s is not None and s < len(STATES) else s for s in state],
        'checkpoints_before': at('fc_watchdog_checkpoints', last),
        'sealed_sequence_before': sealed_before, 'sealed_sequence_after': sealed_after,
        'reset_flags_after': None if at('fc_reset_flags', reset_index) is None else hex(at('fc_reset_flags', reset_index)),
        'resumed': at('fc_watchdog_resumed', end), 'resume_rejected': at('fc_watchdog_resume_rejected', end),
        'resume_gap_ms': at('fc_watchdog_resume_gap_ms', end),
        'resume_check': (series.get('fc_watchdog_resume_check') or [None] * (end + 1))[end],
        'pulses_end': pulses_after, 'journal_actions_end': journal_actions(series, end),
        'config_flags_end': None if at('fc_config_flags', end) is None else hex(at('fc_config_flags', end)),
        'checks': {name: ok for name, ok in checks},
    }
    return [name for name, ok in checks if not ok], summary


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('evidence', type=Path)
    source = ap.add_mutually_exclusive_group(required=True)
    source.add_argument('--fc-checkout', type=Path, help='FC git checkout: a sim-only copy is built from it')
    source.add_argument('--flight', type=Path, help='an FC tree scripts/build-fc-sim-image.py built')
    ap.add_argument('--fc-ref', default='HEAD')
    ap.add_argument('--image', required=True)
    ap.add_argument('--launch-ms', type=int, default=30000, help='SIM_SELF_LAUNCH_MS of the sim-only image')
    ap.add_argument('--reset-t-plus-s', type=int, default=12)
    ap.add_argument('--after-apogee-s', type=int, default=30)
    ap.add_argument('--simulator-root', type=Path)
    ap.add_argument('--reset-cause', choices=('watchdog', 'cold'), default='watchdog',
                    help='cold: negative control, a reset with no IWDG cause must fail the checks')
    args = ap.parse_args()
    out = args.evidence.resolve(); out.mkdir(parents=True)
    config, diagnostics = out / 'config', out / 'diagnostics'
    config.mkdir()
    for sub in ('', 'temp', 'state', 'flight'):
        (diagnostics / sub).mkdir(mode=0o777, exist_ok=True); (diagnostics / sub).chmod(0o777)
    flight = diagnostics / 'flight'
    subprocess.run([sys.executable, str(HERE / 'flight_profile.py'), '--out', str(flight), '--tail-s', '60'],
                   check=True, stdout=(out / 'profile-generator.log').open('w'))
    profile = json.loads((flight / 'flight-profile.json').read_text())
    t0_ms = args.launch_ms + 500
    (flight / 'launch-anchor.txt').write_text(str(t0_ms))
    apogee_ms = int(profile['events_s']['apogee_s'] * 1000)
    if not 0 < args.reset_t_plus_s * 1000 < apogee_ms:
        raise SystemExit(f'reset T+{args.reset_t_plus_s} s is not between liftoff and apogee (T+{apogee_ms / 1000:.1f} s)')
    if args.after_apogee_s * 1000 >= int(profile['events_s']['main_s'] * 1000) - apogee_ms:
        raise SystemExit('the run would reach the main deployment altitude')
    sample_count = (t0_ms + apogee_ms + args.after_apogee_s * 1000) // 1000
    after_sample = (t0_ms + args.reset_t_plus_s * 1000) // 1000
    if args.fc_checkout:
        root = out / 'fc-sim-build'
        subprocess.run([sys.executable, str(HERE / 'build-fc-sim-image.py'), str(args.fc_checkout), str(root),
                        '--ref', args.fc_ref, '--self-launch-ms', str(args.launch_ms)], check=True)
    else:
        root = args.flight.resolve()
        marker = root / 'SIM-ONLY-DO-NOT-FLASH.txt'
        if not marker.exists():
            raise SystemExit(f'{root} was not built by scripts/build-fc-sim-image.py; use --fc-checkout')
        if f'SIM_SELF_LAUNCH_MS {args.launch_ms})' not in marker.read_text():
            raise SystemExit(f'{root} was not built with SIM_SELF_LAUNCH_MS {args.launch_ms}: {marker.read_text()}')
    (config / 'flight.json').write_text(json.dumps(flight_layout(root), indent=1))
    topology = {
        'name': 'fc-inflight-watchdog', 'quantum_seconds': 0.0001, 'virtual_time_ms': sample_count * 1000,
        'sample_count': sample_count, 'enforce_end_drop': False, 'assertions': [], 'host_log_assertions': [],
        'reboots': [{'node': 'flight', 'after_sample': after_sample, 'cause': args.reset_cause}],
        'nodes': [{'name': 'flight', 'layout': '/simulation/flight.json', 'firmware_root': '/nodes/flight'}],
        'links': [], 'host_nodes': [],
    }
    (config / 'topology.json').write_text(json.dumps(topology, indent=1))
    name = f'seds-fc-inflight-wdg-{os.getpid()}'
    command = ['docker', 'run', '--rm', '--name', name, '--cpus', '4', '--memory', '8g', '--pids-limit', '512',
               '--network', 'none', '--group-add', str(os.getgid()),
               '-e', 'TMPDIR=/diagnostics/temp', '-e', 'FIRMWARE_SIM_DIAGNOSTICS_DIR=/diagnostics',
               '-e', 'SEDS_FLIGHT_PROFILE=/diagnostics/flight/flight-profile.csv',
               '-e', 'SEDS_FLIGHT_LAUNCH=/diagnostics/flight/launch-anchor.txt',
               '-v', f'{config}:/simulation:ro', '-v', f'{diagnostics}:/diagnostics', '-v', f'{root}:/nodes/flight:ro']
    if args.simulator_root:
        sim = args.simulator_root.resolve()
        command += ['-v', f'{sim / "target/release/firmware-sim"}:/usr/local/bin/firmware-sim:ro',
                    '-v', f'{sim / "renode"}:/opt/firmware-sim/renode:ro']
    command += [args.image, 'bay', '--topology', '/simulation/topology.json']
    (out / 'command.json').write_text(json.dumps(command, indent=1))
    with (out / 'simulator.log').open('wb') as log:
        rc = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT).returncode
    subprocess.run(['docker', 'run', '--rm', '-v', f'{out}:/e', 'debian:bookworm-slim', 'chmod', '-R', 'a+rX', '/e'],
                   check=False)
    series = samples(diagnostics)
    if series is None:
        failures, summary = ['no FC probe samples in the bay diagnostics'], {}
    else:
        (out / 'probes.json').write_text(json.dumps(series))
        failures, summary = check(series, after_sample)
    summary.update(bay_rc=rc, failures=failures, reset_after_sample=after_sample, sample_count=sample_count)
    (out / 'result.json').write_text(json.dumps(summary, indent=1))
    for failure in failures:
        print(f'check failed: {failure}')
    print(f'fc in-flight {args.reset_cause} reset at T+{args.reset_t_plus_s} s: bay rc={rc}, '
          f'{"FAILED" if rc or failures else "PASSED"}: {json.dumps({k: v for k, v in summary.items() if k not in ("states", "checks")})}')
    print('states:', ' '.join(str(s) for s in summary.get('states', [])))
    return 1 if rc or failures else 0


if __name__ == '__main__':
    sys.exit(main())
