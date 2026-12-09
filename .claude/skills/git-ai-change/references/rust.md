# Rust boundaries for Git AI

Read the current repository contracts first. The checkout uses Rust 2024 and
documents its toolchain floor; do not copy a generic older-edition default.
Preserve GitAiError and existing dependencies instead of migrating everything
to anyhow/thiserror. Trace2 processing is async: RTK's synchronous CLI rules do
not apply. Add no ingestion-path I/O or per-item Git process loops.

Borrow strings/slices when ownership is unnecessary; do not refactor working
ownership solely to match a checklist. For untrusted paths/text, preserve bytes
and UTF-8 boundaries. Check integer classes, unknown versus zero, overflow and
replay identities when touching token accounting. Test errors, empty inputs and
legacy state as actual behavior, not source-text patterns. Demonstrate any
performance claim with a bounded representative measurement.
