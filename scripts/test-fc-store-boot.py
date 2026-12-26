#!/usr/bin/env python3
"""Flight Computer FLIGHT_COMMAND after a factory flash over a used persistent store.

Bench fault: after a full factory flash the FC refused every FLIGHT_COMMAND
(network_flight_commands_received 0, g_reliable_refusal_count rising,
controls_ready 0, recovery floor state 3, 7 store errors). The factory image
ends before the LaunchCore store, so the part keeps whatever a power loss
inside an earlier store write left there.

This starts the FC from the flash a factory flash leaves over a chosen store
(`dfu_factory_flash.retained_image`, flash status cleared by the reset an
ST-Link flash ends with), links it with RF, Power Board and the GroundStation
on the RF radio, and lets the GroundStation send its full-bay FLIGHT_COMMAND.

  virgin                    erased store (a part that never ran firmware)
  interrupted_provisioning  bank 0 erased with its header, no commit word
  interrupted_compaction    healthy bank 0, bank 1 prepared and never committed
  torn_append               healthy bank 0 ending in half a record

--expect accept requires the FC to receive and accept the command with a
ready store; --expect refuse requires the bench fault (no command received,
refusals counted, store not ready).

usage: test-fc-store-boot.py EVIDENCE --mode MODE --rf ROOT:SUBDIR --pb ROOT:SUBDIR
       --flight ROOT:SUBDIR --image IMAGE [--expect accept|refuse]
"""
import argparse, importlib.util, json, os, struct, subprocess, sys, tempfile, threading, zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('avbay', HERE / 'test-av-bay-flow.py')
avbay = importlib.util.module_from_spec(spec); spec.loader.exec_module(avbay)

MODES = ('virgin', 'interrupted_provisioning', 'interrupted_compaction', 'torn_append')
BANK_MAGIC, RECORD_MAGIC, COMMITTED = 0x4C435042, 0x4C435052, 0x434F4D4D
BRGE, UGLW, BUZZ = 0x42524745, 0x55474C57, 0x42555A5A
FC_PROBES = [('network_flight_commands_received', 'g_network_flight_commands_received'),
             ('network_flight_commands_accepted', 'g_network_flight_commands_accepted'),
             ('reliable_refusals', 'g_reliable_refusal_count'),
             ('persistent_store_errors', 'g_persistent_store_errors'),
             ('store_controls_ready', 'controls_ready'),
             ('recovery_floor_state', 'floor_state')]
# controls_ready (bool) and floor_state (uint8_t) are one-byte statics. Memory
# probes now read them at their ELF symbol size (one byte); older simulators
# read a 32-bit word whose other bytes belong to neighbouring variables (bench:
# controls_ready word 0x01020101), so they are still checked here on the low
# byte of each sample.
BYTE_PROBES = ('store_controls_ready', 'recovery_floor_state')


def byte_samples(diagnostics):
    """Low byte of every flight sample of BYTE_PROBES from the bay probe dump."""
    dumps = sorted(d for d in diagnostics.glob('bay-*') if not d.name.startswith('bay-live-'))
    if not dumps or not (dumps[-1] / 'memory-probes.txt').exists():
        return None
    samples, lines = {name: {} for name in BYTE_PROBES}, (dumps[-1] / 'memory-probes.txt').read_text().splitlines()
    for head, value in zip(lines, lines[1:]):
        parts = head.split()
        if len(parts) == 4 and parts[0] == 'SEDS_BAY_PROBE' and parts[1] == 'flight' and parts[2] in samples:
            samples[parts[2]][int(parts[3])] = int(value, 16) & 0xFF
    return {name: [values[i] for i in sorted(values)] for name, values in samples.items()}


def check_bytes(samples, expect):
    """Failures of the byte-wide store checks over samples 1..last."""
    if samples is None or not all(samples.values()):
        return ['no flight byte-probe samples in the bay diagnostics']
    ready, floor = samples['store_controls_ready'][1:], samples['recovery_floor_state'][1:]
    if expect == 'accept':
        checks = [('FC store reached controls_ready', all(v == 1 for v in ready), ready),
                  ('FC recovery floor is healthy (state 1 or 2)', all(v in (1, 2) for v in floor), floor)]
    else:
        checks = [('FC store is not ready', all(v == 0 for v in ready), ready),
                  ('FC recovery floor latched failed (state 3)', all(v == 3 for v in floor), floor)]
    return [f'{name}: low bytes {values}' for name, ok, values in checks if not ok]


def crc(data):
    return zlib.crc32(data) & 0xFFFFFFFF


def align(n, width):
    return (n + width - 1) // width * width


def bank_header(generation, committed):
    head = struct.pack('<IHHI', BANK_MAGIC, 1, 20, generation)
    return head + struct.pack('<I', crc(head)) + struct.pack('<I', COMMITTED if committed else 0xFFFFFFFF)


def record(key, sequence, value, width):
    head = struct.pack('<IIIHHI', RECORD_MAGIC, key, sequence, len(value), 0, crc(value))
    body = head + struct.pack('<I', crc(head)) + value
    return body + b'\xff' * (align(len(body), width) - len(body))


def store_image(mode, bank, width):
    """LaunchCore journal bytes (two banks) for one store state."""
    banks = [bytearray(b'\xff' * bank), bytearray(b'\xff' * bank)]
    def put(index, offset, data):
        banks[index][offset:offset + len(data)] = data
    first = align(20, width)
    if mode == 'interrupted_provisioning':
        put(0, 0, bank_header(1, False)[:16])
    elif mode != 'virgin':
        put(0, 0, bank_header(1, True))
        offset = first
        for sequence, (key, value) in enumerate([(BRGE, struct.pack('<Q', 5)), (UGLW, b'\x01')], 1):
            data = record(key, sequence, value, width); put(0, offset, data); offset += len(data)
        if mode == 'interrupted_compaction':
            put(1, 0, bank_header(2, False)[:16])
        else:  # power lost after the first programming unit of the next record
            put(0, offset, record(BUZZ, 3, b'\x01', width)[:width])
    return bytes(banks[0] + banks[1])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('evidence', type=Path)
    ap.add_argument('--mode', choices=MODES, required=True)
    ap.add_argument('--expect', choices=('accept', 'refuse'), default='accept')
    ap.add_argument('--rf', required=True); ap.add_argument('--pb', required=True)
    ap.add_argument('--flight', required=True); ap.add_argument('--image', required=True)
    ap.add_argument('--simulator-root', type=Path)
    ap.add_argument('--virtual-ms', type=int, default=60000)
    ap.add_argument('--samples', type=int, default=12)
    args = ap.parse_args()
    out = args.evidence.resolve(); out.mkdir(parents=True)
    config = out / 'config'; config.mkdir()
    diagnostics = out / 'diagnostics'
    for sub in ('', 'temp', 'state'):
        (diagnostics / sub).mkdir(mode=0o777, exist_ok=True); (diagnostics / sub).chmod(0o777)
    retained_dir = tempfile.TemporaryDirectory(prefix='fc-store-boot-')
    os.chmod(retained_dir.name, 0o755)
    roots = {name: (Path(spec.rsplit(':', 1)[0]).resolve(), spec.rsplit(':', 1)[1])
             for name, spec in (('rf', args.rf), ('power', args.pb), ('flight', args.flight))}
    for name, (root, subdir) in roots.items():
        layout = avbay.layout_for(name, root, subdir)
        if name == 'flight':
            syms = avbay.symbols(root / layout['artifacts']['elf'])
            missing = [symbol for _, symbol in FC_PROBES if symbol not in syms]
            if missing:
                raise SystemExit(f'FC ELF lacks probe symbols {missing}')
            layout['execution']['memory_probes'] += [{'name': n, 'symbol': s} for n, s in FC_PROBES]
            memory = layout['memory']
            flash = bytearray(b'\xff' * memory['flash_size'])
            start = memory['persistent_data_base'] - memory['flash_base']
            width = memory.get('persistent_data_write_size', 16)
            flash[start:start + memory['persistent_data_size']] = store_image(
                args.mode, memory['persistent_data_size'] // 2, width)
            # The store image lives in a host temp dir mounted read-only at /retained, never in the FC root.
            retained = Path(retained_dir.name) / f'sim-store-{args.mode}.bin'
            retained.write_bytes(flash); retained.chmod(0o644)
            (out / retained.name).write_bytes(flash)
            # ST-Link programming ends with a reset: no inherited flash status.
            layout['dfu_factory_flash'] = {'handoff_flash_status': 0, 'retained_image': f'/retained/{retained.name}'}
        (config / f'{name}.json').write_text(json.dumps(layout, indent=1))
    (config / 'comms.json').write_text(json.dumps({'version': 1,
        'av_bay': {'interface': 'serial', 'port': '/dev/ttyAMA0', 'baud_rate': 115200, 'protocol': 'raw_uart'},
        'fill_box': {'interface': 'pico_fi_tcp', 'mode': 'server', 'address': '0.0.0.0:0', 'discovery': True}}))
    key, users = avbay.fixture_user()
    (config / 'users.json').write_text(json.dumps(users))
    last = args.samples - 1
    if args.expect == 'accept':
        assertions = [
            {'name': 'FC counted no store errors', 'node': 'flight', 'probe': 'persistent_store_errors', 'maximum': 0},
            {'name': 'FC received the GroundStation FLIGHT_COMMAND', 'node': 'flight', 'probe': 'network_flight_commands_received', 'minimum': 1},
            {'name': 'FC accepted the GroundStation FLIGHT_COMMAND', 'node': 'flight', 'probe': 'network_flight_commands_accepted', 'minimum': 1},
        ]
    else:
        assertions = [
            {'name': 'FC never received a FLIGHT_COMMAND', 'node': 'flight', 'probe': 'network_flight_commands_received', 'maximum': 0},
            {'name': 'FC refused the FLIGHT_COMMAND', 'node': 'flight', 'probe': 'reliable_refusals', 'minimum_gain': 1, 'from_sample': 0, 'to_sample': last},
        ]
    topology = {
        'name': f'fc-store-boot-{args.mode}', 'quantum_seconds': 0.0001, 'virtual_time_ms': args.virtual_ms,
        'sample_count': args.samples, 'enforce_end_drop': False, 'assertions': assertions,
        'host_log_assertions': [
            {'name': 'GroundStation discovered RF, PB and FC', 'node': 'groundstation', 'contains': 'FC,PB,RF'},
            {'name': 'GroundStation queued the FLIGHT_COMMAND', 'node': 'groundstation', 'contains': 'full-bay Flight Computer command queued'},
        ],
        'nodes': [{'name': k, 'layout': f'/simulation/{k}.json', 'firmware_root': f'/nodes/{k}'} for k in ('rf', 'power', 'flight')],
        'links': [
            {'name': 'avionics_can', 'kind': 'can', 'endpoints': [
                {'node': 'rf', 'peripheral': 'fdcan2', 'tx_probe': 'fdcan_tx_ok', 'rx_probe': 'fdcan_rx'},
                {'node': 'power', 'peripheral': 'fdcan2', 'tx_probe': 'fdcan_tx_ok', 'rx_probe': 'fdcan_rx'},
                {'node': 'flight', 'peripheral': 'fdcan1', 'tx_probe': 'fdcan_tx_ok', 'rx_probe': 'fdcan_rx'}]},
            {'name': 'rocket_radio', 'kind': 'radio', 'endpoints': [
                {'node': 'rf', 'peripheral': 'usart1', 'tx_probe': 'radio_tx_frames', 'rx_probe': 'radio_rx_frames'},
                {'node': 'groundstation', 'peripheral': 'av_bay'}]},
        ],
        'host_nodes': [{
            'name': 'groundstation', 'binary': '/usr/local/bin/groundstation_backend', 'cwd': '/opt/groundstation',
            'serial_links': [{'link': 'rocket_radio', 'env': 'GS_AV_BAY_SERIAL_PORT'}],
            'env': {'RUST_LOG': 'info', 'GS_DEBUG_PRINTS': '0', 'GS_SIMULATED_SERIAL_PTY': '1', 'GS_BIND_ADDRESS': '0.0.0.0:3000',
                    'GS_HTTPS_BIND_ADDRESS': 'off', 'GS_VIDEO_MANAGED': '0', 'GS_VIDEO_DISCOVERY': '0',
                    'GS_STATION_DISCOVERY_BIND': '127.0.0.1:0', 'GS_VIDEO_DISCOVERY_BIND': '127.0.0.1:0', 'GS_SIM_MODE': '0',
                    'GS_COMMS_LINK_CONFIG': '/simulation/comms.json', 'GS_LAYOUT_PATH': '/opt/groundstation/backend/layout/layout.json',
                    'GS_HEARTBEAT_PERIOD_MS': '500', 'GS_SIM_NETWORK_EPOCH_MS': '1767225600000', 'GS_SIM_WALL_FRESHNESS_SCALE': '30',
                    'GS_SIM_EXPECT_DISCOVERY_NODES': 'FC,PB,RF', 'GS_SIM_VALIDATE_FLIGHT_COMMAND': '1',
                    'GS_USERS_FILE': '/simulation/users.json'}}],
    }
    (config / 'topology.json').write_text(json.dumps(topology, indent=1))
    for name in ('gs-data', 'gs-backend-data'):
        (out / name).mkdir(mode=0o777); (out / name).chmod(0o777)
    name = f'seds-fcstore-{os.getpid()}'
    network = name + '-net'
    subprocess.run(['docker', 'network', 'create', '--internal', network], check=True, capture_output=True)
    command = ['docker', 'run', '--rm', '--name', name, '--cpus', '4', '--memory', '12g', '--pids-limit', '512', '--network', network,
               '--group-add', str(os.getgid()), '-e', 'TMPDIR=/diagnostics/temp', '-e', 'FIRMWARE_SIM_DIAGNOSTICS_DIR=/diagnostics',
               '-v', f'{config}:/simulation:ro', '-v', f'{retained_dir.name}:/retained:ro', '-v', f'{diagnostics}:/diagnostics',
               '-v', f'{out / "gs-data"}:/opt/groundstation/data', '-v', f'{out / "gs-backend-data"}:/opt/groundstation/backend/data']
    if args.simulator_root:
        sim = args.simulator_root.resolve()
        command += ['-v', f'{sim / "target/release/firmware-sim"}:/usr/local/bin/firmware-sim:ro',
                    '-v', f'{sim / "renode"}:/opt/firmware-sim/renode:ro']
    for node, (root, _) in roots.items():
        command += ['-v', f'{root}:/nodes/{node}:ro']
    command += [args.image, 'bay', '--topology', '/simulation/topology.json']
    (out / 'command.json').write_text(json.dumps(command, indent=1))
    try:
        with (out / 'simulator.log').open('wb') as log:
            rc = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT).returncode
    finally:
        subprocess.run(['docker', 'network', 'rm', network], capture_output=True)
        retained_dir.cleanup()
    subprocess.run(['docker', 'run', '--rm', '-v', f'{out}:/e', 'debian:bookworm-slim', 'chmod', '-R', 'a+rX', '/e'], check=False)
    samples = byte_samples(diagnostics)
    failures = check_bytes(samples, args.expect)
    (out / 'byte-probes.json').write_text(json.dumps(samples, indent=1))
    for failure in failures:
        print(f'byte check failed: {failure}')
    print(f'fc store boot {args.mode} expect={args.expect}: bay rc={rc}, byte checks '
          f'{"failed" if failures else "passed"}: {samples}')
    return 1 if rc or failures else 0


if __name__ == '__main__':
    sys.exit(main())
