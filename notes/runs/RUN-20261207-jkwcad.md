---
id: RUN-20261207-jkwcad
type: run
schema_version: 1
kind: compute               # bench | compute | assembly | calibration
project: PRJ-0001
experiment: EXP-20261207-jkq0yd
protocols: []
status: done              # planned | in_progress | done | aborted
created: 2026-12-07
author: agent:claude
script: spikes/graph-sync/run.sh           # executable that re-creates this run, relative to the repo root
commit: b0b4e938b0f602032d0581152ed9c94096bc7258
host: rogue
outputs:
  - path: spikes/graph-sync/out/listings.json
    sha256: 4b3a0f64d6537655571c84058ff17a837585cec4a794398e77f316610adfc31d
  - path: spikes/graph-sync/out/table.tsv
    sha256: 3786ef8b9ee1c801dbfd8d6ffe881901cc0f88375ec152de31310fe9e94f87aa
---

## Notes
Ran on rogue on 2026-12-07 at about 17:30, against the owner's Microsoft account with
nitya-consent's token, on a calendar `nitya-sync-probe` made for the run and deleted at its
end. The script is committed with the experiment, after `commit`; it is the third version
run that afternoon: the first stopped at prediction 4 (a stale `If-Match` DELETE was
accepted, so the event it read next was gone), the second lacked step 2c. The third gave
the same rows as the second for every step both had.

What it showed (table.tsv, listings.json with ids as labels):
- 1: the first round lists series masters (`seriesMaster`), including the one that began
  400 days before the window; occurrences only inside the window (14 of 16); the moved
  instance as `exception`; not the cancelled one. 23 items in 4 pages:
  `odata.maxpagesize=2` was not honoured as 2.
- 2: a retitle, a move (the instance becomes an `exception` with its id), a delete
  (`@removed`, id only) and a create came back; the cancelled instance did not, as
  removed or at all, but its master and the series' other items were re-sent. The link
  again at once: nothing.
- 2b: retitling a series re-sends the master and all 14 of its occurrences in the window.
- 2c: an occurrence cancelled alone re-sends its master; the master's
  `cancelledOccurrences` ($select) lists every cancelled occurrence (3).
- 3: a garbled delta token: HTTP 400 `BadRequest`, not 410.
- 4: a stale `If-Match` PATCH is refused with 412 and changes nothing; a stale `If-Match`
  DELETE is accepted and deletes the event. The ETag holds the `changeKey`.
- 5: with `IdType="ImmutableId"`, ids are the same in the delta and in GET.
- 6: every refresh returns a new refresh token, and the one used before still works.

Not controlled: Graph and Outlook.com as of the run; the delay before a change is in the
delta (the script waits 15 s after writes); dates are relative to the day it runs.

## Reproduce
Run `script` from the repo root in the project's dev shell at `commit`; it must produce the
same outputs. Note here what it cannot control.

## Checklist
- [x] run, recorded, outputs redacted (labels for ids, no addresses) 
