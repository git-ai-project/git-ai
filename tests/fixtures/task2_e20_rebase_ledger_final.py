"""Dependency-free, in-memory event ledger for lifecycle testing.

Events are immutable records with monotonically increasing sequence numbers
starting at 1. Compaction discards old events but never resets or reuses
sequence numbers. Payloads are deep-copied on the way in and on the way out, so
callers can never mutate stored state through arguments or returned values.
"""

from copy import deepcopy
from dataclasses import dataclass, field
from typing import Any, Dict, List, Tuple


def _validate_sequence(value: object, name: str) -> int:
    """Validate that value is a non-negative int (bool is rejected)."""
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"{name} must be int, got {type(value).__name__}")
    if value < 0:
        raise ValueError(f"{name} must be non-negative, got {value}")
    return value


@dataclass(frozen=True)
class LedgerEvent:
    """An immutable ledger entry.

    ``payload`` returns a fresh deep copy on every access, so mutating the
    returned dictionary never affects the stored event.
    """

    sequence: int
    kind: str
    _payload: Dict[str, Any] = field(repr=False, compare=True)

    @property
    def payload(self) -> Dict[str, Any]:
        """Return a deep copy of the event payload."""
        return deepcopy(self._payload)


@dataclass(frozen=True)
class LedgerSnapshot:
    """An immutable point-in-time summary of a ledger.

    ``latest_sequence`` is the highest sequence ever assigned (0 if none),
    including events since compacted. ``counts`` reflects retained events only
    and returns a fresh dict on every access.
    """

    latest_sequence: int
    retained_count: int
    _counts: Tuple[Tuple[str, int], ...] = field(repr=False)

    @property
    def counts(self) -> Dict[str, int]:
        """Return a copy of per-kind counts of retained events."""
        return dict(self._counts)


class EventLedger:
    """Append-only, insertion-ordered event store."""

    def __init__(self) -> None:
        self._events: List[LedgerEvent] = []
        self._next_sequence: int = 1

    def __len__(self) -> int:
        return len(self._events)

    @property
    def retained_count(self) -> int:
        """Number of events currently retained (not compacted)."""
        return len(self._events)

    @property
    def last_sequence(self) -> int:
        """Sequence number of the most recent event, or 0 if empty."""
        return self._next_sequence - 1

    def append(self, kind: str, payload: Dict[str, Any]) -> LedgerEvent:
        """Append an event and return its immutable record.

        Raises TypeError if kind is not a str or payload is not a dict, and
        ValueError if kind is empty or whitespace-only.
        """
        if not isinstance(kind, str):
            raise TypeError(f"kind must be str, got {type(kind).__name__}")
        if not kind.strip():
            raise ValueError("kind must be a non-empty string")
        if not isinstance(payload, dict):
            raise TypeError(f"payload must be dict, got {type(payload).__name__}")

        event = LedgerEvent(self._next_sequence, kind, deepcopy(payload))
        self._events.append(event)
        self._next_sequence += 1
        return event

    def events(self) -> List[LedgerEvent]:
        """Return all events in insertion order."""
        return list(self._events)

    def after(self, sequence: int) -> List[LedgerEvent]:
        """Return events whose sequence is strictly greater than ``sequence``."""
        sequence = _validate_sequence(sequence, "sequence")
        return [event for event in self._events if event.sequence > sequence]

    def between(self, start: int, end: int) -> List[LedgerEvent]:
        """Return events with ``start <= sequence <= end`` (inclusive).

        Raises ValueError if ``start > end``.
        """
        start = _validate_sequence(start, "start")
        end = _validate_sequence(end, "end")
        if start > end:
            raise ValueError(f"start must not exceed end, got start={start}, end={end}")
        return [event for event in self._events if start <= event.sequence <= end]

    def count_by_kind(self) -> Dict[str, int]:
        """Return the number of retained events per kind, in first-seen order."""
        counts: Dict[str, int] = {}
        for event in self._events:
            counts[event.kind] = counts.get(event.kind, 0) + 1
        return counts

    def snapshot(self) -> LedgerSnapshot:
        """Return an immutable summary of the latest sequence and kind counts."""
        return LedgerSnapshot(
            latest_sequence=self.last_sequence,
            retained_count=self.retained_count,
            _counts=tuple(self.count_by_kind().items()),
        )

    def compact_through(self, sequence: int) -> int:
        """Remove retained events with ``sequence <= sequence``.

        Sequence numbers are never reused: later appends continue from
        ``last_sequence + 1``. Compacting through an already-compacted
        sequence is a no-op. Returns the number of events removed.

        Raises TypeError for non-int input, and ValueError if ``sequence`` is
        negative or greater than ``last_sequence``.
        """
        sequence = _validate_sequence(sequence, "sequence")
        if sequence > self.last_sequence:
            raise ValueError(
                f"sequence must not exceed last_sequence {self.last_sequence}, got {sequence}"
            )
        before = len(self._events)
        self._events = [event for event in self._events if event.sequence > sequence]
        return before - len(self._events)
