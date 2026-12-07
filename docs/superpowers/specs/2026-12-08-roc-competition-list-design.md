# roc-server: list stored competitions and clear one — design (short)

Date: 2026-12-08. Status: approved in conversation ("Yes please do, and add
it to the competition monitor too").

**Intent.** The operator reuses competition IDs for tests and events; old
punches under a reused ID end up in MeOS when it fetches from the start.
They want to see which competition IDs hold punches and clear one.

**Approaches.** (1) A list + per-competition clear on roc-server, mirrored in
the competition monitor (chosen). (2) Only advise a new ID per event — keeps
working, but gives no way to clean up. (3) Clear everything — loses other
competitions' history.

**Design.**
- roc-server `Store::competitions()` → per competition ID with punches (the
  legacy empty ID excluded): punch count, first and last `received_at`
  (ISO-8601 UTC), newest activity first. `/status.json` gains
  `competitions: [{competition_id, punches, first_received, last_received}]`
  (additive).
- `POST /clearcompetition` (form `competition_id`, `confirm`): deletes that
  competition's punches only if `confirm == competition_id`, else 400; 200
  body `{"deleted": n}`. Punch IDs are `AUTOINCREMENT`, never reused, so
  MeOS's "after id N" polling stays correct. The current competition may be
  cleared too; the pages warn first ("MeOS uses this competition…").
- roc-server page: "Stored competitions" table (ID, punches, first, last,
  current marked) with "Clear…" per row: a prompt asks to type the ID.
- Competition monitor: the same table from `roc.competitions` in its
  `/api/status`, and `POST /api/competitions/clear` (same form) forwarded to
  roc-server's `/clearcompetition`, status and body passed through.
- Not touched: lora-server's outgoing buffer (its own `/clearpunches`).

**Calls I made.** Legacy punches without an ID aren't listed (they can't
reach MeOS anyway). Confirmation by typing the ID, not a checkbox.
