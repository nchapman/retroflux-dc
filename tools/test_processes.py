# SPDX-License-Identifier: GPL-2.0-or-later
"""Synthetic checks for running children that stop together."""
import subprocess
import sys
import threading
import time
import unittest

from processes import Processes

SLEEP = [sys.executable, '-c', 'import time; time.sleep(60)']


class ProcessesTests(unittest.TestCase):
    def test_output_and_status_are_returned(self):
        run = Processes().run([sys.executable, '-c', 'print("x"); raise SystemExit(3)'], '.', 30)
        self.assertEqual((run.returncode, run.stdout), (3, 'x\n'))

    def test_nothing_starts_after_a_stop(self):
        processes = Processes()
        processes.stop()
        with self.assertRaises(RuntimeError):
            processes.run(SLEEP, '.', 30)

    def test_a_stop_ends_a_child_and_what_it_started(self):
        # The grandchild holds the pipe, so `run` returns only if it dies too.
        command = [sys.executable, '-c',
                   f'import subprocess; subprocess.run({SLEEP!r})']
        processes, start = Processes(), time.monotonic()
        timer = threading.Timer(1, processes.stop)
        timer.start()
        processes.run(command, '.', 50)
        self.assertLess(time.monotonic() - start, 30)

    def test_a_child_that_takes_too_long_is_ended(self):
        with self.assertRaises(subprocess.TimeoutExpired):
            Processes().run(SLEEP, '.', 0.2)


if __name__ == '__main__':
    unittest.main()
