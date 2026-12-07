# ADR-0019: Microsoft calendars sync as Google's do, over a rolling window, and events with attendees are not written

Status: accepted (2026-12-07; the owner chose sign-in, channels and editing as for Google, a window from a year back to two years ahead, and refusing events with attendees; the driver's details settled by agent:claude for the owner to check)
Date: 2026-12-07

## Context
Phase 2 item 3 is the Microsoft Graph calendar driver, two-way, for Microsoft 365 and
Outlook.com accounts, on ADR-0017's engine and with [[EXP-20261123-bhfzfs]]'s contract.
Its round trip ([[RUN-20261124-hwkyzz]]) found what Graph keeps of an event; three
things were open, and the owner settled them on 2026-12-07 ([[AGS-20261207-jhsvr9]]):
- Whether sign-in, channels and editing work as ADR-0018 has them for Google.
- Graph follows changes only over a date range (`calendarView/delta`), where Google's
  sync token follows a whole calendar: which range.
- Graph cannot save an event with attendees without sending them invitations, and nitya
  has no `calendar.invite` grant yet (ADR-0004): what a write of such an event does.

Alternatives considered:
- A first channel from the agenix token `nitya-consent` wrote (no new sign-in), as for
  Google in ADR-0018.
- A wider window (five years each way), or no window: re-listing the whole calendar on
  every poll instead of following changes.
- Writing events with attendees and sending the invitations; or writing them without the
  attendees, so Microsoft's copy differs from nitya's.

[[EXP-20261207-jkq0yd]] checked what the driver rests on that the round trip had not:
the delta's shape, an expired delta link, `If-Match`, immutable ids, refresh rotation.

## Decision
- **As Google** (ADR-0018): `nitya-node channels add microsoft` signs the account in
  from the node's browser; the server trades the code, lists the calendars and keeps the
  refresh token in its store under `tokens`; one channel per calendar, named by its id,
  provider `microsoft`; `nitya-node events` reads and changes them. The app registration
  is a public client (ADR-0009): the server takes its client id
  (`--microsoft-client-id`, `microsoftClientId`), which is not a secret, and the redirect
  is `http://localhost:<port>/`, as the registration has it.
- **A window from a year back to two years ahead.** The cursor is Graph's delta link and
  the day the window was set; after 30 days the driver asks the engine for a full sync,
  which sets the window again and drops what fell out of it. A series that began before
  the window is kept whole.
- **Items**: one per single event, series master and changed occurrence (Graph's
  `exception`), as for Google; plain occurrences in the delta are skipped. Graph never
  reports a cancelled occurrence itself, only its master again
  ([[EXP-20261207-jkq0yd]]): the master's `cancelledOccurrences` give its EXDATEs, and
  the ETag nitya keeps for a master counts them, so the engine does not skip a master
  whose cancellations changed. A 400 or 410 on a delta link asks for a full sync. Ids are
  Graph's immutable ids; zones Graph names the Windows way are mapped to IANA zones
  (CLDR's table), an unknown one to UTC.
- **Writing**: refused before queueing what Graph cannot hold: attendees (Graph would
  invite them; by the owner's choice, until `calendar.invite`), RDATE,
  `RANGE=THISANDFUTURE`, a rule Graph's patterns cannot express, more than one alarm,
  an alarm after the start, `DURATION`, floating time, a property Graph has no field for
  (URL, ATTACH, X-, PRIORITY…). Updates carry `If-Match`; Graph ignores it on DELETE, so
  a delete first reads the event and compares the ETag itself. A master's rule is only
  sent when it changed (sending it drops the series' changed occurrences), and its
  EXDATEs cancel the occurrences they name. A new changed occurrence is written to the
  occurrence its RECURRENCE-ID names; STATUS:CANCELLED on one cancels it. A changed
  occurrence cannot be put back as it was: deleting its item is refused.
- **Mapping**: as the round trip's driver did. Graph gives every event its own UID, so a
  new event's UID is Microsoft's, not the one written. No alarm turns the reminder off;
  one alarm is the reminder. A description is sent only when there is one and it changed:
  a body, even empty, has Exchange rewrite the event about a second after the write,
  which makes the ETag just read stale (found building the driver, 2026-12-07).
- **Tokens**: Microsoft rotates the refresh token on each use and the old one still
  works ([[EXP-20261207-jkq0yd]]). The driver uses the newest it was given, and the
  engine keeps it after a write as well as after a fetch (`Driver::rotated`).

## Consequences
- Microsoft 365 and Outlook.com calendars sync both ways once the server has the client
  id; the agenix token `nitya-consent` wrote stays the token probe's only.
- Events entirely before last year or more than two years ahead are not in nitya; a
  series is, if any of it reaches into the window.
- Events with attendees, including those others invite you to, can be read but not
  changed through nitya until invitations are built.
- A delete can still lose a change made at Microsoft in the moment between nitya reading
  the event and deleting it.
- After an edit that changes a description, Exchange changes the event again a second
  later, so a second edit before the next sync is refused as a conflict: sync, then edit.
- An event whose reminder was the calendar's default comes back as that many minutes;
  iCalendar has no way to say "the default".
- CalDAV, free/busy and invitations are later items.
