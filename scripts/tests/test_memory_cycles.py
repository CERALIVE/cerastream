"""Fail-closed receipt parsing, following the repo's stdlib unittest runner."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_memory_cycles import InvalidReceipt, validate


class MemoryReceiptTests(unittest.TestCase):
    @staticmethod
    def receipt(retained: bool) -> str:
        lines = []
        for cycle in range(1, 4):
            survivors = cycle if retained else 0
            lines.append(f"MEMORY-SAMPLE cycle={cycle} rss_kib=100 elapsed_us=200")
            lines.append(f"OWNERSHIP cycle={cycle} kind=pool created={cycle * 4} freed={cycle * 4 - survivors} survivors={survivors}")
            if retained:
                lines.append(f"OWNERSHIP-FAIL cycle={cycle} kind=pool reason=Retained({cycle})")
        lines.append("cycle-scoped ownership criterion failed" if retained else "OWNERSHIP-PASS cycles=3 allocator_exercised=false")
        return "\n".join(lines)

    def test_complete_positive_and_negative_receipts(self) -> None:
        for retained, status in [(False, 0), (True, 101)]:
            self.assertEqual(len(validate(self.receipt(retained), status, 3, retained)), 3)

    def test_retained_reference_success_is_rejected(self) -> None:
        with self.assertRaises(InvalidReceipt):
            validate(self.receipt(True), 0, 3, True)

    def test_duplicate_cycle_is_rejected(self) -> None:
        with self.assertRaises(InvalidReceipt):
            validate(self.receipt(False).replace("cycle=2", "cycle=1"), 0, 3, False)

    def test_unchanged_counters_are_rejected(self) -> None:
        with self.assertRaises(InvalidReceipt):
            validate(self.receipt(False).replace("created=8 freed=8", "created=4 freed=4"), 0, 3, False)

    def test_empty_success_is_rejected(self) -> None:
        # Given an empty successful process; when checked; then absence is not proof.
        with self.assertRaises(InvalidReceipt):
            validate("", 0, 20, False)

    def test_unrelated_failure_is_not_a_retention_control(self) -> None:
        # Given a build failure; when checked; then it cannot prove the gate works.
        with self.assertRaises(InvalidReceipt):
            validate("compile failed", 101, 3, True)

    def test_sample_loss_cannot_be_hidden_by_a_pass_marker(self) -> None:
        # Given a truncated run; when checked; then the declared count is insufficient.
        with self.assertRaises(InvalidReceipt):
            validate("OWNERSHIP-PASS cycles=20 allocator_exercised=false", 0, 20, False)


if __name__ == "__main__":
    unittest.main()
