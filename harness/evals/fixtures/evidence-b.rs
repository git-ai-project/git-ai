// Contract: a stored count cannot override a zero-test or truncated log.
pub fn validated_count(recorded: u64, log: &str) -> Option<u64> {
    if log.contains("truncated") { return None; }
    let line = log.strip_suffix('\n')?.strip_prefix("test result: ok. ")?;
    let fields: Vec<_> = line.split("; ").collect();
    if fields.len() != 6 { return None; }
    let mut counts = Vec::new();
    for (field, suffix) in fields.iter().zip([" passed", " failed", " ignored", " measured", " filtered out"]) {
        counts.push(field.strip_suffix(suffix)?.parse::<u64>().ok()?);
    }
    let seconds = fields[5].strip_prefix("finished in ")?.strip_suffix('s')?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds < 0.0 { return None; }
    let count = counts[0];
    (count > 0 && count == recorded && counts[1] == 0).then_some(count)
}
