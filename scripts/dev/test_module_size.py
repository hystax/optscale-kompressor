"""The size ratchet's own checks: what it counts, and what it refuses."""

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("module_size", HERE / "module-size.py")
module_size = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(module_size)


class Counting(unittest.TestCase):
    def measure(self, source, test_file=False):
        return module_size.measure(source, test_file)

    def test_a_function_is_counted_from_its_signature_to_its_brace(self):
        sizes = self.measure("fn a() {\n    b();\n}\n\nfn c() {}\n")
        self.assertEqual(sizes["functions"], {"a": 3, "c": 1})

    def test_braces_in_literals_and_comments_are_not_structure(self):
        source = (
            "fn a<'x>(s: &'x str) -> char {\n"
            '    let _ = "}"; // }\n'
            '    let _ = r#"}"}"#; /* } /* } */ } */\n'
            "    '}'\n"
            "}\n"
            "fn b() {}\n"
        )
        self.assertEqual(self.measure(source)["functions"], {"a": 5, "b": 1})

    def test_test_items_are_counted_apart_wherever_they_stand(self):
        source = (
            "#[cfg(test)]\nuse x::y;\n"
            "fn a() {}\n"
            "#[cfg(test)]\n#[allow(dead_code)]\nmod tests {\n    fn long() {\n    }\n}\n"
            "fn b() {}\n"
        )
        sizes = self.measure(source)
        self.assertEqual(sizes["test"], 8)
        self.assertEqual(sizes["production"], 2)
        self.assertEqual(set(sizes["functions"]), {"a", "b"})

    def test_a_test_file_is_known_by_its_name_or_its_directory(self):
        for name in ("foo_tests.rs", "tests.rs", "query_bench.rs", "tests/api.rs"):
            self.assertTrue(module_size.is_test_file(Path("src") / name), name)
        for name in ("foo.rs", "latest.rs", "tests_of.rs"):
            self.assertFalse(module_size.is_test_file(Path("src") / name), name)

    def test_a_method_without_a_body_has_no_length(self):
        self.assertEqual(self.measure("trait T {\n    fn a(&self);\n}\n")["functions"], {})


class Refusing(unittest.TestCase):
    KEY = "function crates/a/src/b.rs::long"

    def problems(self, size, entry):
        over = {self.KEY: size} if size else {}
        return module_size.problems(over, {self.KEY: entry} if entry else {})

    def test_what_is_recorded_with_a_reason_and_unchanged_passes(self):
        self.assertEqual(self.problems(200, {"lines": 200, "reason": "a table"}), [])

    def test_what_is_long_and_not_recorded_is_refused(self):
        self.assertIn("over the limit of 150", self.problems(200, None)[0])

    def test_what_grew_is_refused(self):
        found = self.problems(201, {"lines": 200, "reason": "a table"})
        self.assertIn("grew past", found[0])

    def test_a_record_the_tree_has_outgrown_is_refused(self):
        entry = {"lines": 200, "reason": "a table"}
        self.assertIn("run --update", self.problems(199, entry)[0])
        self.assertIn("no longer over", self.problems(0, entry)[0])

    def test_an_exception_without_a_reason_is_refused(self):
        for entry in ({"lines": 200}, {"lines": 200, "reason": "TODO: say why"}):
            self.assertIn("without a reason", self.problems(200, entry)[0])


class Recording(unittest.TestCase):
    def test_update_keeps_reasons_and_check_accepts_the_result(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            source = repo / "crates/a/src/b.rs"
            source.parent.mkdir(parents=True)
            source.write_text("fn long() {\n" + "    x();\n" * 160 + "}\n")
            record = repo / "module-size.json"
            key = "function crates/a/src/b.rs::long"
            record.write_text(json.dumps({key: {"lines": 999, "reason": "a table"}}))
            with (
                mock.patch.object(module_size, "REPO", repo),
                mock.patch.object(module_size, "RECORD", record),
                mock.patch("builtins.print"),
            ):
                with mock.patch("sys.argv", ["module-size.py", "--check"]):
                    self.assertEqual(module_size.main(), 1)
                with mock.patch("sys.argv", ["module-size.py", "--update"]):
                    self.assertEqual(module_size.main(), 0)
                with mock.patch("sys.argv", ["module-size.py", "--check"]):
                    self.assertEqual(module_size.main(), 0)
            self.assertEqual(
                json.loads(record.read_text()),
                {key: {"lines": 162, "reason": "a table"}},
            )


if __name__ == "__main__":
    unittest.main()
