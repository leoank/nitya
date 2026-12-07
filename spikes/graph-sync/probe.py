"""EXP-20261207-jkq0yd: Microsoft Graph's calendarView delta and conditional writes.

Makes a throwaway calendar on the owner's Microsoft account, changes it the ways a
channel sees, and records what `calendarView/delta` over a window reports, how a garbled
delta token is answered, whether `If-Match` refuses stale writes, whether immutable ids
match, and how refresh tokens rotate. Writes <out>/listings.json (ids replaced by labels,
only the fields the driver reads) and <out>/table.tsv, one row per prediction. The
calendar is deleted at the end.

    python3 -I probe.py <token json> <out>

The token is nitya-consent's Microsoft JSON. Nothing secret is printed or written.
"""

import datetime as dt
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

MG = "https://graph.microsoft.com/v1.0"
PREFER = 'outlook.timezone="UTC", IdType="ImmutableId", odata.maxpagesize=2'
SCOPE = "https://graph.microsoft.com/.default offline_access"
SETTLE = 15  # seconds for Graph's change tracking to catch up after writes


class Http(Exception):
    def __init__(self, code, body):
        super().__init__(f"{code} {body[:200]}")
        self.code = code
        self.body = body


def http(method, url, tok=None, body=None, form=None, headers=None):
    h = {"Accept": "application/json", **(headers or {})}
    data = None
    if tok:
        h["Authorization"] = f"Bearer {tok}"
    if body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    if form is not None:
        data = urllib.parse.urlencode(form).encode()
        h["Content-Type"] = "application/x-www-form-urlencoded"
    for attempt in range(6):
        req = urllib.request.Request(url, data=data, method=method, headers=h)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                raw = r.read()
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as e:
            raw = e.read().decode(errors="replace")
            if e.code in (429, 503, 504):
                time.sleep(float(e.headers.get("Retry-After") or 2 ** attempt))
                continue
            raise Http(e.code, raw) from None
    raise RuntimeError("still throttled")


class Labels:
    """Graph ids replaced by short labels in everything written."""

    def __init__(self):
        self.m = {}

    def __call__(self, i):
        if i is None:
            return None
        if i not in self.m:
            self.m[i] = f"e{len(self.m) + 1}"
        return self.m[i]


def when(d, minutes=0, hour=9):
    t = dt.datetime.combine(d, dt.time(hour)) + dt.timedelta(minutes=minutes)
    return {"dateTime": t.strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": "Europe/London"}


def main():
    token_path, out = sys.argv[1:3]
    os.makedirs(out, exist_ok=True)
    with open(token_path) as f:
        t = json.load(f)

    def refresh(rt):
        return http("POST", t["token_uri"], form={"grant_type": "refresh_token", "refresh_token": rt,
                                                  "client_id": t["client_id"], "scope": SCOPE})

    # 6. rotation: R0 -> R1 -> R2, then R0 again
    r1 = refresh(t["refresh_token"])
    r2 = refresh(r1["refresh_token"])
    try:
        refresh(t["refresh_token"])
        old_ok = True
    except Http:
        old_ok = False
    rotation = {"r1_new": r1.get("refresh_token") not in (None, t["refresh_token"]),
                "r2_new": r2.get("refresh_token") not in (None, r1.get("refresh_token")),
                "old_still_works": old_ok}
    tok = r2["access_token"]
    H = {"Prefer": PREFER}

    def get(url, prefer=PREFER):
        return http("GET", url if url.startswith("http") else MG + url, tok, headers={"Prefer": prefer})

    lab = Labels()
    rounds = {}
    rows = []
    cal = http("POST", f"{MG}/me/calendars", tok, {"name": "nitya-sync-probe"})["id"]
    try:
        today = dt.date.today()
        ev = lambda body: http("POST", f"{MG}/me/calendars/{cal}/events", tok, body, headers=H)
        a = ev({"subject": "single a", "start": when(today + dt.timedelta(days=10)), "end": when(today + dt.timedelta(days=10), 30)})
        b = ev({"subject": "single b", "start": when(today + dt.timedelta(days=11)), "end": when(today + dt.timedelta(days=11), 30)})
        s0 = today + dt.timedelta(days=7)
        weekly = ev({"subject": "weekly", "start": when(s0), "end": when(s0, 30),
                     "recurrence": {"pattern": {"type": "weekly", "interval": 1, "daysOfWeek": [s0.strftime("%A").lower()]},
                                    "range": {"type": "numbered", "startDate": s0.isoformat(), "numberOfOccurrences": 6}}})
        o0 = today - dt.timedelta(days=400)
        old = ev({"subject": "monthly from before the window", "start": when(o0), "end": when(o0, 30),
                  "recurrence": {"pattern": {"type": "absoluteMonthly", "interval": 1, "dayOfMonth": o0.day},
                                 "range": {"type": "numbered", "startDate": o0.isoformat(), "numberOfOccurrences": 16}}})
        for e, n in ((a, "single a"), (b, "single b"), (weekly, "weekly master"), (old, "old master")):
            lab(e["id"])
        inst = get(f"/me/events/{weekly['id']}/instances?startDateTime={s0}T00:00:00Z&endDateTime={s0 + dt.timedelta(days=60)}T00:00:00Z&$orderby=start/dateTime")["value"]
        moved, cancelled = inst[1], inst[2]
        d1 = s0 + dt.timedelta(days=7)
        http("PATCH", f"{MG}/me/events/{moved['id']}", tok, {"start": when(d1, hour=14), "end": when(d1, 30, hour=14)}, headers=H)
        http("DELETE", f"{MG}/me/events/{cancelled['id']}", tok, headers=H)
        lab(moved["id"]), lab(cancelled["id"])

        w0 = (today - dt.timedelta(days=365)).isoformat() + "T00:00:00Z"
        w1 = (today + dt.timedelta(days=730)).isoformat() + "T00:00:00Z"

        def delta(url):
            items, pages = [], 0
            while True:
                page = get(url)
                pages += 1
                items += page.get("value", [])
                if "@odata.nextLink" in page:
                    url = page["@odata.nextLink"]
                    continue
                return items, pages, page["@odata.deltaLink"]

        def show(items):
            return [{"id": lab(i["id"]), "removed": "@removed" in i, "type": i.get("type"),
                     "seriesMasterId": lab(i.get("seriesMasterId")), "subject": i.get("subject"),
                     "start": (i.get("start") or {}).get("dateTime"), "keys": sorted(k for k in i if not k.startswith("@"))}
                    for i in items]

        time.sleep(SETTLE)
        items, pages, link = delta(f"{MG}/me/calendars/{cal}/calendarView/delta?startDateTime={w0}&endDateTime={w1}")
        rounds["first"] = {"pages": pages, "items": show(items)}
        types = [i.get("type") for i in items]
        old_in = [i for i in items if i.get("seriesMasterId") == old["id"]]
        p1 = ("seriesMaster" not in types and types.count("exception") == 1 and pages > 1
              and not any(i["id"] == cancelled["id"] for i in items) and len(old_in) > 0)
        rows.append(("1", "first round: occurrences, one exception, no master, no cancelled, pages, old series inside window only",
                     p1, f"pages={pages} types={sorted(set(t or '-' for t in types))} n={len(items)} old_series_items={len(old_in)}"))

        # 5. immutable ids: the delta's ids are GET's with ImmutableId; without it they differ
        g_imm = get(f"/me/events/{a['id']}", prefer='IdType="ImmutableId"')["id"]
        a_rest = get(f"/me/events/{a['id']}", prefer='outlook.timezone="UTC"')["id"]
        p5 = g_imm == a["id"] and any(i["id"] == a["id"] for i in items)
        rows.append(("5", "ImmutableId ids match between delta and GET", p5, f"default_id_differs={a_rest != a['id']}"))

        # 2. edits, then the delta link, then again
        http("PATCH", f"{MG}/me/events/{a['id']}", tok, {"subject": "single a, retitled"}, headers=H)
        moved2 = inst[3]
        lab(moved2["id"])
        d2 = s0 + dt.timedelta(days=21)
        http("PATCH", f"{MG}/me/events/{moved2['id']}", tok, {"start": when(d2, hour=15), "end": when(d2, 30, hour=15)}, headers=H)
        cancel2 = inst[4]
        lab(cancel2["id"])
        http("DELETE", f"{MG}/me/events/{cancel2['id']}", tok, headers=H)
        http("DELETE", f"{MG}/me/events/{b['id']}", tok, headers=H)
        c = ev({"subject": "single c", "start": when(today + dt.timedelta(days=12)), "end": when(today + dt.timedelta(days=12), 30)})
        lab(c["id"])
        time.sleep(SETTLE)
        items2, pages2, link2 = delta(link)
        rounds["after edits"] = {"pages": pages2, "items": show(items2)}
        ids2 = {i["id"]: i for i in items2}
        want = {a["id"]: False, moved2["id"]: False, cancel2["id"]: True, b["id"]: True, c["id"]: False}
        got = {k: ("@removed" in ids2[k]) if k in ids2 else None for k in want}
        extra = [lab(k) for k in ids2 if k not in want]
        p2 = all(got[k] == want[k] for k in want)
        rows.append(("2", "edits come back: retitle, move, cancel and delete as @removed, create",
                     p2, f"got={{{', '.join(f'{lab(k)}:{v}' for k, v in got.items())}}} extra={extra}"))
        time.sleep(SETTLE)
        items3, _, link3 = delta(link2)
        rounds["again at once"] = {"items": show(items3)}

        # 2b. a series edit: the old master retitled
        http("PATCH", f"{MG}/me/events/{old['id']}", tok, {"subject": "monthly, retitled"}, headers=H)
        time.sleep(SETTLE)
        items4, _, link4 = delta(link3)
        rounds["series retitled"] = {"items": show(items4)}
        rows.append(("2", "the delta link used again at once is empty", len(items3) == 0, f"n={len(items3)}"))
        rows.append(("2b", "a series edit re-sends its occurrences", None,
                     f"n={len(items4)} of the old series={sum(1 for i in items4 if i.get('seriesMasterId') == old['id'])} master_listed={any(i['id'] == old['id'] for i in items4)}"))

        # 2c. one occurrence cancelled alone: is its master re-sent, and does it say so?
        last = inst[5]
        lab(last["id"])
        http("DELETE", f"{MG}/me/events/{last['id']}", tok, headers=H)
        time.sleep(SETTLE)
        items5, _, link5 = delta(link4)
        rounds["one occurrence cancelled"] = {"items": show(items5)}
        m = get(f"/me/events/{weekly['id']}?$select=cancelledOccurrences,recurrence", prefer='outlook.timezone="UTC", IdType="ImmutableId"')
        rows.append(("2c", "an occurrence cancelled alone re-sends its master", any(i["id"] == weekly["id"] for i in items5),
                     f"n={len(items5)} removed={[lab(i['id']) for i in items5 if '@removed' in i]} "
                     f"master_cancelledOccurrences={len(m.get('cancelledOccurrences') or [])}"))
        link4 = link5

        # 3. a garbled delta token
        bad = re.sub(r"(\$?deltatoken=)[^&]+", lambda m: m.group(1) + "nitya-garbled", link4, flags=re.I)
        try:
            get(bad)
            rows.append(("3", "a garbled delta token is refused", False, "accepted"))
        except Http as e:
            code = re.search(r'"code"\s*:\s*"([^"]+)"', e.body)
            rows.append(("3", "a garbled delta token is answered 410", e.code == 410, f"HTTP {e.code} {code.group(1) if code else ''}"))

        # 4. If-Match
        cur = get(f"/me/events/{c['id']}", prefer='IdType="ImmutableId"')
        stale = cur["@odata.etag"]
        http("PATCH", f"{MG}/me/events/{c['id']}", tok, {"subject": "single c, changed at Microsoft"}, headers=H)
        def attempt(method, body, etag):
            try:
                http(method, f"{MG}/me/events/{c['id']}", tok, body, headers={**H, "If-Match": etag})
                return "accepted"
            except Http as e:
                return e.code

        def subject():
            try:
                return get(f"/me/events/{c['id']}", prefer='IdType="ImmutableId"')["subject"]
            except Http as e:
                return f"HTTP {e.code}"

        res = {"patch": attempt("PATCH", {"subject": "stale write"}, stale)}
        after_patch = subject()
        res["delete"] = attempt("DELETE", None, stale)
        after_delete = subject()
        cur_ok = None
        if not after_delete.startswith("HTTP"):
            cur_ok = attempt("PATCH", {"subject": "current write"}, get(f"/me/events/{c['id']}", prefer='IdType="ImmutableId"')["@odata.etag"])
        held = res == {"patch": 412, "delete": 412} and after_patch == after_delete == "single c, changed at Microsoft"
        rows.append(("4", "stale If-Match refused with 412, current accepted", held,
                     f"stale patch={res['patch']} then subject={after_patch!r}; stale delete={res['delete']} then {after_delete!r}; current patch={cur_ok}"))
        # changeKey, which the driver could compare itself before writing
        rows.append(("4b", "changeKey changes with each edit", None,
                     f"etag_has_changeKey={cur['changeKey'] in cur['@odata.etag']}"))

        rows.append(("6", "each refresh rotates the refresh token; the old one still works once more",
                     rotation["r1_new"] and rotation["r2_new"] and rotation["old_still_works"], json.dumps(rotation)))
    finally:
        http("DELETE", f"{MG}/me/calendars/{cal}", tok)

    with open(os.path.join(out, "listings.json"), "w") as f:
        json.dump(rounds, f, indent=1)
    with open(os.path.join(out, "table.tsv"), "w") as f:
        f.write("prediction\tclaim\theld\tdetail\n")
        for r in rows:
            f.write("\t".join(str(x) for x in r) + "\n")
    for r in rows:
        print("\t".join(str(x) for x in r))


if __name__ == "__main__":
    main()
