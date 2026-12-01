import sys
import unittest
from dataclasses import FrozenInstanceError
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from src.rebase_ledger import EventLedger, LedgerEvent, LedgerSnapshot


def _seqs(events: list[LedgerEvent]) -> list[int]:
    return [event.sequence for event in events]


class AppendTests(unittest.TestCase):
    def test_empty_ledger(self) -> None:
        ledger = EventLedger()
        self.assertEqual(len(ledger), 0)
        self.assertEqual(ledger.events(), [])
        self.assertEqual(ledger.last_sequence, 0)
        self.assertEqual(ledger.count_by_kind(), {})

    def test_sequences_start_at_one_and_increase(self) -> None:
        ledger = EventLedger()
        events = [ledger.append("k", {"i": i}) for i in range(5)]
        self.assertEqual(_seqs(events), [1, 2, 3, 4, 5])
        self.assertEqual(ledger.last_sequence, 5)
        self.assertEqual(len(ledger), 5)

    def test_returns_record_with_fields(self) -> None:
        event = EventLedger().append("created", {"id": 7})
        self.assertEqual(event.sequence, 1)
        self.assertEqual(event.kind, "created")
        self.assertEqual(event.payload, {"id": 7})

    def test_empty_payload_allowed(self) -> None:
        self.assertEqual(EventLedger().append("k", {}).payload, {})

    def test_preserves_insertion_order(self) -> None:
        ledger = EventLedger()
        for kind in ["b", "a", "c", "a"]:
            ledger.append(kind, {})
        self.assertEqual([e.kind for e in ledger.events()], ["b", "a", "c", "a"])
        self.assertEqual(_seqs(ledger.events()), [1, 2, 3, 4])

    def test_independent_ledgers(self) -> None:
        first, second = EventLedger(), EventLedger()
        first.append("k", {})
        self.assertEqual(second.append("k", {}).sequence, 1)


class InvalidAppendTests(unittest.TestCase):
    def setUp(self) -> None:
        self.ledger = EventLedger()

    def test_rejects_non_string_kind(self) -> None:
        for kind in [None, 1, b"kind", ["k"]]:
            with self.subTest(kind=kind):
                with self.assertRaisesRegex(TypeError, "kind must be str"):
                    self.ledger.append(kind, {})  # type: ignore[arg-type]

    def test_rejects_empty_or_blank_kind(self) -> None:
        for kind in ["", " ", "\t\n"]:
            with self.subTest(kind=kind):
                with self.assertRaisesRegex(ValueError, "kind must be a non-empty"):
                    self.ledger.append(kind, {})

    def test_rejects_non_dict_payload(self) -> None:
        for payload in [None, [], (), "x", 1, {("a", 1)}]:
            with self.subTest(payload=payload):
                with self.assertRaisesRegex(TypeError, "payload must be dict"):
                    self.ledger.append("k", payload)  # type: ignore[arg-type]

    def test_failed_append_does_not_consume_sequence(self) -> None:
        with self.assertRaises(ValueError):
            self.ledger.append("", {})
        with self.assertRaises(TypeError):
            self.ledger.append("k", None)  # type: ignore[arg-type]
        self.assertEqual(len(self.ledger), 0)
        self.assertEqual(self.ledger.append("k", {}).sequence, 1)


class ImmutabilityTests(unittest.TestCase):
    def test_event_fields_are_frozen(self) -> None:
        event = EventLedger().append("k", {})
        with self.assertRaises(FrozenInstanceError):
            event.sequence = 99  # type: ignore[misc]
        with self.assertRaises(FrozenInstanceError):
            event.kind = "other"  # type: ignore[misc]

    def test_mutating_input_payload_after_append(self) -> None:
        ledger = EventLedger()
        payload = {"items": [1, 2], "meta": {"a": 1}}
        ledger.append("k", payload)
        payload["items"].append(3)
        payload["meta"]["a"] = 2
        payload["new"] = True
        self.assertEqual(ledger.events()[0].payload, {"items": [1, 2], "meta": {"a": 1}})

    def test_mutating_returned_payload(self) -> None:
        ledger = EventLedger()
        event = ledger.append("k", {"items": [1], "meta": {"a": 1}})
        returned = event.payload
        returned["items"].append(2)
        returned["meta"]["a"] = 2
        returned.clear()
        self.assertEqual(event.payload, {"items": [1], "meta": {"a": 1}})
        for query in (ledger.events(), ledger.after(0), ledger.between(1, 1)):
            query[0].payload["items"].append(99)
        self.assertEqual(ledger.events()[0].payload, {"items": [1], "meta": {"a": 1}})

    def test_mutating_returned_lists_does_not_affect_ledger(self) -> None:
        ledger = EventLedger()
        ledger.append("a", {})
        ledger.events().clear()
        ledger.after(0).clear()
        ledger.between(0, 5).clear()
        ledger.count_by_kind()["a"] = 100
        self.assertEqual(len(ledger), 1)
        self.assertEqual(ledger.count_by_kind(), {"a": 1})


class AfterTests(unittest.TestCase):
    def setUp(self) -> None:
        self.ledger = EventLedger()
        for i in range(5):
            self.ledger.append("k", {"i": i})

    def test_after_zero_returns_all(self) -> None:
        self.assertEqual(_seqs(self.ledger.after(0)), [1, 2, 3, 4, 5])

    def test_after_is_strict(self) -> None:
        self.assertEqual(_seqs(self.ledger.after(2)), [3, 4, 5])

    def test_after_last_and_beyond_is_empty(self) -> None:
        self.assertEqual(self.ledger.after(5), [])
        self.assertEqual(self.ledger.after(1000), [])

    def test_after_on_empty_ledger(self) -> None:
        self.assertEqual(EventLedger().after(0), [])

    def test_after_rejects_invalid(self) -> None:
        for value in [None, 1.0, "1", True]:
            with self.subTest(value=value):
                with self.assertRaisesRegex(TypeError, "sequence must be int"):
                    self.ledger.after(value)  # type: ignore[arg-type]
        with self.assertRaisesRegex(ValueError, "sequence must be non-negative"):
            self.ledger.after(-1)


class BetweenTests(unittest.TestCase):
    def setUp(self) -> None:
        self.ledger = EventLedger()
        for i in range(5):
            self.ledger.append("k", {"i": i})

    def test_inclusive_range(self) -> None:
        self.assertEqual(_seqs(self.ledger.between(2, 4)), [2, 3, 4])

    def test_single_point_range(self) -> None:
        self.assertEqual(_seqs(self.ledger.between(3, 3)), [3])

    def test_full_and_overlapping_ranges(self) -> None:
        self.assertEqual(_seqs(self.ledger.between(1, 5)), [1, 2, 3, 4, 5])
        self.assertEqual(_seqs(self.ledger.between(0, 100)), [1, 2, 3, 4, 5])
        self.assertEqual(_seqs(self.ledger.between(4, 100)), [4, 5])

    def test_ranges_with_no_events(self) -> None:
        self.assertEqual(self.ledger.between(0, 0), [])
        self.assertEqual(self.ledger.between(6, 10), [])
        self.assertEqual(EventLedger().between(1, 5), [])

    def test_rejects_start_after_end(self) -> None:
        with self.assertRaisesRegex(ValueError, "start must not exceed end"):
            self.ledger.between(4, 3)

    def test_rejects_negative_bounds(self) -> None:
        with self.assertRaisesRegex(ValueError, "start must be non-negative"):
            self.ledger.between(-1, 3)
        with self.assertRaisesRegex(ValueError, "end must be non-negative"):
            self.ledger.between(0, -1)

    def test_rejects_non_int_bounds(self) -> None:
        for value in [None, 2.0, "2", False]:
            with self.subTest(value=value):
                with self.assertRaisesRegex(TypeError, "start must be int"):
                    self.ledger.between(value, 3)  # type: ignore[arg-type]
                with self.assertRaisesRegex(TypeError, "end must be int"):
                    self.ledger.between(1, value)  # type: ignore[arg-type]


class CountByKindTests(unittest.TestCase):
    def test_counts_in_first_seen_order(self) -> None:
        ledger = EventLedger()
        for kind in ["created", "updated", "created", "deleted", "updated", "created"]:
            ledger.append(kind, {})
        counts = ledger.count_by_kind()
        self.assertEqual(counts, {"created": 3, "updated": 2, "deleted": 1})
        self.assertEqual(list(counts), ["created", "updated", "deleted"])

    def test_kinds_are_case_sensitive(self) -> None:
        ledger = EventLedger()
        ledger.append("A", {})
        ledger.append("a", {})
        self.assertEqual(ledger.count_by_kind(), {"A": 1, "a": 1})

    def test_rejected_appends_not_counted(self) -> None:
        ledger = EventLedger()
        ledger.append("a", {})
        with self.assertRaises(TypeError):
            ledger.append("a", [])  # type: ignore[arg-type]
        self.assertEqual(ledger.count_by_kind(), {"a": 1})


def _ledger(kinds: list[str]) -> EventLedger:
    ledger = EventLedger()
    for i, kind in enumerate(kinds):
        ledger.append(kind, {"i": i})
    return ledger


class RetainedCountTests(unittest.TestCase):
    def test_empty(self) -> None:
        self.assertEqual(EventLedger().retained_count, 0)

    def test_tracks_appends_and_compaction(self) -> None:
        ledger = _ledger(["a", "b", "c"])
        self.assertEqual(ledger.retained_count, 3)
        ledger.compact_through(2)
        self.assertEqual(ledger.retained_count, 1)
        self.assertEqual(ledger.retained_count, len(ledger))
        ledger.append("d", {})
        self.assertEqual(ledger.retained_count, 2)

    def test_is_read_only(self) -> None:
        with self.assertRaises(AttributeError):
            EventLedger().retained_count = 5  # type: ignore[misc]


class SnapshotTests(unittest.TestCase):
    def test_empty_ledger_snapshot(self) -> None:
        snap = EventLedger().snapshot()
        self.assertIsInstance(snap, LedgerSnapshot)
        self.assertEqual(snap.latest_sequence, 0)
        self.assertEqual(snap.retained_count, 0)
        self.assertEqual(snap.counts, {})

    def test_snapshot_contents(self) -> None:
        snap = _ledger(["a", "b", "a"]).snapshot()
        self.assertEqual(snap.latest_sequence, 3)
        self.assertEqual(snap.retained_count, 3)
        self.assertEqual(snap.counts, {"a": 2, "b": 1})
        self.assertEqual(list(snap.counts), ["a", "b"])

    def test_snapshot_is_point_in_time(self) -> None:
        ledger = _ledger(["a"])
        snap = ledger.snapshot()
        ledger.append("b", {})
        ledger.compact_through(1)
        self.assertEqual(snap.latest_sequence, 1)
        self.assertEqual(snap.retained_count, 1)
        self.assertEqual(snap.counts, {"a": 1})

    def test_snapshot_after_compaction(self) -> None:
        ledger = _ledger(["a", "b", "a", "c"])
        ledger.compact_through(3)
        snap = ledger.snapshot()
        self.assertEqual(snap.latest_sequence, 4)
        self.assertEqual(snap.retained_count, 1)
        self.assertEqual(snap.counts, {"c": 1})

    def test_snapshot_after_full_compaction(self) -> None:
        ledger = _ledger(["a", "b"])
        ledger.compact_through(2)
        snap = ledger.snapshot()
        self.assertEqual((snap.latest_sequence, snap.retained_count, snap.counts), (2, 0, {}))

    def test_snapshot_is_frozen(self) -> None:
        snap = _ledger(["a"]).snapshot()
        with self.assertRaises(FrozenInstanceError):
            snap.latest_sequence = 9  # type: ignore[misc]
        with self.assertRaises(FrozenInstanceError):
            snap.retained_count = 9  # type: ignore[misc]

    def test_mutating_returned_counts_does_not_affect_snapshot_or_ledger(self) -> None:
        ledger = _ledger(["a", "a"])
        snap = ledger.snapshot()
        counts = snap.counts
        counts["a"] = 100
        counts["z"] = 1
        self.assertEqual(snap.counts, {"a": 2})
        self.assertEqual(ledger.count_by_kind(), {"a": 2})

    def test_equal_snapshots_compare_equal_and_hash(self) -> None:
        first = _ledger(["a", "b"]).snapshot()
        second = _ledger(["x", "y"]).snapshot()
        same = _ledger(["a", "b"]).snapshot()
        self.assertEqual(first, same)
        self.assertEqual(hash(first), hash(same))
        self.assertNotEqual(first, second)


class CompactionTests(unittest.TestCase):
    def test_compact_removes_through_inclusive(self) -> None:
        ledger = _ledger(["a"] * 5)
        self.assertEqual(ledger.compact_through(3), 3)
        self.assertEqual(_seqs(ledger.events()), [4, 5])

    def test_compact_zero_is_noop(self) -> None:
        ledger = _ledger(["a"] * 3)
        self.assertEqual(ledger.compact_through(0), 0)
        self.assertEqual(_seqs(ledger.events()), [1, 2, 3])

    def test_compact_first_and_last_boundaries(self) -> None:
        ledger = _ledger(["a"] * 3)
        self.assertEqual(ledger.compact_through(1), 1)
        self.assertEqual(_seqs(ledger.events()), [2, 3])
        self.assertEqual(ledger.compact_through(3), 2)
        self.assertEqual(ledger.events(), [])

    def test_compact_empty_ledger_through_zero(self) -> None:
        ledger = EventLedger()
        self.assertEqual(ledger.compact_through(0), 0)
        self.assertEqual(ledger.last_sequence, 0)
        self.assertEqual(ledger.append("a", {}).sequence, 1)

    def test_repeated_and_lower_compaction_is_noop(self) -> None:
        ledger = _ledger(["a"] * 4)
        ledger.compact_through(2)
        self.assertEqual(ledger.compact_through(2), 0)
        self.assertEqual(ledger.compact_through(1), 0)
        self.assertEqual(_seqs(ledger.events()), [3, 4])

    def test_sequence_numbers_never_reused(self) -> None:
        ledger = _ledger(["a"] * 3)
        ledger.compact_through(3)
        self.assertEqual(ledger.last_sequence, 3)
        self.assertEqual(ledger.append("b", {}).sequence, 4)
        self.assertEqual(ledger.append("b", {}).sequence, 5)
        self.assertEqual(_seqs(ledger.events()), [4, 5])

    def test_sequence_continuity_across_cycles(self) -> None:
        ledger = EventLedger()
        seen: list[int] = []
        for _ in range(3):
            seen.extend(ledger.append("k", {}).sequence for _ in range(2))
            ledger.compact_through(ledger.last_sequence - 1)
        self.assertEqual(seen, [1, 2, 3, 4, 5, 6])
        self.assertEqual(_seqs(ledger.events()), [6])

    def test_compaction_preserves_order_and_payloads(self) -> None:
        ledger = _ledger(["a", "b", "c", "d"])
        ledger.compact_through(2)
        events = ledger.events()
        self.assertEqual([e.kind for e in events], ["c", "d"])
        self.assertEqual([e.payload for e in events], [{"i": 2}, {"i": 3}])

    def test_count_by_kind_after_compaction(self) -> None:
        ledger = _ledger(["a", "b", "a", "c"])
        ledger.compact_through(2)
        self.assertEqual(ledger.count_by_kind(), {"a": 1, "c": 1})

    def test_previously_returned_events_unaffected(self) -> None:
        ledger = _ledger(["a", "b"])
        before = ledger.events()
        ledger.compact_through(2)
        self.assertEqual(_seqs(before), [1, 2])
        self.assertEqual(before[0].payload, {"i": 0})

    def test_rejects_sequence_beyond_last(self) -> None:
        ledger = _ledger(["a"] * 2)
        with self.assertRaisesRegex(ValueError, "must not exceed last_sequence 2"):
            ledger.compact_through(3)
        with self.assertRaisesRegex(ValueError, "must not exceed last_sequence 0"):
            EventLedger().compact_through(1)
        self.assertEqual(ledger.retained_count, 2)

    def test_rejects_negative(self) -> None:
        with self.assertRaisesRegex(ValueError, "sequence must be non-negative"):
            _ledger(["a"]).compact_through(-1)

    def test_rejects_non_int(self) -> None:
        ledger = _ledger(["a"])
        for value in [None, 1.0, "1", True, False]:
            with self.subTest(value=value):
                with self.assertRaisesRegex(TypeError, "sequence must be int"):
                    ledger.compact_through(value)  # type: ignore[arg-type]
        self.assertEqual(ledger.retained_count, 1)


class QueriesAfterCompactionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.ledger = _ledger(["a"] * 6)
        self.ledger.compact_through(3)

    def test_after_below_compaction_point(self) -> None:
        self.assertEqual(_seqs(self.ledger.after(0)), [4, 5, 6])
        self.assertEqual(_seqs(self.ledger.after(2)), [4, 5, 6])

    def test_after_at_and_above_compaction_point(self) -> None:
        self.assertEqual(_seqs(self.ledger.after(3)), [4, 5, 6])
        self.assertEqual(_seqs(self.ledger.after(4)), [5, 6])
        self.assertEqual(self.ledger.after(6), [])

    def test_between_entirely_compacted(self) -> None:
        self.assertEqual(self.ledger.between(1, 3), [])
        self.assertEqual(self.ledger.between(0, 0), [])

    def test_between_spanning_compaction_point(self) -> None:
        self.assertEqual(_seqs(self.ledger.between(2, 5)), [4, 5])
        self.assertEqual(_seqs(self.ledger.between(3, 4)), [4])
        self.assertEqual(_seqs(self.ledger.between(4, 4)), [4])

    def test_between_after_new_appends(self) -> None:
        self.ledger.append("b", {})
        self.assertEqual(_seqs(self.ledger.between(6, 7)), [6, 7])

    def test_query_validation_unchanged_after_compaction(self) -> None:
        with self.assertRaises(ValueError):
            self.ledger.after(-1)
        with self.assertRaises(ValueError):
            self.ledger.between(5, 4)

    def test_returned_payloads_still_isolated(self) -> None:
        self.ledger.after(3)[0].payload["i"] = 999
        self.ledger.between(4, 4)[0].payload.clear()
        self.assertEqual(self.ledger.events()[0].payload, {"i": 3})


if __name__ == "__main__":
    unittest.main()
