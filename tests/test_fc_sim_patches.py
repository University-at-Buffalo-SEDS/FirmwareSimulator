"""The FC sim-only launch hooks refuse a real FC build.

scripts/fixtures/fc-sim-*.patch launch the FC by itself after every power-on.
Each must stop the compiler unless the build is the simulator's
(SEDS_FIRMWARE_SIM_TEST=1, FC CMakeLists option, OFF by default) and the
throwaway-copy helper wrote SIM_SELF_LAUNCH_MS; the hook itself compiles only
under SEDS_FIRMWARE_SIM_TEST.
"""
import importlib.util
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PATCHES = sorted((ROOT / 'scripts' / 'fixtures').glob('fc-sim-*.patch'))
spec = importlib.util.spec_from_file_location('build_fc_sim', ROOT / 'scripts/build-fc-sim-image.py')
build_fc_sim = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build_fc_sim)
CC = shutil.which('cc') or shutil.which('gcc')


def hunks(patch):
    """The added lines of each hunk, as text."""
    out = []
    for line in patch.read_text().splitlines():
        if line.startswith('@@'):
            out.append([])
        elif out and line.startswith('+'):
            out[-1].append(line[1:])
    return ['\n'.join(h) + '\n' for h in out]


@unittest.skipIf(CC is None, 'no host C compiler')
class SimPatchGuards(unittest.TestCase):
    def preprocess(self, source, defines=(), header=None):
        """(ok, compiler output) for the patch's guard lines."""
        with tempfile.TemporaryDirectory() as include:
            if header is not None:
                Path(include, 'fc_sim_launch_config.h').write_text(header)
            run = subprocess.run([CC, '-E', '-x', 'c', '-I', include, *defines, '-'], input=source, text=True,
                                 capture_output=True)
            return run.returncode == 0, run.stderr

    def test_every_patch_is_found(self):
        self.assertEqual([p.name for p in PATCHES], ['fc-sim-inflight-launch.patch', 'fc-sim-self-launch.patch'])

    def test_a_real_fc_build_stops_at_the_guard(self):
        for patch in PATCHES:
            guard = hunks(patch)[0]
            with self.subTest(patch=patch.name):
                for defines in ((), ('-DSEDS_FIRMWARE_SIM_TEST=0',)):
                    ok, err = self.preprocess(guard, defines, header='#define SIM_SELF_LAUNCH_MS 30000U\n')
                    self.assertFalse(ok, defines)
                    self.assertIn('is simulator-only', err)

    def test_the_sim_build_needs_the_helpers_launch_time(self):
        sim = ('-DSEDS_FIRMWARE_SIM_TEST=1',)
        for patch in PATCHES:
            guard = hunks(patch)[0]
            with self.subTest(patch=patch.name):
                self.assertFalse(self.preprocess(guard, sim)[0], 'no fc_sim_launch_config.h')
                ok, err = self.preprocess(guard, sim, header='/* empty */\n')
                self.assertFalse(ok)
                self.assertIn('needs SIM_SELF_LAUNCH_MS', err)
                self.assertTrue(self.preprocess(guard, sim, header='#define SIM_SELF_LAUNCH_MS 30000U\n')[0])

    def test_no_default_launch_time_and_the_hook_is_sim_only(self):
        for patch in PATCHES:
            text = patch.read_text()
            with self.subTest(patch=patch.name):
                self.assertNotRegex(text, r'\+\s*#\s*define\s+SIM_SELF_LAUNCH_MS')
                hook = hunks(patch)[1]
                self.assertTrue(hook.startswith('#if SEDS_FIRMWARE_SIM_TEST\n'), hook[:80])
                self.assertTrue(hook.rstrip().endswith('#endif'), hook[-80:])
                self.assertEqual(len(re.findall(r'^#if', hook, re.M)), len(re.findall(r'^#endif', hook, re.M)))


class ThrowawayCopy(unittest.TestCase):
    def test_the_helper_never_builds_inside_the_checkout(self):
        with tempfile.TemporaryDirectory() as root:
            checkout = Path(root, 'FlightComputer26')
            checkout.mkdir()
            for out in (checkout, checkout / 'build-sim'):
                with self.assertRaises(SystemExit):
                    build_fc_sim.check_out_dir(checkout, out)
            existing = Path(root, 'old')
            existing.mkdir()
            with self.assertRaises(SystemExit):
                build_fc_sim.check_out_dir(checkout, existing)
            self.assertEqual(build_fc_sim.check_out_dir(checkout, Path(root, 'sim'))[1], Path(root, 'sim').resolve())



class SimSigning(unittest.TestCase):
    """The sim image is signed with the FC's throwaway simulator test key,
    never built --no-sign (a no-sign bootloader runs any image) or with the
    team key."""
    SIM_LOG = ('LaunchCore signing: simulator build: throwaway test key in the build tree (never for a vehicle)\n'
               'Simulator instrumentation: ON\n')

    def test_the_build_never_asks_for_no_sign(self):
        self.assertNotIn('--no-sign', build_fc_sim.BUILD_COMMAND)
        self.assertEqual(build_fc_sim.BUILD_COMMAND, ['build.py', 'build', '--release'])

    def test_an_fc_with_the_sim_test_folder_rule_builds_there(self):
        # FC build.py builds SEDS_FIRMWARE_SIM_TEST images only into
        # build/*-SimTest and refuses them in build/Release.
        with tempfile.TemporaryDirectory() as out:
            Path(out, 'build.py').write_text('SIM_TEST_SUFFIX         = "-SimTest"\n')
            command = build_fc_sim.build_command(out)
            self.assertEqual(command, ['build.py', 'build', '--release', '--build-subdir', 'Release-SimTest'])
            self.assertEqual(build_fc_sim.SIM_BUILD_SUBDIR, 'Release-SimTest')
            Path(out, 'build.py').write_text('# older FC tree\n')
            self.assertEqual(build_fc_sim.build_command(out), ['build.py', 'build', '--release'])

    def test_the_log_must_show_the_simulator_key(self):
        build_fc_sim.check_build_log(self.SIM_LOG)
        for bad in (
            'LaunchCore signing: no-sign bench build: the bootloader checks no signatures\n'
            'Simulator instrumentation: ON\n',
            'LaunchCore signing: flight build: signed with the team key file\nSimulator instrumentation: ON\n',
            'Simulator instrumentation: ON\n',
            self.SIM_LOG.replace(': ON', ': OFF'),
            self.SIM_LOG + 'LaunchCore signing: flight build: signed with the team key file\n',
        ):
            with self.subTest(log=bad), self.assertRaises(SystemExit):
                build_fc_sim.check_build_log(bad)

    def test_an_fc_tree_without_the_test_key_is_refused(self):
        with tempfile.TemporaryDirectory() as root:
            cmake = Path(root, 'cmake')
            with self.assertRaises(SystemExit):
                build_fc_sim.check_test_key_support(root)
            cmake.mkdir()
            Path(cmake, 'launchcore_signing.py').write_text('def plan(): return "team"\n')
            Path(cmake, 'launchcore_stm32.cmake').write_text('option(LAUNCHCORE_SIGNING "" ON)\n')
            with self.assertRaises(SystemExit):
                build_fc_sim.check_test_key_support(root)
            Path(cmake, 'launchcore_signing.py').write_text(
                'if env.get("SEDS_FIRMWARE_SIM_TEST") == "1": mode = "test"  # LAUNCHCORE_SIGNING_TEST_KEY\n')
            with self.assertRaises(SystemExit):
                build_fc_sim.check_test_key_support(root)
            Path(cmake, 'launchcore_stm32.cmake').write_text('option(LAUNCHCORE_SIGNING_TEST_KEY "" OFF)\n')
            build_fc_sim.check_test_key_support(root)


if __name__ == '__main__':
    unittest.main()
