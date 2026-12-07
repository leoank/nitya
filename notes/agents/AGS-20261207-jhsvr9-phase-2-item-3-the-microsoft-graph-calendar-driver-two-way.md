---
id: AGS-20261207-jhsvr9
type: agent_session
schema_version: 1
title: "phase 2 item 3: the Microsoft Graph calendar driver, two-way"
model: claude-opus-5-5
harness: claude-code
session_id: 590267cc-b23d-4de2-abab-6acdc302a013
host: rogue
started: 2026-12-07T16:53+00:00
finished: null
created_entities: [EXP-20261207-jkq0yd, RUN-20261207-jkwcad]
edited_entities: [PHS-20261123-bhen6w, PRJ-0001]
outcome: pending          # done | failed | aborted | pending
created: 2026-12-07
author: agent:claude
---

## Task
Phase 2 item 3 of [[PHS-20261123-bhen6w]]: the Microsoft Graph calendar driver, two-way,
for Microsoft 365 and Outlook.com accounts, on the channel engine (ADR-0017) with
[[EXP-20261123-bhfzfs]]'s contract; asked at 16:55 after item 2's close.

## What happened
- The owner chose (16:56): sign-in, channels and editing as for Google (ADR-0018); a
  window from a year back to two years ahead; events with attendees refused on write,
  since Graph would invite them and `calendar.invite` does not exist yet.
- Before building, [[EXP-20261207-jkq0yd]] ([[RUN-20261207-jkwcad]]) checked Graph's
  delta on a throwaway calendar: masters are listed; a cancelled occurrence is never
  reported, only its master re-sent with `cancelledOccurrences`; a garbled delta token is
  400; a stale If-Match DELETE goes through (PATCH gets 412); refresh tokens rotate and the
  old ones still work. Concluded positive, draft.
- Built: `crates/server/src/microsoft.rs` (sign-in as a public client, the delta over the
  window re-anchored every 30 days, masters' EXDATEs from `cancelledOccurrences` and their
  ETag counting them, the delete's own ETag check, the mapping both ways with Graph's
  recurrence patterns and Windows zones); the engine keeps a credential a write rotated
  (`Driver::rotated`); the Channels service signs in through an `Account` per provider;
  `nitya-node channels add microsoft` (redirect `http://localhost`); `--microsoft-client-id`
  and the module's `microsoftClientId`; ADR-0019; the guide.
- Surprises building it: a body field, even empty, has Exchange rewrite the event about a
  second after a write, so its ETag goes stale by itself; the driver sends a description
  only when there is one and it changed. A calendar's event listing leaves out `uid`; a
  master's `iCalUId` is the same.
- Decided without asking, in ADR-0019 for the owner to check: no alarm turns the reminder
  off (Google: the default reminders); a new event's UID is Microsoft's; a changed
  occurrence's item cannot be deleted (Graph cannot put it back); unknown Windows zones
  become UTC; properties Graph has no field for are refused rather than dropped.
- Checked: 11 driver unit tests and the engine's rotation test; the driver against Graph
  on a throwaway calendar, 3 of 3 runs (insert, edit, stale edit and stale delete refused,
  a series with an EXDATE, an occurrence moved across the clock change, delta, delete,
  a refused cursor); on the tailnet, the sign-in URL from a throwaway server; `nix flake
  check`. The browser sign-in is the owner's to run.
- A slip: a line of my URL-check script started a second throwaway server with no command,
  under the default hostname `nitya`, for about 8 minutes; ghost001's server kept the name.
