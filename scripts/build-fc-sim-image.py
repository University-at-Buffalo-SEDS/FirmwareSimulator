#!/usr/bin/env python3
"""Build a simulator-only Flight Computer image in a throwaway copy.

The FC sim hooks in scripts/fixtures (fc-sim-inflight-launch.patch for the
current FC, fc-sim-self-launch.patch for FC trees that still have
Core/Src/recovery.c) launch the FC by itself after every power-on; the
in-flight one also keeps the ground heartbeat fresh. Such an image must never
be flashed, so this never touches a checkout:

  1. exports REF of the FC checkout (git archive) into OUT, a new folder
     outside the checkout;
  2. applies the patch and writes Core/Inc/fc_sim_launch_config.h with
     SIM_SELF_LAUNCH_MS (the patch has no default and refuses to compile
     without that header and without SEDS_FIRMWARE_SIM_TEST=1);
  3. builds it with SEDS_FIRMWARE_SIM_TEST=1 (`build.py build --release
     --no-sign`) and leaves SIM-ONLY-DO-NOT-FLASH.txt beside the build.

usage: build-fc-sim-image.py FC_CHECKOUT OUT [--ref HEAD] [--patch PATCH]
       [--self-launch-ms 30000]
"""
import argparse, os, re, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_PATCH = HERE / 'fixtures' / 'fc-sim-inflight-launch.patch'
MARKER = 'SIM-ONLY-DO-NOT-FLASH.txt'


def check_out_dir(checkout, out):
    """Refuse an existing OUT or one inside the checkout: the copy must be throwaway."""
    checkout, out = Path(checkout).resolve(), Path(out).resolve()
    if out.exists():
        raise SystemExit(f'{out} exists: give a new folder')
    if out == checkout or checkout in out.parents:
        raise SystemExit(f'{out} is inside the FC checkout {checkout}: build outside it')
    return checkout, out


def export(checkout, ref, out, patch, self_launch_ms):
    out.mkdir(parents=True)
    archive = subprocess.run(['git', '-C', str(checkout), 'archive', ref], check=True, capture_output=True).stdout
    subprocess.run(['tar', '-x', '-C', str(out)], input=archive, check=True)
    subprocess.run(['patch', '-s', '-p1', '-d', str(out), '-i', str(Path(patch).resolve())], check=True)
    (out / 'Core' / 'Inc' / 'fc_sim_launch_config.h').write_text(
        '/* FirmwareSimulator scripts/build-fc-sim-image.py: simulator-only image, never flash it. */\n'
        f'#define SIM_SELF_LAUNCH_MS {int(self_launch_ms)}U\n')
    commit = subprocess.run(['git', '-C', str(checkout), 'rev-parse', '--short', ref], check=True,
                            capture_output=True, text=True).stdout.strip()
    (out / MARKER).write_text(f'Simulator-only FC build of {commit} with {Path(patch).name} '
                              f'(SIM_SELF_LAUNCH_MS {self_launch_ms}). Never flash it.\n')
    return commit


def build(out, log):
    env = dict(os.environ, SEDS_FIRMWARE_SIM_TEST='1')
    with open(log, 'w') as handle:
        rc = subprocess.run([sys.executable, 'build.py', 'build', '--release', '--no-sign'], cwd=out, env=env,
                            stdout=handle, stderr=subprocess.STDOUT).returncode
    if rc:
        raise SystemExit(f'FC sim build failed (rc {rc}), see {log}')
    if not re.search(r'Simulator instrumentation:\s+ON', Path(log).read_text(errors='replace')):
        raise SystemExit(f'FC build did not configure SEDS_FIRMWARE_SIM_TEST=ON, see {log}')


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('checkout', type=Path)
    ap.add_argument('out', type=Path)
    ap.add_argument('--ref', default='HEAD')
    ap.add_argument('--patch', type=Path, default=DEFAULT_PATCH)
    ap.add_argument('--self-launch-ms', type=int, default=30000)
    args = ap.parse_args()
    checkout, out = check_out_dir(args.checkout, args.out)
    commit = export(checkout, args.ref, out, args.patch, args.self_launch_ms)
    build(out, out / 'sim-build.log')
    print(f'simulator-only FC {commit} built in {out}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
