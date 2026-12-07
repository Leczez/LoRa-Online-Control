# roc-server Competition List and Clear — Implementation Plan

> For agentic workers: REQUIRED SUB-SKILL superpowers:executing-plans. Steps use `- [ ]`.

**Goal:** list stored competition IDs with punch counts and clear one, on the roc-server page and the competition monitor.
**Spec:** `docs/superpowers/specs/2026-12-08-roc-competition-list-design.md`

## Global Constraints
- `/status.json` and `/api/status` changes are additive.
- Clearing needs `confirm == competition_id`; only that competition's rows are deleted.

## Review Focus
1. Clearing one ID leaves other IDs and new punches intact; new punches get higher IDs than any deleted one (MeOS "after id" polling).
2. Wrong/empty confirmation, unknown ID, or a URL-encoded ID with spaces/`+`.

### Task 1: roc-server store, route, status, page
- [ ] Tests (store.rs): `competitions_lists_ids_with_counts_newest_first` (two IDs + one legacy '' row → two entries, counts, newest first, ISO times ending in `Z`); `clear_competition_deletes_only_that_id` (returns count; other ID untouched); `ids_keep_growing_after_clear` (record, clear, record → new id > old max).
- [ ] Tests (main.rs, real server): `clearcompetition_requires_typed_confirmation` (confirm mismatch → 400, nothing deleted); `clearcompetition_deletes_and_status_lists` (`competition_id=a+b&confirm=a+b` → 200 `{"deleted":n}`; `/status.json` `competitions` no longer lists it).
- [ ] Implement `Store::competitions() -> Result<Vec<CompetitionSummary>>`, `Store::clear_competition(&str) -> Result<usize>`, the route, the status field, the page table + Clear prompt.
- [ ] `cargo test -p roc-server` → PASS; commit `feat(roc-server): list stored competitions and clear one`.

### Task 2: competition monitor
- [ ] Test (dashboard): `clear_competition_is_forwarded` — POST `/api/competitions/clear` body passes through to the fake roc-server's `/clearcompetition`, upstream status returned.
- [ ] Implement the route and the page table (from `roc.competitions`) with Clear prompt.
- [ ] `cargo test -p dashboard` → PASS; render check of both pages; commit `feat(dashboard): stored competitions with clear`.
