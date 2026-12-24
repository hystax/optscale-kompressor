"""The efficiency gate, driven without a deployment.

The runner is what decides whether the suite is green, and nothing proved it
could go red: a floor whose type the corpus no longer produced, and a corpus
that was not mounted at all, were both recorded as notes, and a suite with
notes exits 0. Run from the repository root:

    python3 -m unittest discover -s e2e/runner -t e2e -p 'test_*.py'
"""

import contextlib
import gzip
import io
import json
import os
import tempfile
import unittest
from unittest import mock

from . import checks, efficiency, refs


def corpus_of(*contents: str) -> str:
    handle = tempfile.NamedTemporaryFile(suffix=".jsonl.gz", delete=False)
    handle.close()
    with gzip.open(handle.name, "wt") as out:
        for content in contents:
            out.write(json.dumps({"content": content}) + "\n")
    return handle.name


class Floors(unittest.TestCase):
    def setUp(self):
        checks.failures.clear()
        checks.passed.clear()
        checks.notes.clear()
        self.corpus = corpus_of("log " * 100, "text " * 100)
        self.addCleanup(os.unlink, self.corpus)

    def run_gate(self, floors, corpus=None, kinds=("build", "text")):
        order = iter(kinds)
        seen: dict[str, str] = {}

        def detect(content):
            if content not in seen:
                seen[content] = next(order)
            return seen[content]

        with mock.patch.object(efficiency, "CORPUS", corpus or self.corpus), \
             mock.patch.object(efficiency, "detect", detect), \
             mock.patch.object(efficiency, "compress_raw", lambda content, mode: content[: len(content) // 2]), \
             contextlib.redirect_stdout(io.StringIO()):
            efficiency.efficiency(floors)

    def test_a_met_floor_passes(self):
        self.run_gate({"build@recoverable": 40.0, "ALL@lossless": 40.0, "size:<8k@aggressive": 40.0})
        self.assertEqual(checks.failures, [])
        self.assertEqual(len(checks.passed), 3)

    def test_a_missed_floor_fails(self):
        self.run_gate({"build@recoverable": 60.0})
        self.assertEqual(len(checks.failures), 1)

    def test_a_floor_for_a_type_nothing_was_detected_as_fails(self):
        # What a detector that stops recognising `html` looks like from here.
        self.run_gate({"html@recoverable": 10.0})
        self.assertEqual(len(checks.failures), 1)
        self.assertEqual(checks.notes, [])

    def test_a_floor_for_an_empty_size_band_fails(self):
        self.run_gate({"size:>=32k@recoverable": 10.0})
        self.assertEqual(len(checks.failures), 1)

    def test_a_floor_naming_no_mode_fails(self):
        self.run_gate({"build@recoverble": 10.0})
        self.assertEqual(len(checks.failures), 1)

    def test_a_missing_corpus_fails_rather_than_skipping(self):
        self.run_gate({"ALL@recoverable": 10.0}, corpus="/nonexistent/corpus.jsonl.gz")
        self.assertEqual(len(checks.failures), 1)

    def test_a_detect_endpoint_that_does_not_answer_stops_the_run(self):
        with mock.patch.object(refs, "post", lambda *a, **k: (500, {}, b"boom")):
            with self.assertRaises(SystemExit):
                refs.detect("anything")


if __name__ == "__main__":
    unittest.main()
