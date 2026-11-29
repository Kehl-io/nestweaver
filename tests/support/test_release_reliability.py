"""Pure scratch-root admission tests. No daemon, binary or load run is started."""
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import release_reliability as reliability
from release_reliability import IsolatedDaemon


class ScratchRootMeasurement(unittest.TestCase):
    def recorder(self, probes, free):
        def usage(path):
            probes.append(str(path))
            return SimpleNamespace(free=free)
        return usage

    def test_minimum_free_and_admission_measure_selected_root(self):
        with tempfile.TemporaryDirectory(prefix="nw scratch ") as scratch:
            selected = str(Path(scratch).resolve())
            probes = []
            usage = self.recorder(probes, reliability.FREE_FLOOR + 5)

            def initialize(instance, _binary, timeout, scratch_root=None):
                instance.root = Path(scratch)
                instance.env = {}
                instance.scratch = Path(scratch_root)

            with patch.object(reliability.shutil, "disk_usage", usage), \
                    patch.object(IsolatedDaemon, "__init__", initialize):
                fixture = reliability.ReliabilityDaemon("unused", 20, scratch_root=scratch)
            self.assertEqual(fixture.minimum_free, reliability.FREE_FLOOR + 5)

            sentinel = RuntimeError("admitted")
            with patch.object(reliability.shutil, "disk_usage", usage), \
                    patch.object(reliability, "ReliabilityDaemon", side_effect=sentinel), \
                    patch.object(sys, "argv", ["r", "--binary", "x", "--scratch-root", scratch]):
                with self.assertRaises(RuntimeError) as caught:
                    reliability.main()
            self.assertIs(caught.exception, sentinel)
            self.assertTrue(probes)
            self.assertNotIn("/tmp", probes)
            self.assertEqual(set(probes), {selected})

    def test_low_capacity_selected_root_names_numbers_and_exits_nonzero(self):
        with tempfile.TemporaryDirectory() as scratch:
            probes = []
            usage = self.recorder(probes, 123)
            with patch.object(reliability.shutil, "disk_usage", usage), \
                    patch.object(reliability, "ReliabilityDaemon") as daemon, \
                    patch.object(sys, "argv", ["r", "--binary", "x", "--scratch-root", scratch]), \
                    patch("sys.stderr") as stderr:
                with self.assertRaises(SystemExit) as caught:
                    reliability.main()
            self.assertNotEqual(caught.exception.code, 0)
            daemon.assert_not_called()
            text = "".join(call.args[0] for call in stderr.write.call_args_list)
            for needle in (str(Path(scratch).resolve()), "123", str(reliability.FREE_FLOOR)):
                self.assertIn(needle, text)


if __name__ == "__main__":
    unittest.main()
