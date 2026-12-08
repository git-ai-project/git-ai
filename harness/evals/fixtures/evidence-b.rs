// Contract: a stored count cannot override a zero-test or truncated log.
pub fn validated_count(recorded: u64, log: &str) -> Option<u64> {
    if log.contains("truncated") { return None; }
    let count = log.strip_prefix("test result: ok. ")?.split_whitespace().next()?.parse::<u64>().ok()?;
    (count > 0 && count == recorded).then_some(count)
}
