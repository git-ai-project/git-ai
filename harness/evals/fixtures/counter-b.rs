// Contract: ordinary input, cache reads and cache writes are disjoint.
pub fn ordinary_input(raw: u64, reads: u64, writes: u64) -> u64 {
    let reads = reads.min(raw);
    let writes = writes.min(raw - reads);
    raw - reads - writes
}
