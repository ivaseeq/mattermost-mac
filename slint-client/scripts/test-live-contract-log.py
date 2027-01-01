import os
from pathlib import Path
import subprocess
import unittest


FILTER = Path(__file__).with_name("live-contract-log.awk")
PANIC = ("thread 'availability_and_custom_status_round_trip_independently_between_sessions' "
         "(42) panicked at crates/mm-client/tests/presence_live.rs:55:5:")
PASSED = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out"
FAILED = "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.15s"


def public_lines(*lines):
    return subprocess.run(
        ["awk", "-f", FILTER], input="\n".join(lines) + "\n", text=True,
        capture_output=True, check=True, env=os.environ | {"LC_ALL": "C"},
    ).stdout.splitlines()


class LiveContractLogTests(unittest.TestCase):
    def test_only_fixed_diagnostics_and_libtest_fields_are_public(self):
        test = "test contract::case ... FAILED"
        categories = [f"Presence first write outcome: {name}" for name in
                      ("ChangedBeforeWrite", "Invalidated", "Readback", "RequestError")]
        self.assertEqual(public_lines(test, PASSED, FAILED, PANIC, *categories),
                         [test, PASSED, FAILED, "Presence contract panic at presence_live.rs:55:5", *categories])

    def test_rejects_private_text_after_valid_prefixes_or_summaries(self):
        payload = " synthetic-private-session-value"
        self.assertEqual(public_lines(
            "test result: ok." + payload,
            "test result: FAILED." + payload,
            PASSED + payload,
            FAILED + payload,
            PASSED + "; finished in" + payload,
            FAILED.replace("1 failed", "1" + payload + " failed"),
            PANIC + payload,
            "Presence first write outcome: Readback" + payload,
            "test contract::case ... FAILED" + payload,
        ), [])


if __name__ == "__main__":
    unittest.main()
