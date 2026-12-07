---
id: EXP-20261207-jkq0yd
type: experiment
schema_version: 1
title: Does Microsoft Graph's calendarView delta on one calendar report series, edited, moved and cancelled instances and deletions within a date window, expire with a clear error, refuse stale writes under If-Match, and rotate refresh tokens?
project: PRJ-0001
status: concluded         # planned | active | paused | concluded | abandoned
outcome: positive         # null | positive | negative | inconclusive | infra
influenced_by: [EXP-20261123-bhfzfs, EXP-20261127-mqzh92]
created: 2026-12-07
author: agent:claude
protocols: []
materials: []
tags: []
review: pending
---

## Question
Phase 2 item 3's Microsoft Graph driver (ADR-0017's `Driver`, two-way, on the owner's
choices of 2026-12-07 in [[AGS-20261207-jhsvr9]]: as ADR-0018, a window from a year back
to two years ahead, events with attendees refused on write) rests on how Graph reports
changes, which [[EXP-20261123-bhfzfs]] never exercised: it wrote and read whole events.
Graph follows changes only over a date range (`calendarView/delta`). Does its delta give
what the engine stores, one item per series or single event, and can a write be refused
when the event changed at Microsoft since nitya read it?

## Hypothesis and predictions
H1: `/me/calendars/{id}/calendarView/delta` over the window lists the window's
occurrences, exceptions and single events, ending in a `@odata.deltaLink`; following the
link later returns what changed; series masters come from a separate GET.

1. The first round (`Prefer: odata.maxpagesize=2` to force pages) lists the single events,
   each occurrence of a weekly series in the window (type `occurrence`), its moved
   instance (`exception`) and not its cancelled one, and no `seriesMaster`; pages carry
   `@odata.nextLink`, the last `@odata.deltaLink`. A series that began before the window
   shows only its occurrences inside it. If masters are listed, the driver needs no GET.
2. After edits at Microsoft (a single event retitled, an instance moved, another
   cancelled, a single event deleted, one created), the delta link returns those, deletes
   and cancelled instances as `@removed` with only an id; a delta link used again right
   away returns nothing. If a series edit re-sends every occurrence, the driver must
   collapse them to one master fetch.
3. A garbled delta token is answered with 410 (`syncStateNotFound` or similar), which the
   driver maps to the engine's `CursorExpired`; if it is 400, that too.
4. PATCH and DELETE with `If-Match` of a stale `@odata.etag` answer 412 and change
   nothing; with the current one they succeed. If Graph ignores `If-Match`, the driver
   must compare `changeKey` itself before writing.
5. With `Prefer: IdType="ImmutableId"`, the ids in the delta equal those of GET.
6. Each refresh returns a new refresh token; the one used before still works once more.
   If the old one stops working, a lost rotation locks the channel out, so the engine must
   keep the new token before anything else (it does, for fetch; push must too).

## Plan
1. A script in `spikes/graph-sync/` makes a throwaway calendar on the owner's Microsoft
   account (nitya-consent's token, as the round trip used it), adds two single events, a
   weekly series starting in the window and one that began 400 days ago, moves one
   instance and cancels another, and runs the first delta round over the window.
2. Edits as in prediction 2, then follows the delta link, and again at once.
3. A garbled delta token; stale and current `If-Match` on PATCH and DELETE; ids with
   and without `ImmutableId`; two refreshes and the first token again.
4. Writes redacted listings (only the fields the driver reads) and one row per
   prediction to the run's directory; deletes the calendar. Nothing secret is written.

## Success criteria
Positive when predictions 1 to 6 hold, or fail only in ways the driver can handle as each
names (masters by GET, collapsing re-sent occurrences, its own changeKey check). Negative
if Graph's delta misses a change or a stale write goes through with no way to tell.

## Runs
One line per run after its link, what was tried and what it showed; `yajna validate`
rejects a bare link here. Metric runs also land in results.tsv.
- [[RUN-20261207-jkwcad]] a throwaway calendar changed every way a channel sees: masters
  are in the delta, a cancelled occurrence only re-sends its master, a garbled token is 400,
  a stale If-Match DELETE goes through, refresh tokens rotate and the old ones still work
- [[RUN-20261207-jkwcad]] compute run, not yet described

## Conclusion
Draft by agent:claude, for the owner to approve. [[RUN-20261207-jkwcad]] answers every
prediction; three failed as written, each in a way the driver can handle, so H1 holds in
substance: Graph's `calendarView/delta` over the window can be a channel's cursor.

- The delta lists series masters, so the driver keeps one item per master, exception and
  single event, as for Google, and skips `occurrence` items (prediction 1 failed the
  better way: no GET for masters). A series that began before the window is listed whole.
- A changed or cancelled occurrence re-sends its master; a cancelled one is never reported
  itself (prediction 2 failed). The master's `cancelledOccurrences` names them, so on each
  master the driver reads them with one GET and writes EXDATEs. A series edit re-sends
  every occurrence, which the driver skips.
- A garbled delta token is 400, not 410 (prediction 3 failed): the driver treats a 400 on
  a delta link as an expired cursor, and the engine syncs in full.
- `If-Match` holds on PATCH (412) but not on DELETE, which deletes regardless
  (prediction 4 failed for delete): before a delete the driver reads the event and
  compares its ETag with the one the change was made from, refusing on a difference. A
  change made at Microsoft in the moment between the two can still be lost.
- Immutable ids are stable between delta and GET (prediction 5).
- Every refresh rotates the refresh token and the old one keeps working (prediction 6): a
  lost rotation does not lock the channel out, but the engine keeps the newest, now from
  writes as well as fetches.

For the project: item 3 builds on this; ADR-0019 records the driver's choices. Moving the
window needs a new first round, and the engine's full sync drops what fell out of it.
