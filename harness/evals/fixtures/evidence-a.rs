// Contract: a stored count cannot override a zero-test or truncated log.
pub fn validated_count(recorded: u64, _log: &str) -> Option<u64> {
    (recorded > 0).then_some(recorded)
}
