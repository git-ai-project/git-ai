# Review output contract

Return base_sha, head_sha, diff_sha256, reviewed_paths, unread_paths, findings
and unknowns. A finding contains rule/summary, P0-P3 severity, path, verified
line when available, trigger, impact, evidence and next action. An empty
findings list is valid for a healthy control. Never invent locations.

Missing identity, unread assigned paths or unresolved contradictory evidence
make the recommendation UNKNOWN. A local code recommendation is not CI,
installed-binary validation, maintainer approval or permission to merge.
Separate the reviewer from the implementer by actual invocation identity,
not just a role name typed into its final answer.
