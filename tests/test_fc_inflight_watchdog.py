"""Checks of scripts/test-fc-inflight-watchdog.py on synthetic probe samples."""
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('inflight', ROOT / 'scripts/test-fc-inflight-watchdog.py')
inflight = importlib.util.module_from_spec(spec)
spec.loader.exec_module(inflight)

RESET = 5  # first sample after the reset


def healthy():
    """Ten samples: Ascent/Coast before the reset, resume, Apogee, Descent."""
    states = [4, 4, 5, 5, 5, 5, 5, 6, 7, 7]
    n = len(states)
    series = {name: [0] * n for name, _ in inflight.PROBES}
    series.update({name: [0] * n for name in inflight.RETAINED})
    series['fc_state'] = list(states)
    series['fc_config_flags'] = [inflight.LAUNCH_REQUESTED] * n
    series['fc_watchdog_checkpoints'] = [10, 20, 30, 40, 50, 3, 6, 9, 12, 15]
    for i in range(n):
        series['retained_flight0_seal'][i] = series['retained_flight1_seal'][i] = inflight.RECORD_SEAL
        series['retained_flight0_sequence'][i] = 100 + 2 * i
        series['retained_flight1_sequence'][i] = 101 + 2 * i
        series['retained_action0_seal'][i] = inflight.ACTION_SEAL
        series['retained_action0_sequence'][i] = 1
    series['fc_reset_flags'] = [0] * RESET + [inflight.IWDGRSTF] * (n - RESET)
    series['fc_watchdog_resumed'] = [0] * RESET + [1] * (n - RESET)
    for i in (8, 9):  # the drogue at Descent
        series['fc_deployment_pulses'][i] = 1
        series['fc_config_flags'][i] |= inflight.PARACHUTE_DEPLOYED
        series['retained_action1_seal'][i] = inflight.ACTION_SEAL
        series['retained_action1_sequence'][i] = 2
        series['retained_action1_actions'][i] = 1
    return series


class InflightWatchdogChecks(unittest.TestCase):
    def failures(self, series):
        return inflight.check(series, RESET)[0]

    def test_a_resumed_flight_with_one_drogue_passes(self):
        failures, summary = inflight.check(healthy(), RESET)
        self.assertEqual(failures, [])
        self.assertEqual(summary['states'][RESET - 1], 'Coast')
        self.assertEqual((summary['sealed_sequence_before'], summary['sealed_sequence_after']), (109, 111))

    def test_zeroed_retained_ram_fails(self):
        series = healthy()
        for name in inflight.RETAINED:
            series[name][RESET] = 0
        self.assertIn('retained RAM kept the sealed flight checkpoint across the reset', self.failures(series))

    def test_a_cold_restart_into_startup_fails(self):
        series = healthy()
        series['fc_state'][RESET] = 0
        series['fc_watchdog_resumed'] = [0] * len(series['fc_state'])
        series['fc_watchdog_resume_rejected'][-1] = 1
        failures = self.failures(series)
        self.assertIn('no re-arm or re-launch: no Startup/Postinit/Armed/Launch after the reset', failures)
        self.assertIn('FC resumed the flight (resumed 1, rejected 0)', failures)

    def test_a_second_drogue_or_a_missing_one_fails(self):
        twice = healthy()
        twice['fc_deployment_pulses'][-1] = 2
        missing = healthy()
        missing['fc_deployment_pulses'][-2:] = [0, 0]
        missing['retained_action1_seal'][-2:] = [0, 0]
        for series in (twice, missing):
            self.assertIn('drogue fired exactly once (one pulse after the reset, journal drogue only, '
                          'Parachute_Deployed)', self.failures(series))

    def test_a_reset_after_apogee_or_without_cause_fails(self):
        late = healthy()
        late['fc_state'][RESET - 1] = 6
        self.assertIn('FC was in Ascent or Coast at the reset, never past it', self.failures(late))
        cold = healthy()
        cold['fc_reset_flags'] = [0] * len(cold['fc_state'])
        self.assertIn('FC read an IWDG reset cause', self.failures(cold))

    def test_sequence_comparison_survives_wrap(self):
        series = healthy()
        for i in range(len(series['fc_state'])):
            series['retained_flight0_sequence'][i] = (0xFFFFFFF0 + 2 * i) & 0xFFFFFFFF
            series['retained_flight1_sequence'][i] = (0xFFFFFFF1 + 2 * i) & 0xFFFFFFFF
        self.assertEqual(self.failures(series), [])


class FlightTreeLayout(unittest.TestCase):
    def tree(self, root, subdir):
        Path(root, 'sim').mkdir()
        Path(root, 'sim', 'board.json').write_text(json.dumps({'artifacts': {
            'elf': 'build/Release/FlightComputer26.elf', 'factory': 'build/Release/FlightComputer26.factory.bin'}}))
        Path(root, 'build', subdir).mkdir(parents=True)

    def test_a_sim_test_folder_build_is_used(self):
        with tempfile.TemporaryDirectory() as root:
            self.tree(root, 'Release-SimTest')
            artifacts = inflight.artifact_layout(Path(root))['artifacts']
            self.assertEqual(artifacts['elf'], 'build/Release-SimTest/FlightComputer26.elf')
            self.assertEqual(artifacts['factory'], 'build/Release-SimTest/FlightComputer26.factory.bin')

    def test_an_older_tree_keeps_build_release(self):
        with tempfile.TemporaryDirectory() as root:
            self.tree(root, 'Release')
            self.assertEqual(inflight.artifact_layout(Path(root))['artifacts']['elf'],
                             'build/Release/FlightComputer26.elf')


if __name__ == '__main__':
    unittest.main()
