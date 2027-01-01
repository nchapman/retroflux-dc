# SPDX-License-Identifier: GPL-2.0-or-later
"""Synthetic checks for the fast timing gate."""
import json
import sys
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import fast_timing

LIMITS = dict(tolerance=0.001, known=[dict(case='a', first=601, limit=0.1, why='')])


def window(case, first, excess):
    return dict(case=case, first=first, excess=excess, frame=first)


class JudgeTests(unittest.TestCase):
    def test_a_window_may_stray_by_the_tolerance_only(self):
        failures, _ = fast_timing.judge([window('a', 1, 0.001), window('b', 601, 0.002)], LIMITS)
        self.assertEqual(len(failures), 1)
        self.assertTrue(failures[0].startswith('b 601'))

    def test_a_known_window_has_a_limit_too(self):
        self.assertEqual(fast_timing.judge([window('a', 601, 0.1)], LIMITS), ([], []))
        self.assertEqual(len(fast_timing.judge([window('a', 601, 0.11)], LIMITS)[0]), 1)

    def test_a_known_window_that_is_inside_again_is_reported(self):
        self.assertEqual(fast_timing.judge([window('a', 601, 0)], LIMITS), ([], ['a 601']))

    def test_an_excess_that_is_not_a_number_fails(self):
        self.assertEqual(len(fast_timing.judge([window('a', 1, float('nan'))], LIMITS)[0]), 1)

    def test_every_known_window_has_a_reason_and_a_limit_over_the_tolerance(self):
        limits = json.loads(fast_timing.LIMITS.read_text())
        keys = [(k['case'], k['first']) for k in limits['known']]
        self.assertEqual(len(keys), len(set(keys)))
        for known in limits['known']:
            self.assertTrue(known['why'])
            self.assertGreater(known['limit'], limits['tolerance'])


class ReplayTests(unittest.TestCase):
    def replay(self, code, output):
        run = SimpleNamespace(returncode=code, stdout=output, stderr='')
        args = SimpleNamespace(exact='exact', candidate='candidate')
        processes = SimpleNamespace(run=lambda *_: run)
        return fast_timing.replay('shared-dc', 'a', args, processes)

    def test_a_window_outside_the_controls_is_still_a_result(self):
        windows = [window('a', 1, 0.5)]
        self.assertEqual(self.replay(1, json.dumps(dict(windows=windows))), windows)

    def test_a_blocked_or_empty_run_is_refused(self):
        for code, output in ((2, ''), (0, '{"windows": []}')):
            with self.assertRaises(RuntimeError):
                self.replay(code, output)

    def test_a_window_without_a_result_is_refused(self):
        with self.assertRaises(KeyError):
            self.replay(0, '{"windows": [{"case": "a"}]}')

    def test_a_blocked_case_stops_the_others(self):
        def replay(_suite, case, _args, processes):
            if case == 'bad':
                time.sleep(0.5)
                raise RuntimeError('bad is blocked')
            processes.run([sys.executable, '-c', 'import time; time.sleep(60)'], '.', 60)

        start = time.monotonic()
        with patch('fast_timing.replay', replay), self.assertRaisesRegex(RuntimeError, 'bad'):
            fast_timing.replay_all([('s', 'slow'), ('s', 'bad')], SimpleNamespace(jobs=2))
        self.assertLess(time.monotonic() - start, 30)


if __name__ == '__main__':
    unittest.main()
