# SPDX-License-Identifier: GPL-2.0-or-later
"""Synthetic checks for the drift report."""
import contextlib
import io
import json
import sys
import time
import unittest

import drift
from processes import Processes


def score(**changes):
    return dict(frames=1000, mean_off=0, worst_off=0, exact=1000, unlike=5, slip=0, end_slip=0,
                first_unlike=1, first_off=None, reached=True, forced=0, retried=0) | changes


BAD = score(mean_off=500)


def scores(**changes):
    return {run: score() for run in drift.RUNS} | dict(mute=BAD) | changes


class PassTests(unittest.TestCase):
    def test_one_percent_of_pictures_and_a_few_frames_of_slip_pass(self):
        self.assertTrue(drift.passes(score(mean_off=10, worst_off=10, slip=7)))

    def test_anything_more_fails(self):
        for change in (dict(mean_off=11), dict(worst_off=11), dict(slip=8), dict(reached=False),
                       dict(forced=1), dict(retried=1)):
            self.assertFalse(drift.passes(score(**change)), change)


class GroupTests(unittest.TestCase):
    def test_a_recompiler_that_passes_is_clean_whatever_the_nudges_do(self):
        self.assertEqual(drift.group(scores(**{'render-95': BAD})), 'clean')

    def test_only_the_recompiler_drifting_is_suspect(self):
        self.assertEqual(drift.group(scores(recompiler=BAD)), 'suspect')

    def test_a_drifting_nudge_makes_a_route_fragile(self):
        self.assertEqual(drift.group(scores(recompiler=BAD, **{'sh4-cost-99': BAD})), 'fragile')

    def test_a_nudge_without_effect_is_not_evidence(self):
        still = {name: score(unlike=0) for name in drift.NUDGES}
        self.assertEqual(drift.group(scores(recompiler=BAD, **still)), 'no evidence')

    def test_a_route_that_passes_without_presses_proves_nothing(self):
        self.assertEqual(drift.group(scores(mute=score())), 'no evidence')


class QuickTests(unittest.TestCase):
    def test_only_the_recompiler_plays_again(self):
        command = ['--disc', 'd', '--run', 'recompiler:a=b', '--run', 'render-95:a=c']
        self.assertEqual(drift.only_recompiler(command),
                         ['--disc', 'd', '--controls', 'skip', '--run', 'recompiler:a=b'])


class JudgeTests(unittest.TestCase):
    def test_only_new_drifts_fail_and_clean_known_ones_are_reported(self):
        groups = dict(a='clean', b='suspect', c='fragile', d='clean')
        known = [dict(route='c'), dict(route='d'), dict(route='not-run')]
        self.assertEqual(drift.judge(groups, known), (['b'], ['d']))

    def test_every_known_route_has_a_reason_and_is_listed_once(self):
        listed = json.loads(drift.KNOWN.read_text())
        names = [k['route'] for k in listed['known']]
        self.assertEqual(names, sorted(set(names)))
        for known in listed['known']:
            self.assertIn(known['route'].split('/')[0], listed['routes'])
            self.assertTrue(known['why'])


class PlayTests(unittest.TestCase):
    def play(self, code, rows):
        """With a player that prints `rows`."""
        output = ''.join(json.dumps(dict(run=run, score=score())) + '\n' for run in rows)
        program = f'import sys; sys.stdout.write({output!r}); sys.exit({code})'
        return drift.play(sys.executable, 'a/b', ['-c', program], None, Processes())

    def test_every_run_is_returned(self):
        self.assertEqual(list(self.play(0, drift.RUNS)), drift.RUNS)

    def test_a_failed_or_incomplete_player_is_refused(self):
        for code, rows in ((1, drift.RUNS), (0, drift.RUNS[:-1]), (0, [])):
            with self.assertRaises(RuntimeError):
                self.play(code, rows)

    def test_a_blocked_route_stops_the_others(self):
        found = {'a/bad': ['-c', 'import time; time.sleep(0.5); raise SystemExit(1)'],
                 'a/slow': ['-c', 'import time; time.sleep(60)']}
        start = time.monotonic()
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaisesRegex(RuntimeError, 'a/bad'):
            drift.play_all(sys.executable, found, None, 2)
        self.assertLess(time.monotonic() - start, 30)


class TakeoverTests(unittest.TestCase):
    def test_every_run_takes_over_after_every_frame(self):
        command = ['--disc', 'd', '--run', 'recompiler:cpu=r', '--run', 'sh4-cost-99:cpu=i,cost=99']
        self.assertEqual(drift.take_over(command, [7, 9]), [
            '--disc', 'd', '--run', 'recompiler@7:cpu=r', '--run', 'recompiler@9:cpu=r',
            '--run', 'sh4-cost-99@7:cpu=i,cost=99', '--run', 'sh4-cost-99@9:cpu=i,cost=99'])

    def test_frames_are_positive_and_listed_once(self):
        self.assertEqual(drift.frame_list('700,1100'), [700, 1100])
        for text in ('', '0', '-3', 'x', '5,5'):
            with self.assertRaises(ValueError):
                drift.frame_list(text)


if __name__ == '__main__':
    unittest.main()
