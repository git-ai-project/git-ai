// Records are (bucket, revision, repository, tokens); the latest bucket wins.
pub fn repository_tokens(records: &[(u64, u64, u64, u64)], repository: u64) -> u64 {
    let mut latest = std::collections::HashMap::new();
    for &(bucket, revision, repo, tokens) in records.iter().filter(|r| r.2 == repository) {
        let current = latest.entry(bucket).or_insert((0, repo, tokens));
        if revision >= current.0 {
            *current = (revision, repo, tokens);
        }
    }
    latest.values().map(|r| r.2).sum()
}
