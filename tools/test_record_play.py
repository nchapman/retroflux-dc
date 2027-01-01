# SPDX-License-Identifier: GPL-2.0-or-later
"""Synthetic checks for the play profile recorder."""
import json
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import record_play


class JobTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.lock = Path(folder.name) / 'lock.json'
        self.lock.write_text(json.dumps({'plan': {'cases': [{'id': 'a'}, {'id': 'b'}]}}))

    def test_every_case_plays_in_both_modes(self):
        found = [(case, mode) for _, case, mode in record_play.jobs([self.lock])]
        self.assertEqual(sorted(found), [('a', 'interpreter'), ('a', 'recompiler'),
                                         ('b', 'interpreter'), ('b', 'recompiler')])

    def test_cases_can_be_chosen(self):
        self.assertEqual({case for _, case, _ in record_play.jobs([self.lock], ['b'])}, {'b'})

    def test_an_unknown_case_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, 'no such case: c'):
            record_play.jobs([self.lock], ['a', 'c'])

    def test_no_suites_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, 'no cases'):
            record_play.jobs([])


class LockTests(unittest.TestCase):
    def test_a_project_without_suites_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, 'no acceptance suites'):
            record_play.locks({'project': {'name': 'retroflux-dc'}})


class ReplayTests(unittest.TestCase):
    def test_a_core_that_fails_stops_the_recording(self):
        with patch.object(record_play, 'run', return_value=(1, 'the core crashed')):
            with self.assertRaisesRegex(RuntimeError, 'a on the recompiler: the core crashed'):
                record_play.replay_all([(Path('lock'), 'a', 'recompiler')], Path('core'), 1)

    def test_the_reason_for_a_failure_is_kept_from_either_stream(self):
        for stream in ('stdout', 'stderr'):
            code = f"import sys; print('timed out', file=sys.{stream}); sys.exit(1)"
            with self.subTest(stream):
                self.assertEqual(record_play.run([sys.executable, '-c', code]), (1, 'timed out'))

    def test_only_the_end_of_a_flood_is_kept(self):
        code = "import sys\nfor _ in range(50000): print('warning', flush=True)\nsys.exit('the core crashed')"
        status, output = record_play.run([sys.executable, '-c', code])
        self.assertEqual(status, 1)
        self.assertTrue(output.endswith('the core crashed'))
        self.assertLess(len(output), 2001)

    def test_a_replay_that_hangs_is_stopped_with_what_it_started(self):
        # As Lab does, wait for a child that holds the same output open.
        code = ("import subprocess, sys; "
                "subprocess.run([sys.executable, '-c', 'import time; time.sleep(8)'])")
        started = time.monotonic()
        with patch.object(record_play, 'TIMEOUT', 1):
            status, _ = record_play.run([sys.executable, '-c', code])
        self.assertNotEqual(status, 0)
        self.assertLess(time.monotonic() - started, 6)


if __name__ == '__main__':
    unittest.main()
