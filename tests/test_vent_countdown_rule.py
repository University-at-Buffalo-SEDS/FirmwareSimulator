"""scripts/test-full-network.py vent_countdown expects the Valve Board's
post-Launch vent rule (ValveBoard26 post_launch_vent_rule.h): with no Landed,
4 minutes after Launch and at least 150 s after the countdown start, never
within Launch + 60 s; no longer "150 s after the cut"."""
import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('full_network', ROOT / 'scripts/test-full-network.py')
net = importlib.util.module_from_spec(spec)
spec.loader.exec_module(net)


class VentDue(unittest.TestCase):
    def test_four_minutes_after_launch_when_that_is_later(self):
        # Launch 25 s before the cut: Launch + 240 s, not cut + 150 s.
        self.assertEqual(net.vent_due_s(95, 120), 335)

    def test_the_150_s_floor_after_the_cut(self):
        # A cut long after Launch: the operator-loss floor decides.
        self.assertEqual(net.vent_due_s(0, 200), 350)
        self.assertEqual(net.vent_due_s(0, 90), 240)

    def test_never_150_s_after_a_cut_soon_after_launch(self):
        self.assertNotEqual(net.vent_due_s(95, 120), 120 + 150)

    def test_the_scenario_uses_the_rule(self):
        text = (ROOT / 'scripts/test-full-network.py').read_text()
        body = text[text.index('def sc_vent_countdown('):text.index("SCENARIOS['vent_countdown']")]
        self.assertIn('vent_due_s(', body)
        self.assertNotIn('c0 + 147', body)
        self.assertNotIn('150 + 10', body)


if __name__ == '__main__':
    unittest.main()
