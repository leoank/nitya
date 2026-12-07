//! The Microsoft Graph calendar driver (ADR-0017, ADR-0019): one channel is one calendar
//! of a Microsoft 365 or Outlook.com account, its items one per single event, series
//! master and changed occurrence, kept as iCalendar with Graph's immutable id and ETag.
//!
//! Reading follows EXP-20261207-jkq0yd: `calendarView/delta` over a window from a year
//! back to two years ahead lists masters, exceptions, occurrences and single events,
//! ending in a delta link that is the channel's cursor with the day the window was set;
//! after 30 days the driver asks for a full sync, which sets the window again. Plain
//! occurrences are skipped. A cancelled occurrence is never reported itself, only its
//! master again, whose `cancelledOccurrences` give the EXDATEs; a master's ETag here also
//! counts them, so the engine does not skip a master whose cancellations changed. A 400
//! or 410 on a delta link asks for a full sync.
//!
//! Writing follows EXP-20261123-bhfzfs's contract: what Graph cannot hold (attendees,
//! which Graph would invite, by the owner's choice; RDATE, RANGE=THISANDFUTURE, rules its
//! patterns cannot express, more than one alarm, properties it has no field for) is
//! refused before it is queued. Updates carry `If-Match`; Graph ignores it on DELETE, so a
//! delete first reads the event and compares the ETag itself.
//!
//! The credential is `{"refresh_token", "calendar_id"}`, sealed under `tokens`; Microsoft
//! rotates the refresh token on each use, and the newest is reported by `rotated`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use nitya_ical::{Comp, escape, fold, param_value};
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::google::{Calendar, Http, When, form, message, minutes_trigger, str_of, trigger_minutes};
use crate::sync::{Change, Driver, DriverError, Page, PushError, Write};

pub const PROVIDER: &str = "microsoft";
pub const SCOPE: &str = "offline_access https://graph.microsoft.com/Calendars.ReadWrite";
const LOGIN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";
const API: &str = "https://graph.microsoft.com/v1.0";
/// Times in UTC (each event's zone is in `originalStartTimeZone`), plain-text bodies, ids
/// that survive moves between folders.
const PREFER: &str = "outlook.timezone=\"UTC\", outlook.body-content-type=\"text\", IdType=\"ImmutableId\"";
const WINDOW_BACK_DAYS: i64 = 365;
const WINDOW_AHEAD_DAYS: i64 = 730;
const REANCHOR_SECS: i64 = 30 * 86400;

pub struct Microsoft {
    client_id: String,
    http: Arc<dyn Http>,
    /// Access tokens by the refresh token a credential holds, with their expiry.
    access: Mutex<HashMap<String, (String, i64)>>,
    /// The newest refresh token Microsoft gave for the one a credential holds.
    newest: Mutex<HashMap<String, String>>,
}

struct Cred {
    refresh_token: String,
    calendar_id: String,
}

fn cred(b: &[u8]) -> Result<Cred, String> {
    let v: Value = serde_json::from_slice(b).map_err(|e| format!("the credential is not JSON: {e}"))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(|| format!("the credential has no {k}"));
    Ok(Cred { refresh_token: s("refresh_token")?, calendar_id: s("calendar_id")? })
}

/// The credential of one calendar's channel.
pub fn credential(refresh_token: &str, calendar_id: &str) -> Vec<u8> {
    json!({ "refresh_token": refresh_token, "calendar_id": calendar_id }).to_string().into_bytes()
}

fn url(path: &[&str], query: &[(&str, &str)]) -> String {
    let mut u = Url::parse(API).expect("the API's URL");
    u.path_segments_mut().expect("a base").extend(path);
    if !query.is_empty() {
        u.query_pairs_mut().extend_pairs(query);
    }
    u.to_string()
}

/// A stored ETag: Graph's, and for a master the number of its cancelled occurrences.
fn bare(etag: &str) -> &str {
    etag.rsplit_once(" #").map_or(etag, |(e, _)| e)
}

enum Fail {
    Auth(String),
    Status(u16, String),
    Net(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Fail::Auth(m) | Fail::Net(m) => f.write_str(m),
            Fail::Status(s, m) => write!(f, "Microsoft answered {s}: {m}"),
        }
    }
}

impl From<Fail> for DriverError {
    fn from(f: Fail) -> DriverError {
        match f {
            Fail::Auth(m) => DriverError::Auth(m),
            Fail::Status(s, m) => DriverError::Transient(format!("Microsoft answered {s}: {m}")),
            Fail::Net(m) => DriverError::Transient(m),
        }
    }
}

impl From<Fail> for PushError {
    fn from(f: Fail) -> PushError {
        match f {
            Fail::Auth(m) => PushError::Auth(m),
            Fail::Status(412, _) => PushError::Conflict(CHANGED.into()),
            Fail::Status(s @ (400 | 403 | 404), m) => PushError::Refused(format!("Microsoft refused it ({s}): {m}")),
            Fail::Status(s, m) => PushError::Transient(format!("Microsoft answered {s}: {m}")),
            Fail::Net(m) => PushError::Transient(m),
        }
    }
}

const CHANGED: &str = "changed at Microsoft since this device read it: sync, then edit again";

impl Microsoft {
    pub fn new(client_id: String, http: Arc<dyn Http>) -> Microsoft {
        Microsoft { client_id, http, access: Mutex::new(HashMap::new()), newest: Mutex::new(HashMap::new()) }
    }

    /// The sign-in page's URL for a loopback redirect with PKCE; the app registration
    /// takes `http://localhost` on any port.
    pub fn auth_url(&self, redirect_uri: &str, code_challenge: &str, state: &str) -> String {
        let mut u = Url::parse(&format!("{LOGIN}/authorize")).expect("the login URL");
        u.query_pairs_mut().extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("response_type", "code"),
            ("response_mode", "query"),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPE),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("prompt", "select_account"),
        ]);
        u.to_string()
    }

    /// Trades the sign-in's code for a refresh token. A public client: no secret.
    pub async fn exchange(&self, code: &str, verifier: &str, redirect_uri: &str) -> Result<String> {
        let body = form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &self.client_id),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPE),
        ]);
        let (status, b) = self.http.send("POST", &format!("{LOGIN}/token"), vec![], Some(("application/x-www-form-urlencoded", body))).await.map_err(|e| anyhow!(e))?;
        if status != 200 {
            bail!("Microsoft refused the sign-in ({status}): {}", message(&b));
        }
        let v: Value = serde_json::from_str(&b)?;
        let refresh = v.get("refresh_token").and_then(Value::as_str).context("Microsoft gave no refresh token")?;
        if let (Some(a), Some(e)) = (v.get("access_token").and_then(Value::as_str), v.get("expires_in").and_then(Value::as_i64)) {
            self.access.lock().expect("not poisoned").insert(refresh.to_string(), (a.to_string(), nitya_device::now() + e));
        }
        Ok(refresh.to_string())
    }

    /// The calendars the signed-in account has.
    pub async fn calendars(&self, refresh_token: &str) -> Result<Vec<Calendar>> {
        let mut out = Vec::new();
        let mut next = Some(url(&["me", "calendars"], &[("$select", "id,name,isDefaultCalendar,canEdit"), ("$top", "100")]));
        while let Some(u) = next {
            let v = self.call(refresh_token, "GET", &u, None, None).await.map_err(|f| anyhow!(f.to_string()))?;
            for c in v.get("value").and_then(Value::as_array).into_iter().flatten() {
                out.push(Calendar {
                    id: str_of(c, "id"),
                    summary: str_of(c, "name"),
                    primary: c.get("isDefaultCalendar").and_then(Value::as_bool).unwrap_or(false),
                    role: (if c.get("canEdit").and_then(Value::as_bool).unwrap_or(false) { "editor" } else { "reader" }).into(),
                });
            }
            next = v.get("@odata.nextLink").and_then(Value::as_str).map(str::to_string);
        }
        Ok(out)
    }

    async fn token(&self, refresh: &str) -> Result<String, Fail> {
        let now = nitya_device::now();
        if let Some((a, exp)) = self.access.lock().expect("not poisoned").get(refresh)
            && *exp > now + 60
        {
            return Ok(a.clone());
        }
        let current = self.newest.lock().expect("not poisoned").get(refresh).cloned().unwrap_or_else(|| refresh.to_string());
        let body = form(&[("grant_type", "refresh_token"), ("client_id", &self.client_id), ("refresh_token", &current), ("scope", SCOPE)]);
        let (status, b) = self.http.send("POST", &format!("{LOGIN}/token"), vec![], Some(("application/x-www-form-urlencoded", body))).await.map_err(Fail::Net)?;
        if status == 400 || status == 401 {
            return Err(Fail::Auth(format!("Microsoft refused the sign-in: {}; sign the account in again", message(&b))));
        }
        if status != 200 {
            return Err(Fail::Status(status, message(&b)));
        }
        let v: Value = serde_json::from_str(&b).map_err(|e| Fail::Net(e.to_string()))?;
        let a = v.get("access_token").and_then(Value::as_str).ok_or_else(|| Fail::Net("no access token".into()))?.to_string();
        if let Some(r) = v.get("refresh_token").and_then(Value::as_str).filter(|r| *r != refresh) {
            self.newest.lock().expect("not poisoned").insert(refresh.to_string(), r.to_string());
        }
        let exp = now + v.get("expires_in").and_then(Value::as_i64).unwrap_or(3600);
        self.access.lock().expect("not poisoned").insert(refresh.to_string(), (a.clone(), exp));
        Ok(a)
    }

    /// One API call; 204 is `null`. A 401 forgets the access token and is transient.
    async fn call(&self, refresh: &str, method: &str, u: &str, if_match: Option<&str>, body: Option<&Value>) -> Result<Value, Fail> {
        let tok = self.token(refresh).await?;
        let mut h = vec![("authorization", format!("Bearer {tok}")), ("prefer", PREFER.to_string())];
        if let Some(e) = if_match {
            h.push(("if-match", e.to_string()));
        }
        let (status, b) = self.http.send(method, u, h, body.map(|v| ("application/json", v.to_string()))).await.map_err(Fail::Net)?;
        if status == 401 {
            self.access.lock().expect("not poisoned").remove(refresh);
        }
        if !(200..300).contains(&status) {
            return Err(Fail::Status(status, message(&b)));
        }
        if b.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&b).map_err(|e| Fail::Net(format!("Microsoft's answer is not JSON: {e}")))
    }

    /// What the delta and a plain GET leave out: a master's cancelled occurrences, an
    /// exception's original start.
    async fn complete(&self, refresh: &str, mut e: Value) -> Result<Value, Fail> {
        let select = match str_of(&e, "type").as_str() {
            "seriesMaster" => "cancelledOccurrences",
            "exception" => "originalStart,originalStartTimeZone",
            _ => return Ok(e),
        };
        let more = self.call(refresh, "GET", &url(&["me", "events", &str_of(&e, "id")], &[("$select", select)]), None, None).await?;
        if let (Some(o), Some(m)) = (e.as_object_mut(), more.as_object()) {
            for k in select.split(',') {
                if let Some(v) = m.get(k) {
                    o.insert(k.into(), v.clone());
                }
            }
        }
        Ok(e)
    }

    /// The event `id` as it is now, as a change.
    async fn read_back(&self, refresh: &str, id: &str) -> Result<Change, PushError> {
        let e = self.call(refresh, "GET", &url(&["me", "events", id], &[]), None, None).await?;
        let e = self.complete(refresh, e).await?;
        upsert(&e).map_err(PushError::Transient)
    }

    /// The instance of series `master` whose original start is `at`.
    async fn instance_at(&self, refresh: &str, master: &str, at: &When, zone: &str) -> Result<Option<Value>, Fail> {
        let t = at.instant().map_err(Fail::Net)?;
        let (lo, hi) = ((t - Duration::days(2)).format("%Y-%m-%dT%H:%M:%SZ").to_string(), (t + Duration::days(2)).format("%Y-%m-%dT%H:%M:%SZ").to_string());
        let q = [("startDateTime", lo.as_str()), ("endDateTime", hi.as_str()), ("$select", "id,type,originalStart")];
        let v = self.call(refresh, "GET", &url(&["me", "events", master, "instances"], &q), None, None).await?;
        Ok(v.get("value").and_then(Value::as_array).and_then(|a| {
            a.iter()
                .find(|i| {
                    let Some(o) = i.get("originalStart").and_then(Value::as_str).and_then(|s| DateTime::parse_from_rfc3339(s).ok()) else { return false };
                    match at {
                        When::Date(d) => zone.parse::<Tz>().map(|z| o.with_timezone(&z).date_naive()).unwrap_or(o.date_naive()) == *d,
                        _ => o.with_timezone(&Utc) == t,
                    }
                })
                .cloned()
        }))
    }

    /// Cancels the occurrences of `master` an EXDATE names that are still there.
    async fn apply_exdates(&self, refresh: &str, master: &str, exdates: &[When], zone: &str) -> Result<(), Fail> {
        for x in exdates {
            if let Some(i) = self.instance_at(refresh, master, x, zone).await? {
                match self.call(refresh, "DELETE", &url(&["me", "events", &str_of(&i, "id")], &[]), None, None).await {
                    Ok(_) | Err(Fail::Status(404, _)) => {}
                    Err(f) => return Err(f),
                }
            }
        }
        Ok(())
    }

    /// Deletes `id` if it is still what the device read; Graph ignores `If-Match` on
    /// DELETE (EXP-20261207-jkq0yd), so the ETag is compared here first.
    async fn delete_checked(&self, refresh: &str, id: &str, base: Option<&str>, override_ok: bool) -> Result<Change, PushError> {
        let cur = match self.call(refresh, "GET", &url(&["me", "events", id], &[("$select", "id,type")]), None, None).await {
            Ok(v) => v,
            Err(Fail::Status(404, _)) => return Ok(Change::Delete { id: id.into() }),
            Err(f) => return Err(f.into()),
        };
        if !override_ok && str_of(&cur, "type") == "exception" {
            return Err(PushError::Refused("Microsoft cannot put a changed occurrence back as it was: edit it back, or cancel it with STATUS:CANCELLED".into()));
        }
        if let Some(b) = base
            && bare(b) != str_of(&cur, "@odata.etag")
        {
            return Err(PushError::Conflict(CHANGED.into()));
        }
        match self.call(refresh, "DELETE", &url(&["me", "events", id], &[]), None, None).await {
            Ok(_) | Err(Fail::Status(404, _)) => Ok(Change::Delete { id: id.into() }),
            Err(f) => Err(f.into()),
        }
    }

    /// The series master of `uid` in the channel's calendar. A listing leaves out `uid`
    /// even when asked for it; a master's `iCalUId` is the same (checked 2026-12-07).
    async fn master_of(&self, c: &Cred, uid: &str) -> Result<Value, PushError> {
        let mut next = Some(url(&["me", "calendars", &c.calendar_id, "events"], &[("$select", "id,iCalUId,type,recurrence,originalStartTimeZone"), ("$top", "100")]));
        while let Some(u) = next {
            let v = self.call(&c.refresh_token, "GET", &u, None, None).await?;
            if let Some(m) = v.get("value").and_then(Value::as_array).and_then(|a| a.iter().find(|e| str_of(e, "iCalUId") == uid && str_of(e, "type") == "seriesMaster")) {
                return Ok(m.clone());
            }
            next = v.get("@odata.nextLink").and_then(Value::as_str).map(str::to_string);
        }
        Err(PushError::Refused(format!("no series with UID {uid} in this calendar to change an occurrence of")))
    }
}

/// The series' zone of a Graph master: its recurrence's, else its start's.
fn series_zone(m: &Value) -> String {
    let z = m.pointer("/recurrence/range/recurrenceTimeZone").and_then(Value::as_str).or(m.get("originalStartTimeZone").and_then(Value::as_str)).unwrap_or("UTC");
    iana(z).unwrap_or("UTC").to_string()
}

/// The cursor: Graph's next or delta link, and when the window was set (Unix seconds).
fn cursor_of(link: &str, anchor: i64) -> Vec<u8> {
    json!({ "link": link, "anchor": anchor }).to_string().into_bytes()
}

#[tonic::async_trait]
impl Driver for Microsoft {
    async fn fetch(&self, credential: &[u8], cursor: Option<&[u8]>) -> Result<Page, DriverError> {
        let c = cred(credential).map_err(DriverError::Auth)?;
        let now = nitya_device::now();
        let cur: Option<(String, i64)> = cursor.and_then(|b| serde_json::from_slice::<Value>(b).ok()).and_then(|v| Some((v.get("link")?.as_str()?.to_string(), v.get("anchor")?.as_i64()?)));
        let (link, anchor) = match cur {
            // the window moves on with a full sync
            Some((_, anchor)) if now - anchor > REANCHOR_SECS => return Err(DriverError::CursorExpired),
            Some(k) => k,
            None => {
                let day = |d: i64| (Utc::now() + Duration::days(d)).format("%Y-%m-%dT00:00:00Z").to_string();
                let (lo, hi) = (day(-WINDOW_BACK_DAYS), day(WINDOW_AHEAD_DAYS));
                (url(&["me", "calendars", &c.calendar_id, "calendarView", "delta"], &[("startDateTime", &lo), ("endDateTime", &hi)]), now)
            }
        };
        let v = match self.call(&c.refresh_token, "GET", &link, None, None).await {
            Ok(v) => v,
            // a delta link Graph no longer takes (EXP-20261207-jkq0yd: 400 for a garbled one)
            Err(Fail::Status(400 | 410, _)) if cursor.is_some() => return Err(DriverError::CursorExpired),
            Err(f) => return Err(f.into()),
        };
        let mut changes = Vec::new();
        for e in v.get("value").and_then(Value::as_array).into_iter().flatten() {
            let id = str_of(e, "id");
            if e.get("@removed").is_some() {
                changes.push(Change::Delete { id });
                continue;
            }
            if str_of(e, "type") == "occurrence" {
                continue;
            }
            let e = self.complete(&c.refresh_token, e.clone()).await?;
            changes.push(upsert(&e).map_err(DriverError::Transient)?);
        }
        let (next, more) = match (v.get("@odata.nextLink").and_then(Value::as_str), v.get("@odata.deltaLink").and_then(Value::as_str)) {
            (Some(n), _) => (n, true),
            (None, Some(d)) => (d, false),
            (None, None) => return Err(DriverError::Transient("Microsoft ended a delta page without a link".into())),
        };
        Ok(Page { changes, cursor: Some(cursor_of(next, anchor)), more, credential: None })
    }

    async fn push(&self, credential: &[u8], w: &Write) -> Result<Change, PushError> {
        let c = cred(credential).map_err(PushError::Auth)?;
        let rt = &c.refresh_token;
        let Some(data) = &w.data else {
            let id = w.provider_id.as_deref().ok_or_else(|| PushError::Refused("a delete names its item".into()))?;
            return self.delete_checked(rt, id, w.base_etag.as_deref(), false).await;
        };
        let text = std::str::from_utf8(data).map_err(|_| PushError::Refused("not UTF-8".into()))?;
        let m = from_ical(text).map_err(PushError::Refused)?;
        match (&w.provider_id, &m.recurrence_id) {
            (Some(id), _) if m.cancelled => self.delete_checked(rt, id, w.base_etag.as_deref(), true).await,
            (Some(id), _) => {
                let mut body = m.body.clone();
                let o = body.as_object_mut().expect("an object");
                let cur = self.call(rt, "GET", &url(&["me", "events", id], &[("$select", "body,recurrence")]), None, None).await?;
                // The body only when it changed (see `from_ical`); cleared when it went.
                let had = cur.pointer("/body/content").and_then(Value::as_str).unwrap_or("").trim().to_string();
                match o.get("body").and_then(|b| b.get("content")).and_then(Value::as_str).map(str::trim) {
                    Some(new) if new == had => {
                        o.remove("body");
                    }
                    None if !had.is_empty() => {
                        o.insert("body".into(), json!({ "contentType": "text", "content": "" }));
                    }
                    _ => {}
                }
                // Patching a master's recurrence drops its changed occurrences: only when
                // the rule itself changed.
                if let Some(new) = o.get("recurrence").cloned()
                    && (cur.get("recurrence") == Some(&new) || cur.get("recurrence").map(same_rule(&new)).unwrap_or(false))
                {
                    o.remove("recurrence");
                }
                self.call(rt, "PATCH", &url(&["me", "events", id], &[]), w.base_etag.as_deref().map(bare), Some(&body)).await?;
                self.apply_exdates(rt, id, &m.exdates, &m.zone).await?;
                self.read_back(rt, id).await
            }
            (None, Some(rid)) => {
                let uid = m.uid.clone().ok_or_else(|| PushError::Refused("a changed occurrence needs its series' UID".into()))?;
                let master = self.master_of(&c, &uid).await?;
                let inst = self
                    .instance_at(rt, &str_of(&master, "id"), rid, &series_zone(&master))
                    .await?
                    .ok_or_else(|| PushError::Refused("the series has no occurrence at that RECURRENCE-ID".into()))?;
                let iid = str_of(&inst, "id");
                if m.cancelled {
                    return self.delete_checked(rt, &iid, None, true).await;
                }
                self.call(rt, "PATCH", &url(&["me", "events", &iid], &[]), None, Some(&m.body)).await?;
                self.read_back(rt, &iid).await
            }
            (None, None) if m.cancelled => Err(PushError::Refused("STATUS:CANCELLED: Microsoft keeps no cancelled event; delete it instead".into())),
            (None, None) => {
                let got = self.call(rt, "POST", &url(&["me", "calendars", &c.calendar_id, "events"], &[]), None, Some(&m.body)).await?;
                let id = str_of(&got, "id");
                self.apply_exdates(rt, &id, &m.exdates, &m.zone).await?;
                self.read_back(rt, &id).await
            }
        }
    }

    fn check(&self, data: &[u8]) -> Result<(), String> {
        from_ical(std::str::from_utf8(data).map_err(|_| "not UTF-8".to_string())?).map(|_| ())
    }

    fn rotated(&self, credential: &[u8]) -> Option<Vec<u8>> {
        let c = cred(credential).ok()?;
        let new = self.newest.lock().expect("not poisoned").get(&c.refresh_token).cloned()?;
        Some(self::credential(&new, &c.calendar_id))
    }
}

/// Whether two Graph recurrences generate the same RRULE.
fn same_rule(new: &Value) -> impl Fn(&Value) -> bool + '_ {
    move |cur: &Value| {
        let start = When::Date(NaiveDate::from_ymd_opt(2000, 1, 1).expect("a date"));
        matches!((rrule(cur, &start, "UTC"), rrule(new, &start, "UTC")), (Ok(a), Ok(b)) if a == b)
    }
}

// ------------------------------------------------------------------ zones

/// Windows zone names Graph may answer with, as IANA zones (CLDR's windowsZones, the
/// territory-wide "001" entries).
const WINDOWS: &[(&str, &str)] = &[
    ("Dateline Standard Time", "Etc/GMT+12"),
    ("UTC-11", "Etc/GMT+11"),
    ("Aleutian Standard Time", "America/Adak"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("Marquesas Standard Time", "Pacific/Marquesas"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("UTC-09", "Etc/GMT+9"),
    ("Pacific Standard Time (Mexico)", "America/Tijuana"),
    ("UTC-08", "Etc/GMT+8"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Mountain Standard Time (Mexico)", "America/Mazatlan"),
    ("Mountain Standard Time", "America/Denver"),
    ("Yukon Standard Time", "America/Whitehorse"),
    ("Central America Standard Time", "America/Guatemala"),
    ("Central Standard Time", "America/Chicago"),
    ("Easter Island Standard Time", "Pacific/Easter"),
    ("Central Standard Time (Mexico)", "America/Mexico_City"),
    ("Canada Central Standard Time", "America/Regina"),
    ("SA Pacific Standard Time", "America/Bogota"),
    ("Eastern Standard Time (Mexico)", "America/Cancun"),
    ("Eastern Standard Time", "America/New_York"),
    ("Haiti Standard Time", "America/Port-au-Prince"),
    ("Cuba Standard Time", "America/Havana"),
    ("US Eastern Standard Time", "America/Indiana/Indianapolis"),
    ("Turks And Caicos Standard Time", "America/Grand_Turk"),
    ("Paraguay Standard Time", "America/Asuncion"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Venezuela Standard Time", "America/Caracas"),
    ("Central Brazilian Standard Time", "America/Cuiaba"),
    ("SA Western Standard Time", "America/La_Paz"),
    ("Pacific SA Standard Time", "America/Santiago"),
    ("Newfoundland Standard Time", "America/St_Johns"),
    ("Tocantins Standard Time", "America/Araguaina"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("SA Eastern Standard Time", "America/Cayenne"),
    ("Argentina Standard Time", "America/Argentina/Buenos_Aires"),
    ("Greenland Standard Time", "America/Nuuk"),
    ("Montevideo Standard Time", "America/Montevideo"),
    ("Magallanes Standard Time", "America/Punta_Arenas"),
    ("Saint Pierre Standard Time", "America/Miquelon"),
    ("Bahia Standard Time", "America/Bahia"),
    ("UTC-02", "Etc/GMT+2"),
    ("Azores Standard Time", "Atlantic/Azores"),
    ("Cape Verde Standard Time", "Atlantic/Cape_Verde"),
    ("UTC", "UTC"),
    ("tzone://Microsoft/Utc", "UTC"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("Sao Tome Standard Time", "Africa/Sao_Tome"),
    ("Morocco Standard Time", "Africa/Casablanca"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("W. Central Africa Standard Time", "Africa/Lagos"),
    ("Jordan Standard Time", "Asia/Amman"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("Middle East Standard Time", "Asia/Beirut"),
    ("Egypt Standard Time", "Africa/Cairo"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("Syria Standard Time", "Asia/Damascus"),
    ("West Bank Standard Time", "Asia/Hebron"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
    ("FLE Standard Time", "Europe/Kyiv"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("South Sudan Standard Time", "Africa/Juba"),
    ("Kaliningrad Standard Time", "Europe/Kaliningrad"),
    ("Sudan Standard Time", "Africa/Khartoum"),
    ("Libya Standard Time", "Africa/Tripoli"),
    ("Namibia Standard Time", "Africa/Windhoek"),
    ("Arabic Standard Time", "Asia/Baghdad"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Arab Standard Time", "Asia/Riyadh"),
    ("Belarus Standard Time", "Europe/Minsk"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("E. Africa Standard Time", "Africa/Nairobi"),
    ("Volgograd Standard Time", "Europe/Volgograd"),
    ("Iran Standard Time", "Asia/Tehran"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Astrakhan Standard Time", "Europe/Astrakhan"),
    ("Azerbaijan Standard Time", "Asia/Baku"),
    ("Russia Time Zone 3", "Europe/Samara"),
    ("Mauritius Standard Time", "Indian/Mauritius"),
    ("Saratov Standard Time", "Europe/Saratov"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Caucasus Standard Time", "Asia/Yerevan"),
    ("Afghanistan Standard Time", "Asia/Kabul"),
    ("West Asia Standard Time", "Asia/Tashkent"),
    ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
    ("Pakistan Standard Time", "Asia/Karachi"),
    ("Qyzylorda Standard Time", "Asia/Qyzylorda"),
    ("India Standard Time", "Asia/Kolkata"),
    ("Sri Lanka Standard Time", "Asia/Colombo"),
    ("Nepal Standard Time", "Asia/Kathmandu"),
    ("Central Asia Standard Time", "Asia/Almaty"),
    ("Bangladesh Standard Time", "Asia/Dhaka"),
    ("Omsk Standard Time", "Asia/Omsk"),
    ("Myanmar Standard Time", "Asia/Yangon"),
    ("SE Asia Standard Time", "Asia/Bangkok"),
    ("Altai Standard Time", "Asia/Barnaul"),
    ("W. Mongolia Standard Time", "Asia/Hovd"),
    ("North Asia Standard Time", "Asia/Krasnoyarsk"),
    ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
    ("Tomsk Standard Time", "Asia/Tomsk"),
    ("China Standard Time", "Asia/Shanghai"),
    ("North Asia East Standard Time", "Asia/Irkutsk"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("Taipei Standard Time", "Asia/Taipei"),
    ("Ulaanbaatar Standard Time", "Asia/Ulaanbaatar"),
    ("Aus Central W. Standard Time", "Australia/Eucla"),
    ("Transbaikal Standard Time", "Asia/Chita"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("North Korea Standard Time", "Asia/Pyongyang"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("Yakutsk Standard Time", "Asia/Yakutsk"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("AUS Central Standard Time", "Australia/Darwin"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("West Pacific Standard Time", "Pacific/Port_Moresby"),
    ("Tasmania Standard Time", "Australia/Hobart"),
    ("Vladivostok Standard Time", "Asia/Vladivostok"),
    ("Lord Howe Standard Time", "Australia/Lord_Howe"),
    ("Bougainville Standard Time", "Pacific/Bougainville"),
    ("Russia Time Zone 10", "Asia/Srednekolymsk"),
    ("Magadan Standard Time", "Asia/Magadan"),
    ("Norfolk Standard Time", "Pacific/Norfolk"),
    ("Sakhalin Standard Time", "Asia/Sakhalin"),
    ("Central Pacific Standard Time", "Pacific/Guadalcanal"),
    ("Russia Time Zone 11", "Asia/Kamchatka"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    ("UTC+12", "Etc/GMT-12"),
    ("Fiji Standard Time", "Pacific/Fiji"),
    ("Chatham Islands Standard Time", "Pacific/Chatham"),
    ("UTC+13", "Etc/GMT-13"),
    ("Tonga Standard Time", "Pacific/Tongatapu"),
    ("Samoa Standard Time", "Pacific/Apia"),
    ("Line Islands Standard Time", "Pacific/Kiritimati"),
];

/// A zone Graph named, as an IANA zone: as it is when it is one, else from Windows'.
fn iana(z: &str) -> Option<&str> {
    if z.parse::<Tz>().is_ok() {
        return Some(z);
    }
    WINDOWS.iter().find(|(w, _)| *w == z).map(|(_, i)| *i)
}

/// A Graph `{dateTime, timeZone}` as an instant.
fn m_instant(t: &Value) -> Result<DateTime<Utc>, String> {
    let s = t.get("dateTime").and_then(Value::as_str).ok_or("a time without dateTime")?;
    let local = NaiveDateTime::parse_from_str(s.get(..19).unwrap_or(s), "%Y-%m-%dT%H:%M:%S").map_err(|e| format!("{s}: {e}"))?;
    match t.get("timeZone").and_then(Value::as_str).and_then(iana).and_then(|z| z.parse::<Tz>().ok()) {
        Some(z) if z != Tz::UTC => z.from_local_datetime(&local).earliest().map(|x| x.with_timezone(&Utc)).ok_or_else(|| format!("{s} does not exist in {z}")),
        _ => Ok(Utc.from_utc_datetime(&local)),
    }
}

/// An instant as a DTSTART-like value in `zone` (UTC when it is none or UTC).
fn zoned(t: DateTime<Utc>, zone: Option<&str>) -> When {
    match zone.filter(|z| *z != "UTC" && *z != "Etc/UTC").and_then(|z| z.parse::<Tz>().ok().map(|tz| (z, tz))) {
        Some((z, tz)) => When::Zoned(t.with_timezone(&tz).naive_local(), z.to_string()),
        None => When::Utc(t),
    }
}

/// A value for Graph: `{dateTime, timeZone}` (an all-day date at midnight).
fn m_time(w: &When) -> Value {
    match w {
        When::Date(d) => json!({ "dateTime": format!("{}T00:00:00", d.format("%Y-%m-%d")), "timeZone": "UTC" }),
        When::Utc(t) => json!({ "dateTime": t.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC" }),
        When::Zoned(t, z) => json!({ "dateTime": t.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": z }),
    }
}

// ------------------------------------------------------------------ recurrence

const DAYS: [(&str, &str); 7] = [("MO", "monday"), ("TU", "tuesday"), ("WE", "wednesday"), ("TH", "thursday"), ("FR", "friday"), ("SA", "saturday"), ("SU", "sunday")];
const INDEX: [(i64, &str); 5] = [(1, "first"), (2, "second"), (3, "third"), (4, "fourth"), (-1, "last")];

fn day_name(ical: &str) -> Option<&'static str> {
    DAYS.iter().find(|(i, _)| *i == ical).map(|(_, g)| *g)
}

fn day_code(graph: &str) -> Option<&'static str> {
    DAYS.iter().find(|(_, g)| *g == graph).map(|(i, _)| *i)
}

/// The local date and zone a series starts on.
fn start_of(start: &When) -> (NaiveDate, String) {
    match start {
        When::Date(d) => (*d, "UTC".into()),
        When::Utc(t) => (t.date_naive(), "UTC".into()),
        When::Zoned(t, z) => (t.date(), z.clone()),
    }
}

/// An RRULE as Graph's `patternedRecurrence`, or why Graph cannot hold it.
fn m_recurrence(rule: &str, start: &When) -> Result<Value, String> {
    let r: HashMap<String, String> = rule.split(';').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_ascii_uppercase(), v.to_string())).collect();
    if let Some(k) = r.keys().find(|k| !matches!(k.as_str(), "FREQ" | "INTERVAL" | "COUNT" | "UNTIL" | "BYDAY" | "BYMONTHDAY" | "BYMONTH" | "BYSETPOS" | "WKST")) {
        return Err(format!("RRULE {k}: Microsoft's recurrence patterns cannot express it"));
    }
    let (d0, zone) = start_of(start);
    let interval: i64 = r.get("INTERVAL").map_or(Ok(1), |v| v.parse()).map_err(|_| "RRULE INTERVAL is not a number")?;
    let mut days = Vec::new();
    for d in r.get("BYDAY").map(String::as_str).unwrap_or("").split(',').filter(|d| !d.is_empty()) {
        let split = d.len() - 2;
        let n: Option<i64> = if split == 0 { None } else { Some(d[..split].trim_start_matches('+').parse().map_err(|_| format!("RRULE BYDAY {d}"))?) };
        days.push((n, day_name(&d[split..]).ok_or_else(|| format!("RRULE BYDAY {d}"))?));
    }
    let index = |n: i64| INDEX.iter().find(|(i, _)| *i == n).map(|(_, s)| *s).ok_or_else(|| format!("RRULE: Microsoft has no {n}th occurrence of a day, only first to fourth and last"));
    let all_days = |v: &[(Option<i64>, &str)]| -> Vec<Value> { v.iter().map(|(_, d)| Value::from(*d)).collect() };
    let pos = r.get("BYSETPOS");
    let weekday = d0.weekday().to_string().to_ascii_lowercase();
    let full_day = |s: &str| DAYS.iter().find(|(_, g)| g.starts_with(&s[..3])).map(|(_, g)| *g).unwrap_or("monday");
    let mut p = Map::new();
    p.insert("interval".into(), interval.into());
    match r.get("FREQ").map(String::as_str) {
        Some("DAILY") if days.is_empty() && pos.is_none() => {
            p.insert("type".into(), "daily".into());
        }
        Some("WEEKLY") if pos.is_none() && days.iter().all(|(n, _)| n.is_none()) => {
            p.insert("type".into(), "weekly".into());
            p.insert("daysOfWeek".into(), if days.is_empty() { json!([full_day(&weekday)]) } else { all_days(&days).into() });
            p.insert("firstDayOfWeek".into(), day_name(r.get("WKST").map_or("MO", String::as_str)).unwrap_or("monday").into());
        }
        Some("MONTHLY") if days.is_empty() && pos.is_none() => {
            let dom: i64 = r.get("BYMONTHDAY").map_or(Ok(d0.day() as i64), |v| v.parse()).map_err(|_| "RRULE BYMONTHDAY")?;
            if dom < 1 {
                return Err("RRULE BYMONTHDAY counted from the month's end: Microsoft cannot express it".into());
            }
            p.insert("type".into(), "absoluteMonthly".into());
            p.insert("dayOfMonth".into(), dom.into());
        }
        Some("MONTHLY") if !r.contains_key("BYMONTHDAY") => {
            let n = match (pos, days.as_slice()) {
                (Some(s), ds) if ds.iter().all(|(n, _)| n.is_none()) => s.parse::<i64>().map_err(|_| "RRULE BYSETPOS")?,
                (None, [(Some(n), _)]) => *n,
                _ => return Err(format!("RRULE {rule}: Microsoft cannot express this monthly rule")),
            };
            p.insert("type".into(), "relativeMonthly".into());
            p.insert("index".into(), index(n)?.into());
            p.insert("daysOfWeek".into(), all_days(&days).into());
        }
        Some("YEARLY") if days.is_empty() && pos.is_none() => {
            p.insert("type".into(), "absoluteYearly".into());
            p.insert("month".into(), r.get("BYMONTH").map_or(Ok(d0.month() as i64), |v| v.parse()).map_err(|_| "RRULE BYMONTH")?.into());
            p.insert("dayOfMonth".into(), r.get("BYMONTHDAY").map_or(Ok(d0.day() as i64), |v| v.parse()).map_err(|_| "RRULE BYMONTHDAY")?.into());
        }
        Some("YEARLY") if pos.is_none() && matches!(days.as_slice(), [(Some(_), _)]) && !r.contains_key("BYMONTHDAY") => {
            p.insert("type".into(), "relativeYearly".into());
            p.insert("index".into(), index(days[0].0.expect("an ordinal"))?.into());
            p.insert("daysOfWeek".into(), all_days(&days).into());
            p.insert("month".into(), r.get("BYMONTH").map_or(Ok(d0.month() as i64), |v| v.parse()).map_err(|_| "RRULE BYMONTH")?.into());
        }
        _ => return Err(format!("RRULE {rule}: Microsoft's recurrence patterns cannot express it")),
    }
    let mut rng = json!({ "startDate": d0.format("%Y-%m-%d").to_string(), "recurrenceTimeZone": zone });
    if let Some(n) = r.get("COUNT") {
        rng["type"] = "numbered".into();
        rng["numberOfOccurrences"] = n.parse::<i64>().map_err(|_| "RRULE COUNT")?.into();
    } else if let Some(u) = r.get("UNTIL") {
        let last = match u.strip_suffix('Z') {
            Some(x) => {
                let t = Utc.from_utc_datetime(&NaiveDateTime::parse_from_str(x, "%Y%m%dT%H%M%S").map_err(|_| format!("RRULE UNTIL {u}"))?);
                zone.parse::<Tz>().map(|z| t.with_timezone(&z).date_naive()).unwrap_or(t.date_naive())
            }
            None if u.len() == 8 => NaiveDate::parse_from_str(u, "%Y%m%d").map_err(|_| format!("RRULE UNTIL {u}"))?,
            None => NaiveDateTime::parse_from_str(u, "%Y%m%dT%H%M%S").map_err(|_| format!("RRULE UNTIL {u}"))?.date(),
        };
        rng["type"] = "endDate".into();
        rng["endDate"] = last.format("%Y-%m-%d").to_string().into();
    } else {
        rng["type"] = "noEnd".into();
    }
    Ok(json!({ "pattern": p, "range": rng }))
}

/// Graph's `patternedRecurrence` as an RRULE line, for a series starting at `start` in
/// `zone`.
fn rrule(rec: &Value, start: &When, zone: &str) -> Result<String, String> {
    let p = rec.get("pattern").ok_or("a recurrence without a pattern")?;
    let r = rec.get("range").ok_or("a recurrence without a range")?;
    let days = || -> Result<Vec<&str>, String> {
        p.get("daysOfWeek").and_then(Value::as_array).into_iter().flatten().map(|d| d.as_str().and_then(day_code).ok_or_else(|| format!("day {d}"))).collect()
    };
    let idx = |s: &str| INDEX.iter().find(|(_, n)| *n == s).map(|(i, _)| *i).ok_or_else(|| format!("index {s}"));
    let mut parts: Vec<String> = Vec::new();
    let interval = p.get("interval").and_then(Value::as_i64).unwrap_or(1);
    match str_of(p, "type").as_str() {
        "daily" => parts.push("FREQ=DAILY".into()),
        "weekly" => {
            parts.push("FREQ=WEEKLY".into());
            if interval != 1 {
                parts.push(format!("WKST={}", p.get("firstDayOfWeek").and_then(Value::as_str).and_then(day_code).unwrap_or("SU")));
            }
            parts.push(format!("BYDAY={}", days()?.join(",")));
        }
        "absoluteMonthly" => parts.extend(["FREQ=MONTHLY".into(), format!("BYMONTHDAY={}", p.get("dayOfMonth").and_then(Value::as_i64).unwrap_or(1))]),
        "relativeMonthly" => {
            parts.push("FREQ=MONTHLY".into());
            let (ds, i) = (days()?, idx(&str_of(p, "index"))?);
            if ds.len() == 1 {
                parts.push(format!("BYDAY={i}{}", ds[0]));
            } else {
                parts.extend([format!("BYDAY={}", ds.join(",")), format!("BYSETPOS={i}")]);
            }
        }
        "absoluteYearly" => parts.extend([
            "FREQ=YEARLY".into(),
            format!("BYMONTH={}", p.get("month").and_then(Value::as_i64).unwrap_or(1)),
            format!("BYMONTHDAY={}", p.get("dayOfMonth").and_then(Value::as_i64).unwrap_or(1)),
        ]),
        "relativeYearly" => {
            let (ds, i) = (days()?, idx(&str_of(p, "index"))?);
            parts.extend(["FREQ=YEARLY".into(), format!("BYMONTH={}", p.get("month").and_then(Value::as_i64).unwrap_or(1)), format!("BYDAY={i}{}", ds.first().ok_or("no day")?)]);
        }
        t => return Err(format!("a recurrence of type {t}")),
    }
    if interval != 1 {
        parts.insert(1, format!("INTERVAL={interval}"));
    }
    match str_of(r, "type").as_str() {
        "numbered" => parts.push(format!("COUNT={}", r.get("numberOfOccurrences").and_then(Value::as_i64).unwrap_or(1))),
        "endDate" => {
            let end = NaiveDate::parse_from_str(&str_of(r, "endDate"), "%Y-%m-%d").map_err(|e| format!("endDate: {e}"))?;
            match start {
                When::Date(_) => parts.push(format!("UNTIL={}", end.format("%Y%m%d"))),
                _ => {
                    let local = end.and_time(NaiveTime::from_hms_opt(23, 59, 59).expect("a time"));
                    let t = zone.parse::<Tz>().ok().and_then(|z| z.from_local_datetime(&local).earliest()).map(|x| x.with_timezone(&Utc)).unwrap_or_else(|| Utc.from_utc_datetime(&local));
                    parts.push(format!("UNTIL={}", t.format("%Y%m%dT%H%M%SZ")));
                }
            }
        }
        _ => {}
    }
    Ok(format!("RRULE:{}", parts.join(";")))
}

// ------------------------------------------------------------------ Graph to iCalendar

const PARTSTAT: [(&str, &str); 6] =
    [("none", "NEEDS-ACTION"), ("notResponded", "NEEDS-ACTION"), ("accepted", "ACCEPTED"), ("declined", "DECLINED"), ("tentativelyAccepted", "TENTATIVE"), ("organizer", "ACCEPTED")];

/// A Graph event (completed by `complete`) as a change.
fn upsert(e: &Value) -> Result<Change, String> {
    let mut etag = str_of(e, "@odata.etag");
    if str_of(e, "type") == "seriesMaster" {
        etag = format!("{etag} #{}", e.get("cancelledOccurrences").and_then(Value::as_array).map_or(0, Vec::len));
    }
    Ok(Change::Upsert { id: str_of(e, "id"), etag: Some(etag).filter(|e| !e.is_empty()), data: to_ical(e)?.into_bytes() })
}

/// A Graph event as a calendar file with one VEVENT.
pub fn to_ical(e: &Value) -> Result<String, String> {
    let uid = e.get("uid").or(e.get("iCalUId")).and_then(Value::as_str).ok_or("an event without a UID")?;
    let mut l = vec!["BEGIN:VCALENDAR".to_string(), "VERSION:2.0".into(), "PRODID:-//nitya//microsoft//EN".into(), "BEGIN:VEVENT".into(), format!("UID:{uid}")];
    let stamp = e.get("lastModifiedDateTime").and_then(Value::as_str).and_then(|u| DateTime::parse_from_rfc3339(u).ok()).map(|t| t.with_timezone(&Utc)).unwrap_or_default();
    l.push(format!("DTSTAMP:{}", stamp.format("%Y%m%dT%H%M%SZ")));
    let all_day = e.get("isAllDay").and_then(Value::as_bool).unwrap_or(false);
    let zone = e.get("originalStartTimeZone").and_then(Value::as_str).and_then(iana).map(str::to_string);
    let when = |t: &Value| -> Result<When, String> {
        if all_day {
            let s = t.get("dateTime").and_then(Value::as_str).ok_or("a time without dateTime")?;
            return NaiveDate::parse_from_str(s.get(..10).unwrap_or(s), "%Y-%m-%d").map(When::Date).map_err(|e| format!("{s}: {e}"));
        }
        Ok(zoned(m_instant(t)?, zone.as_deref()))
    };
    let start = when(e.get("start").ok_or("an event without a start")?)?;
    if str_of(e, "type") == "exception" {
        let o = e.get("originalStart").and_then(Value::as_str).ok_or("a changed occurrence without its original start")?;
        let t = DateTime::parse_from_rfc3339(o).map_err(|x| format!("{o}: {x}"))?.with_timezone(&Utc);
        let rid = if all_day {
            When::Date(zone.as_deref().and_then(|z| z.parse::<Tz>().ok()).map_or(t.date_naive(), |z| t.with_timezone(&z).date_naive()))
        } else {
            zoned(t, zone.as_deref())
        };
        l.push(rid.prop("RECURRENCE-ID"));
    }
    l.push(start.prop("DTSTART"));
    l.push(when(e.get("end").ok_or("an event without an end")?)?.prop("DTEND"));
    if str_of(e, "type") == "seriesMaster"
        && let Some(rec) = e.get("recurrence").filter(|r| !r.is_null())
    {
        let z = series_zone(e);
        l.push(rrule(rec, &start, &z)?);
        // a cancelled occurrence is "OID.<master>.<YYYY-MM-DD>", the date in the series' zone
        let at = match &start {
            When::Zoned(t, _) => Some(t.time()),
            When::Utc(t) => Some(t.time()),
            When::Date(_) => None,
        };
        for o in e.get("cancelledOccurrences").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let Some(d) = o.rsplit('.').next().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()) else { continue };
            // in the form of DTSTART
            l.push(match (at, &start) {
                (Some(t), When::Utc(_)) => When::Utc(Utc.from_utc_datetime(&d.and_time(t))).prop("EXDATE"),
                (Some(t), When::Zoned(_, sz)) => When::Zoned(d.and_time(t), sz.clone()).prop("EXDATE"),
                _ => When::Date(d).prop("EXDATE"),
            });
        }
    }
    if let Some(s) = e.get("subject").and_then(Value::as_str) {
        l.push(format!("SUMMARY:{}", escape(s)));
    }
    if let Some(b) = e.pointer("/body/content").and_then(Value::as_str).map(str::trim).filter(|b| !b.is_empty()) {
        l.push(format!("DESCRIPTION:{}", escape(b)));
    }
    if let Some(loc) = e.pointer("/location/displayName").and_then(Value::as_str).filter(|x| !x.is_empty()) {
        l.push(format!("LOCATION:{}", escape(loc)));
    }
    if e.get("isCancelled").and_then(Value::as_bool) == Some(true) {
        l.push("STATUS:CANCELLED".into());
    } else if str_of(e, "showAs") == "tentative" {
        l.push("STATUS:TENTATIVE".into());
    }
    if str_of(e, "showAs") == "free" {
        l.push("TRANSP:TRANSPARENT".into());
    }
    match str_of(e, "sensitivity").as_str() {
        "private" | "personal" => l.push("CLASS:PRIVATE".into()),
        "confidential" => l.push("CLASS:CONFIDENTIAL".into()),
        _ => {}
    }
    let cats: Vec<String> = e.get("categories").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(escape).collect();
    if !cats.is_empty() {
        l.push(format!("CATEGORIES:{}", cats.join(",")));
    }
    let attendees = e.get("attendees").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(o) = e.pointer("/organizer/emailAddress").filter(|_| !attendees.is_empty()) {
        l.push(format!("ORGANIZER;CN={}:mailto:{}", param_value(&str_of(o, "name")), str_of(o, "address")));
    }
    for a in &attendees {
        let role = match str_of(a, "type").as_str() {
            "optional" => "OPT-PARTICIPANT",
            "resource" => "NON-PARTICIPANT",
            _ => "REQ-PARTICIPANT",
        };
        let rs = a.pointer("/status/response").and_then(Value::as_str).unwrap_or("none");
        let ps = PARTSTAT.iter().find(|(g, _)| *g == rs).map_or("NEEDS-ACTION", |(_, i)| i);
        let addr = a.get("emailAddress").cloned().unwrap_or_default();
        l.push(format!("ATTENDEE;CN={};ROLE={role};PARTSTAT={ps}:mailto:{}", param_value(&str_of(&addr, "name")), str_of(&addr, "address")));
    }
    if e.get("isReminderOn").and_then(Value::as_bool) == Some(true) {
        let m = e.get("reminderMinutesBeforeStart").and_then(Value::as_i64).unwrap_or(15);
        l.extend(["BEGIN:VALARM".into(), "ACTION:DISPLAY".into(), "DESCRIPTION:Reminder".into(), format!("TRIGGER:{}", minutes_trigger(m)), "END:VALARM".into()]);
    }
    l.extend(["END:VEVENT".into(), "END:VCALENDAR".into()]);
    Ok(fold(&l))
}

// ------------------------------------------------------------------ iCalendar to Graph

/// What one VEVENT becomes at Microsoft.
struct Mapped {
    body: Value,
    uid: Option<String>,
    recurrence_id: Option<When>,
    /// STATUS:CANCELLED: an occurrence to cancel.
    cancelled: bool,
    /// A master's EXDATEs, cancelled by instance after it is written.
    exdates: Vec<When>,
    /// The series' zone.
    zone: String,
}

/// Properties Graph has a field for, or nitya need not keep.
const HELD: [&str; 18] = [
    "UID", "DTSTAMP", "SEQUENCE", "CREATED", "LAST-MODIFIED", "DTSTART", "DTEND", "SUMMARY", "DESCRIPTION", "LOCATION", "STATUS", "TRANSP", "CLASS", "CATEGORIES", "RRULE", "EXDATE",
    "RECURRENCE-ID", "ORGANIZER",
];

/// The body Graph takes for a calendar file with one VEVENT, or why it cannot hold it.
fn from_ical(text: &str) -> Result<Mapped, String> {
    let root = nitya_ical::parse(text);
    let events = root.find("VEVENT");
    let ev: &Comp = match events.as_slice() {
        [e] => e,
        [] => return Err("no VEVENT".into()),
        _ => return Err("one VEVENT per item: Microsoft keeps a series' changed occurrences as events of their own".into()),
    };
    if ev.get("ATTENDEE").is_some() {
        return Err("attendees: Microsoft sends invitations for an event with attendees, and nitya does not invite yet (calendar.invite)".into());
    }
    if let Some(p) = ev.props.iter().find(|p| !HELD.contains(&p.name.as_str())) {
        return Err(format!("{}: Microsoft has no field for it", p.name));
    }
    if let Some(c) = ev.children.iter().find(|c| c.kind != "VALARM") {
        return Err(format!("{} inside an event: Microsoft has no place for it", c.kind));
    }
    let start = When::of(ev.get("DTSTART").ok_or("no DTSTART")?)?;
    let end = When::of(ev.get("DTEND").ok_or("no DTEND (Microsoft takes an end, not a DURATION)")?)?;
    let all_day = matches!(start, When::Date(_));
    if all_day != matches!(end, When::Date(_)) {
        return Err("DTSTART and DTEND: both dates or both times".into());
    }
    let zone = start_of(&start).1;
    let mut b = Map::new();
    b.insert("start".into(), m_time(&start));
    b.insert("end".into(), m_time(&end));
    b.insert("isAllDay".into(), all_day.into());
    let recurrence_id = match ev.get("RECURRENCE-ID") {
        Some(p) if p.param("RANGE").is_some() => return Err("RECURRENCE-ID;RANGE=THISANDFUTURE: Microsoft has no range; split the series instead".into()),
        Some(p) => Some(When::of(p)?),
        None => None,
    };
    let rules: Vec<_> = ev.all("RRULE").collect();
    if rules.len() > 1 {
        return Err("more than one RRULE: Microsoft holds one pattern".into());
    }
    let mut exdates = Vec::new();
    if let Some(r) = rules.first() {
        if recurrence_id.is_some() {
            return Err("an RRULE on a changed occurrence".into());
        }
        b.insert("recurrence".into(), m_recurrence(r.value.trim(), &start)?);
        for x in ev.all("EXDATE") {
            for v in x.value.split(',') {
                let mut p = x.clone();
                p.value = v.to_string();
                exdates.push(When::of(&p)?);
            }
        }
    } else if ev.get("EXDATE").is_some() {
        return Err("EXDATE without an RRULE".into());
    }
    let uid = ev.get("UID").map(|p| p.value.trim().to_string());
    b.insert("subject".into(), ev.text("SUMMARY").unwrap_or_default().into());
    // Only with a description: a body, even an empty one, has Exchange rewrite the event a
    // second after it is written, which makes the ETag just read stale (2026-12-07).
    if let Some(d) = ev.text("DESCRIPTION").filter(|d| !d.trim().is_empty()) {
        b.insert("body".into(), json!({ "contentType": "text", "content": d }));
    }
    b.insert("location".into(), json!({ "displayName": ev.text("LOCATION").unwrap_or_default() }));
    let status = ev.get("STATUS").map_or("CONFIRMED".to_string(), |p| p.value.trim().to_ascii_uppercase());
    let cancelled = match status.as_str() {
        "CONFIRMED" | "TENTATIVE" => false,
        "CANCELLED" => true,
        s => return Err(format!("STATUS:{s} is not an event's status")),
    };
    let transparent = ev.get("TRANSP").is_some_and(|p| p.value.trim().eq_ignore_ascii_case("TRANSPARENT"));
    b.insert("showAs".into(), (if transparent { "free" } else if status == "TENTATIVE" { "tentative" } else { "busy" }).into());
    let class = ev.get("CLASS").map_or("PUBLIC".to_string(), |c| c.value.trim().to_ascii_uppercase());
    let sens = match class.as_str() {
        "PUBLIC" => "normal",
        "PRIVATE" => "private",
        "CONFIDENTIAL" => "confidential",
        c => return Err(format!("CLASS:{c}: Microsoft holds PUBLIC, PRIVATE or CONFIDENTIAL")),
    };
    b.insert("sensitivity".into(), sens.into());
    let cats: Vec<Value> = ev.all("CATEGORIES").flat_map(|p| split_text(&p.value)).filter(|c| !c.is_empty()).map(Value::from).collect();
    b.insert("categories".into(), cats.into());
    let alarms: Vec<&Comp> = ev.children.iter().filter(|c| c.kind == "VALARM").collect();
    match alarms.as_slice() {
        [] => {
            b.insert("isReminderOn".into(), false.into());
        }
        [a] => {
            let t = a.get("TRIGGER").ok_or("a VALARM without a TRIGGER")?;
            if t.param("RELATED") == Some("END") || t.param("VALUE") == Some("DATE-TIME") {
                return Err(format!("alarm trigger {}: Microsoft holds only a time before the start", t.line));
            }
            b.insert("isReminderOn".into(), true.into());
            b.insert("reminderMinutesBeforeStart".into(), trigger_minutes(t.value.trim())?.into());
        }
        _ => return Err("more than one alarm: Microsoft holds one reminder".into()),
    }
    Ok(Mapped { body: Value::Object(b), uid, recurrence_id, cancelled, exdates, zone })
}

/// A TEXT list value split at its unescaped commas, each unescaped.
fn split_text(v: &str) -> Vec<String> {
    let (mut out, mut cur, mut esc) = (Vec::new(), String::new(), false);
    for ch in v.chars() {
        match (esc, ch) {
            (false, '\\') => {
                esc = true;
                cur.push(ch);
            }
            (false, ',') => out.push(std::mem::take(&mut cur)),
            _ => {
                esc = false;
                cur.push(ch);
            }
        }
    }
    out.push(cur);
    out.iter().map(|s| nitya_ical::unescape(s.trim())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Answer;
    use std::collections::VecDeque;

    /// A request as the fake saw it: method, URL, If-Match, body.
    type Asked = (String, String, Option<String>, Option<String>);

    /// A scripted Microsoft: answers in order, and keeps what it was asked.
    #[derive(Default)]
    struct Fake {
        answers: Mutex<VecDeque<(u16, Value)>>,
        asked: Mutex<Vec<Asked>>,
    }

    #[tonic::async_trait]
    impl Http for Fake {
        async fn send(&self, method: &str, url: &str, headers: Vec<(&'static str, String)>, body: Option<(&'static str, String)>) -> Answer {
            let if_match = headers.iter().find(|(k, _)| *k == "if-match").map(|(_, v)| v.clone());
            self.asked.lock().unwrap().push((method.into(), url.into(), if_match, body.map(|b| b.1)));
            let (s, v) = self.answers.lock().unwrap().pop_front().expect("an answer for every request");
            Ok((s, if v.is_null() { String::new() } else { v.to_string() }))
        }
    }

    fn microsoft(answers: Vec<(u16, Value)>) -> (Arc<Fake>, Microsoft) {
        let mut a: VecDeque<_> = answers.into();
        a.push_front((200, json!({ "access_token": "at", "expires_in": 3600, "refresh_token": "rt-2" })));
        let fake = Arc::new(Fake { answers: Mutex::new(a), ..Default::default() });
        (fake.clone(), Microsoft::new("cid".into(), fake))
    }

    fn cred() -> Vec<u8> {
        credential("rt", "cal-1")
    }

    fn ev(id: &str) -> Value {
        json!({
            "id": id, "@odata.etag": format!("W/\"{id}-1\""), "type": "singleInstance", "uid": format!("{id}-uid"),
            "lastModifiedDateTime": "2026-12-07T10:00:00Z", "subject": "Standup, daily", "isAllDay": false,
            "start": { "dateTime": "2027-03-10T09:00:00.0000000", "timeZone": "UTC" },
            "end": { "dateTime": "2027-03-10T09:30:00.0000000", "timeZone": "UTC" },
            "originalStartTimeZone": "GMT Standard Time", "showAs": "busy", "sensitivity": "normal",
            "body": { "contentType": "text", "content": "" }, "location": { "displayName": "" }, "categories": [],
            "isReminderOn": false, "attendees": [],
        })
    }

    fn flat(ics: &str) -> String {
        nitya_ical::unfold(ics).into_iter().map(|l| l + "\r\n").collect()
    }

    fn text(c: &Change) -> String {
        match c {
            Change::Upsert { data, .. } => flat(&String::from_utf8(data.clone()).unwrap()),
            Change::Delete { id } => format!("delete {id}"),
        }
    }

    #[test]
    fn every_windows_zone_names_a_zone_chrono_knows() {
        for (w, i) in WINDOWS {
            assert!(i.parse::<Tz>().is_ok(), "{w} -> {i}");
        }
        assert_eq!(iana("Europe/London"), Some("Europe/London"));
        assert_eq!(iana("Customized Time Zone"), None);
    }

    #[test]
    fn a_series_maps_to_icalendar_and_back_to_the_same_body() {
        let mut e = ev("m");
        e["type"] = "seriesMaster".into();
        // 09:00 London in BST
        e["start"] = json!({ "dateTime": "2027-04-07T08:00:00.0000000", "timeZone": "UTC" });
        e["end"] = json!({ "dateTime": "2027-04-07T09:00:00.0000000", "timeZone": "UTC" });
        e["recurrence"] = json!({ "pattern": { "type": "weekly", "interval": 1, "daysOfWeek": ["wednesday"], "firstDayOfWeek": "monday" },
                                   "range": { "type": "numbered", "startDate": "2027-04-07", "numberOfOccurrences": 6, "recurrenceTimeZone": "GMT Standard Time" } });
        e["cancelledOccurrences"] = json!(["OID.m.2027-04-14"]);
        e["categories"] = json!(["a, b", "c"]);
        e["sensitivity"] = "private".into();
        e["showAs"] = "free".into();
        e["isReminderOn"] = true.into();
        e["reminderMinutesBeforeStart"] = 30.into();
        e["body"]["content"] = "line one\nline two".into();
        let Change::Upsert { etag, .. } = upsert(&e).unwrap() else { panic!() };
        assert_eq!(etag.as_deref(), Some("W/\"m-1\" #1"), "a master's ETag counts its cancellations");
        let ics = flat(&to_ical(&e).unwrap());
        assert!(ics.contains("UID:m-uid\r\n"));
        assert!(ics.contains("DTSTART;TZID=Europe/London:20270407T090000\r\n"), "{ics}");
        assert!(ics.contains("RRULE:FREQ=WEEKLY;BYDAY=WE;COUNT=6\r\n"), "{ics}");
        assert!(ics.contains("EXDATE;TZID=Europe/London:20270414T090000\r\n"), "{ics}");
        assert!(ics.contains("CATEGORIES:a\\, b,c\r\n") && ics.contains("CLASS:PRIVATE") && ics.contains("TRANSP:TRANSPARENT") && ics.contains("TRIGGER:-PT30M"));
        let m = from_ical(&ics).unwrap();
        assert_eq!(m.body["start"], json!({ "dateTime": "2027-04-07T09:00:00", "timeZone": "Europe/London" }));
        assert_eq!(m.body["recurrence"]["pattern"], json!({ "type": "weekly", "interval": 1, "daysOfWeek": ["wednesday"], "firstDayOfWeek": "monday" }));
        assert_eq!(m.body["recurrence"]["range"], json!({ "type": "numbered", "startDate": "2027-04-07", "numberOfOccurrences": 6, "recurrenceTimeZone": "Europe/London" }));
        assert_eq!(m.body["categories"], json!(["a, b", "c"]));
        assert_eq!((m.body["sensitivity"].as_str(), m.body["showAs"].as_str()), (Some("private"), Some("free")));
        assert_eq!((m.body["isReminderOn"].as_bool(), m.body["reminderMinutesBeforeStart"].as_i64()), (Some(true), Some(30)));
        assert_eq!(m.body["body"]["content"], "line one\nline two");
        assert_eq!(m.exdates, vec![When::Zoned(NaiveDate::from_ymd_opt(2027, 4, 14).unwrap().and_hms_opt(9, 0, 0).unwrap(), "Europe/London".into())]);
    }

    #[test]
    fn rules_map_both_ways_and_what_graph_cannot_express_is_refused() {
        let start = When::Zoned(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap().and_hms_opt(9, 0, 0).unwrap(), "America/New_York".into());
        for rule in [
            "FREQ=DAILY;INTERVAL=2;COUNT=5",
            "FREQ=WEEKLY;BYDAY=MO,WE",
            "FREQ=MONTHLY;BYMONTHDAY=5;UNTIL=20270706T035959Z",
            "FREQ=MONTHLY;BYDAY=1TU",
            "FREQ=MONTHLY;BYDAY=-1FR",
            "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
            "FREQ=YEARLY;BYMONTH=1;BYMONTHDAY=5",
            "FREQ=YEARLY;BYMONTH=11;BYDAY=4TH",
        ] {
            let g = m_recurrence(rule, &start).unwrap_or_else(|e| panic!("{rule}: {e}"));
            assert_eq!(rrule(&g, &start, "America/New_York").unwrap(), format!("RRULE:{rule}"), "{g}");
        }
        for (rule, why) in [("FREQ=MONTHLY;BYDAY=2MO,3TU", "monthly"), ("FREQ=HOURLY", "cannot express"), ("FREQ=WEEKLY;BYHOUR=9", "BYHOUR"), ("FREQ=MONTHLY;BYMONTHDAY=-1", "end"), ("FREQ=MONTHLY;BYDAY=5MO", "fourth")] {
            let e = m_recurrence(rule, &start).unwrap_err();
            assert!(e.contains(why), "{rule}: {e}");
        }
    }

    #[test]
    fn all_day_events_exceptions_and_utc_times_map() {
        let mut d = ev("d");
        d["isAllDay"] = true.into();
        d["start"] = json!({ "dateTime": "2027-03-01T00:00:00.0000000", "timeZone": "UTC" });
        d["end"] = json!({ "dateTime": "2027-03-02T00:00:00.0000000", "timeZone": "UTC" });
        let ics = flat(&to_ical(&d).unwrap());
        assert!(ics.contains("DTSTART;VALUE=DATE:20270301\r\nDTEND;VALUE=DATE:20270302\r\n"), "{ics}");
        let m = from_ical(&ics).unwrap();
        assert_eq!((m.body["start"].clone(), m.body["isAllDay"].as_bool()), (json!({ "dateTime": "2027-03-01T00:00:00", "timeZone": "UTC" }), Some(true)));
        let mut x = ev("x");
        x["type"] = "exception".into();
        x["originalStart"] = "2027-03-31T08:00:00Z".into();
        x["start"] = json!({ "dateTime": "2027-04-01T08:00:00.0000000", "timeZone": "UTC" });
        let ics = flat(&to_ical(&x).unwrap());
        assert!(ics.contains("RECURRENCE-ID;TZID=Europe/London:20270331T090000\r\nDTSTART;TZID=Europe/London:20270401T090000\r\n"), "{ics}");
        let mut u = ev("u");
        u["originalStartTimeZone"] = "Customized Time Zone".into();
        assert!(flat(&to_ical(&u).unwrap()).contains("DTSTART:20270310T090000Z\r\n"));
    }

    #[test]
    fn what_microsoft_cannot_hold_is_refused_before_writing() {
        let wrap = |body: &str| format!("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n{body}END:VEVENT\r\nEND:VCALENDAR\r\n");
        let ok = "DTSTART;TZID=Europe/London:20270301T090000\r\nDTEND;TZID=Europe/London:20270301T100000\r\n";
        assert!(from_ical(&wrap(ok)).is_ok());
        let refuse = |body: String, why: &str| {
            let e = from_ical(&body).err().unwrap_or_default();
            assert!(e.contains(why), "{e:?} should say {why}");
        };
        refuse(wrap(&format!("{ok}ATTENDEE:mailto:a@example.org\r\n")), "invitations");
        refuse(wrap("DTSTART:20270301T090000\r\nDTEND:20270301T100000\r\n"), "floating");
        refuse(wrap(&format!("{ok}RECURRENCE-ID;RANGE=THISANDFUTURE;TZID=Europe/London:20270301T090000\r\n")), "THISANDFUTURE");
        refuse(wrap(&format!("{ok}RRULE:FREQ=DAILY\r\nRDATE:20270310T090000Z\r\n")), "RDATE");
        refuse(wrap(&format!("{ok}URL:https://example.org\r\n")), "URL");
        refuse(wrap(&format!("{ok}X-FOO:1\r\n")), "X-FOO");
        refuse(wrap("DTSTART;TZID=Europe/London:20270301T090000\r\nDURATION:PT1H\r\n"), "DURATION");
        refuse(format!("{}{}", wrap(ok), wrap(ok)), "one VEVENT");
        let alarm = "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n";
        refuse(wrap(&format!("{ok}{alarm}{alarm}")), "one reminder");
        refuse(wrap("DTSTART;VALUE=DATE:20270301\r\nDTEND;TZID=Europe/London:20270301T100000\r\n"), "both dates");
    }

    #[tokio::test]
    async fn the_delta_skips_occurrences_completes_masters_and_exceptions_and_maps_removals() {
        let mut master = ev("m");
        master["type"] = "seriesMaster".into();
        master["originalStartTimeZone"] = "UTC".into();
        master["recurrence"] = json!({ "pattern": { "type": "daily", "interval": 1 }, "range": { "type": "noEnd", "startDate": "2027-03-10", "recurrenceTimeZone": "UTC" } });
        let mut occ = ev("o");
        occ["type"] = "occurrence".into();
        let mut exc = ev("x");
        exc["type"] = "exception".into();
        let (fake, m) = microsoft(vec![
            (200, json!({ "value": [ev("a"), master, occ], "@odata.nextLink": "https://graph.microsoft.com/v1.0/next?skip=1" })),
            (200, json!({ "cancelledOccurrences": ["OID.m.2027-03-12"] })),
            (200, json!({ "value": [exc, { "id": "b", "@removed": { "reason": "deleted" } }], "@odata.deltaLink": "https://graph.microsoft.com/v1.0/delta?token=d1" })),
            (200, json!({ "originalStart": "2027-03-11T09:00:00Z", "originalStartTimeZone": "UTC" })),
        ]);
        let p1 = m.fetch(&cred(), None).await.unwrap();
        assert!(p1.more);
        assert_eq!(p1.changes.len(), 2, "the occurrence is skipped");
        assert!(text(&p1.changes[1]).contains("EXDATE:20270312T090000Z\r\n"), "{}", text(&p1.changes[1]));
        let p2 = m.fetch(&cred(), p1.cursor.as_deref()).await.unwrap();
        assert!(!p2.more);
        assert!(text(&p2.changes[0]).contains("RECURRENCE-ID:20270311T090000Z\r\n"));
        assert_eq!(text(&p2.changes[1]), "delete b");
        let asked = fake.asked.lock().unwrap();
        assert!(asked[1].1.contains("/me/calendars/cal-1/calendarView/delta?startDateTime=") && asked[1].1.contains("endDateTime="));
        assert!(asked[2].1.ends_with("/me/events/m?%24select=cancelledOccurrences"), "{}", asked[2].1);
        assert_eq!(asked[3].1, "https://graph.microsoft.com/v1.0/next?skip=1");
        let cur: Value = serde_json::from_slice(p2.cursor.as_deref().unwrap()).unwrap();
        assert_eq!(cur["link"], "https://graph.microsoft.com/v1.0/delta?token=d1");
    }

    #[tokio::test]
    async fn a_refused_delta_link_or_an_old_window_asks_for_a_full_sync() {
        let (_, m) = microsoft(vec![(400, json!({ "error": { "code": "BadRequest", "message": "bad token" } }))]);
        let cur = cursor_of("https://graph.microsoft.com/v1.0/delta?token=x", nitya_device::now());
        assert_eq!(m.fetch(&cred(), Some(&cur)).await, Err(DriverError::CursorExpired));
        let old = cursor_of("https://graph.microsoft.com/v1.0/delta?token=x", nitya_device::now() - 31 * 86400);
        let (fake, m) = microsoft(vec![]);
        assert_eq!(m.fetch(&cred(), Some(&old)).await, Err(DriverError::CursorExpired));
        assert!(fake.asked.lock().unwrap().is_empty(), "no request for an old window");
        let fake = Arc::new(Fake { answers: Mutex::new(vec![(400, json!({ "error": "invalid_grant", "error_description": "AADSTS70008: The refresh token has expired." }))].into()), ..Default::default() });
        match Microsoft::new("cid".into(), fake).fetch(&cred(), None).await {
            Err(DriverError::Auth(m)) => assert!(m.contains("AADSTS70008"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_rotated_refresh_token_is_used_and_reported() {
        let (fake, m) = microsoft(vec![(200, json!({ "value": [], "@odata.deltaLink": "https://d" }))]);
        assert_eq!(m.rotated(&cred()), None);
        m.fetch(&cred(), None).await.unwrap();
        assert_eq!(m.rotated(&cred()), Some(credential("rt-2", "cal-1")));
        assert_eq!(m.rotated(&credential("rt-2", "cal-1")), None);
        assert!(fake.asked.lock().unwrap()[0].3.as_deref().unwrap().contains("refresh_token=rt&"));
    }

    #[tokio::test]
    async fn edits_carry_if_match_and_deletes_compare_the_etag_first() {
        let ics = to_ical(&ev("a")).unwrap().into_bytes();
        let mut a2 = ev("a");
        a2["@odata.etag"] = "W/\"a-2\"".into();
        let (fake, m) = microsoft(vec![
            (200, json!({ "body": { "content": "" } })),                                // as it is
            (200, a2.clone()),                                                         // PATCH
            (200, a2.clone()),                                                         // read back
            (200, json!({ "body": { "content": "" } })),
            (412, json!({ "error": { "code": "ErrorIrresolvableConflict", "message": "x" } })), // stale PATCH
            (200, json!({ "id": "a", "type": "singleInstance", "@odata.etag": "W/\"a-3\"" })), // delete: changed meanwhile
            (200, json!({ "id": "a", "type": "singleInstance", "@odata.etag": "W/\"a-1\"" })), // delete: as read
            (204, Value::Null),
        ]);
        let w = |data: Option<Vec<u8>>| Write { provider_id: Some("a".into()), base_etag: Some("W/\"a-1\"".into()), data };
        match m.push(&cred(), &w(Some(ics.clone()))).await.unwrap() {
            Change::Upsert { id, etag, .. } => assert_eq!((id.as_str(), etag.as_deref()), ("a", Some("W/\"a-2\""))),
            c => panic!("{c:?}"),
        }
        assert!(matches!(m.push(&cred(), &w(Some(ics))).await, Err(PushError::Conflict(_))));
        assert!(matches!(m.push(&cred(), &w(None)).await, Err(PushError::Conflict(_))), "changed at Microsoft: not deleted");
        assert_eq!(m.push(&cred(), &w(None)).await.unwrap(), Change::Delete { id: "a".into() });
        let asked = fake.asked.lock().unwrap();
        assert_eq!((asked[2].0.as_str(), asked[2].2.as_deref()), ("PATCH", Some("W/\"a-1\"")));
        let body: Value = serde_json::from_str(asked[2].3.as_deref().unwrap()).unwrap();
        assert_eq!((body["isReminderOn"].as_bool(), body["location"]["displayName"].as_str()), (Some(false), Some("")), "every field, so a removed one is cleared");
        assert!(body.get("body").is_none(), "no body when the description did not change");
        assert_eq!(asked.iter().filter(|a| a.0 == "DELETE").count(), 1);
    }

    #[tokio::test]
    async fn a_master_keeps_its_rule_unless_it_changed_and_its_exdates_cancel_occurrences() {
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:m-uid\r\nDTSTART:20270310T090000Z\r\nDTEND:20270310T093000Z\r\nRRULE:FREQ=DAILY;COUNT=5\r\nEXDATE:20270312T090000Z\r\nSUMMARY:daily\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let rec = json!({ "pattern": { "type": "daily", "interval": 1 }, "range": { "type": "numbered", "startDate": "2027-03-10", "numberOfOccurrences": 5, "recurrenceTimeZone": "UTC" } });
        let mut back = ev("m");
        back["type"] = "seriesMaster".into();
        back["originalStartTimeZone"] = "UTC".into();
        back["recurrence"] = rec.clone();
        let (fake, m) = microsoft(vec![
            (200, json!({ "recurrence": rec })),  // the rule as it is
            (200, back.clone()),                   // PATCH
            (200, json!({ "value": [{ "id": "i11", "type": "occurrence", "originalStart": "2027-03-11T09:00:00Z" }, { "id": "i12", "type": "occurrence", "originalStart": "2027-03-12T09:00:00Z" }] })),
            (204, Value::Null),                    // the EXDATE's occurrence cancelled
            (200, back),                           // read back
            (200, json!({ "cancelledOccurrences": ["OID.m.2027-03-12"] })),
        ]);
        let w = Write { provider_id: Some("m".into()), base_etag: Some("W/\"m-1\" #0".into()), data: Some(body.as_bytes().to_vec()) };
        let Change::Upsert { etag, data, .. } = m.push(&cred(), &w).await.unwrap() else { panic!() };
        assert_eq!(etag.as_deref(), Some("W/\"m-1\" #1"));
        assert!(flat(&String::from_utf8(data).unwrap()).contains("EXDATE:20270312T090000Z"));
        let asked = fake.asked.lock().unwrap();
        assert_eq!(asked[2].2.as_deref(), Some("W/\"m-1\""), "If-Match without the count");
        assert!(!asked[2].3.as_deref().unwrap().contains("recurrence"), "the same rule is not patched");
        assert_eq!((asked[4].0.as_str(), asked[4].1.ends_with("/me/events/i12")), ("DELETE", true));
    }

    #[test]
    fn the_sign_in_url_is_a_public_client_with_pkce() {
        let (_, m) = microsoft(vec![]);
        let u = m.auth_url("http://localhost:5000/", "chal", "st");
        assert!(u.starts_with("https://login.microsoftonline.com/common/oauth2/v2.0/authorize?"));
        for part in ["client_id=cid", "redirect_uri=http%3A%2F%2Flocalhost%3A5000%2F", "code_challenge=chal", "code_challenge_method=S256", "state=st", "offline_access", "Calendars.ReadWrite"] {
            assert!(u.contains(part), "{u} lacks {part}");
        }
        assert!(!u.contains("client_secret"));
    }

    /// The driver against Microsoft itself, on a throwaway calendar of the account whose
    /// nitya-consent token JSON `NITYA_MICROSOFT_TOKEN` names; prints nothing secret. Run by
    /// hand:
    ///   cargo test -p nitya-server against_microsoft -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn against_microsoft() {
        let token = std::env::var("NITYA_MICROSOFT_TOKEN").expect("set NITYA_MICROSOFT_TOKEN");
        let t: Value = serde_json::from_slice(&std::fs::read(token).unwrap()).unwrap();
        let rt = t["refresh_token"].as_str().unwrap().to_string();
        let m = Arc::new(Microsoft::new(t["client_id"].as_str().unwrap().into(), Arc::new(crate::google::Reqwest(reqwest::Client::new()))));
        let cal = m.call(&rt, "POST", &url(&["me", "calendars"], &[]), None, Some(&json!({ "name": "nitya-driver-test" }))).await.ok().unwrap();
        let cal = str_of(&cal, "id");
        let (m2, rt2, cal2) = (m.clone(), rt.clone(), cal.clone());
        let run = async move {
            let (m, rt, cal) = (m2, rt2, cal2);
            let cr = credential(&rt, &cal);
            let ics = |extra: &str| format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n{extra}END:VEVENT\r\nEND:VCALENDAR\r\n");
            let w = |id: Option<&str>, etag: Option<&str>, data: Option<String>| Write { provider_id: id.map(str::to_string), base_etag: etag.map(str::to_string), data: data.map(String::into_bytes) };
            let mut cursor = None;
            loop {
                let p = m.fetch(&cr, cursor.as_deref()).await.unwrap();
                assert!(p.changes.is_empty());
                cursor = p.cursor;
                if !p.more {
                    break;
                }
            }
            let single = ics("UID:nitya-test-1@nitya.invalid\r\nDTSTART;TZID=America/New_York:20270310T090000\r\nDTEND;TZID=America/New_York:20270310T100000\r\nSUMMARY:one, with a comma\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\n");
            let Change::Upsert { id: id1, etag: e1, data } = m.push(&cr, &w(None, None, Some(single.clone()))).await.unwrap() else { panic!() };
            let back = flat(&String::from_utf8(data).unwrap());
            assert!(back.contains("DTSTART;TZID=America/New_York:20270310T090000\r\n") && back.contains("TRIGGER:-PT10M") && back.contains("SUMMARY:one\\, with a comma"), "{back}");
            let edited = back.replace("one\\, with a comma", "one\\, edited");
            let Change::Upsert { etag: e2, .. } = m.push(&cr, &w(Some(&id1), e1.as_deref(), Some(edited.clone()))).await.unwrap() else { panic!() };
            assert_ne!(e1, e2);
            let stale = m.push(&cr, &w(Some(&id1), e1.as_deref(), Some(edited))).await;
            assert!(matches!(stale, Err(PushError::Conflict(_))), "{stale:?}");
            let stale_delete = m.push(&cr, &w(Some(&id1), e1.as_deref(), None)).await;
            assert!(matches!(stale_delete, Err(PushError::Conflict(_))), "{stale_delete:?}");
            let series = ics("UID:nitya-test-2@nitya.invalid\r\nDTSTART;TZID=Europe/London:20270322T090000\r\nDTEND;TZID=Europe/London:20270322T093000\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\nEXDATE;TZID=Europe/London:20270405T090000\r\nSUMMARY:weekly\r\n");
            let Change::Upsert { id: id2, data, .. } = m.push(&cr, &w(None, None, Some(series))).await.unwrap() else { panic!() };
            let s = flat(&String::from_utf8(data).unwrap());
            assert!(s.contains("RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4\r\n") && s.contains("EXDATE;TZID=Europe/London:20270405T090000\r\n"), "{s}");
            let uid = s.lines().find_map(|l| l.strip_prefix("UID:")).unwrap().to_string();
            // the occurrence after the clocks change (BST from 28 March), moved a day
            let moved = ics(&format!("UID:{uid}\r\nRECURRENCE-ID;TZID=Europe/London:20270329T090000\r\nDTSTART;TZID=Europe/London:20270330T090000\r\nDTEND;TZID=Europe/London:20270330T093000\r\nSUMMARY:weekly, moved\r\n"));
            let Change::Upsert { id: inst, data, .. } = m.push(&cr, &w(None, None, Some(moved))).await.unwrap() else { panic!() };
            assert!(flat(&String::from_utf8(data).unwrap()).contains("RECURRENCE-ID;TZID=Europe/London:20270329T090000\r\n"));
            assert!(m.check(ics("DTSTART;TZID=Europe/London:20270310T090000\r\nDTEND;TZID=Europe/London:20270310T100000\r\nATTENDEE:mailto:x@example.org\r\n").as_bytes()).unwrap_err().contains("invitations"));
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let mut ids = Vec::new();
            loop {
                let p = m.fetch(&cr, cursor.as_deref()).await.unwrap();
                ids.extend(p.changes.iter().map(|c| match c { Change::Upsert { id, .. } | Change::Delete { id } => id.clone() }));
                cursor = p.cursor;
                if !p.more {
                    break;
                }
            }
            for want in [&id1, &id2, &inst] {
                assert!(ids.contains(want), "{want} not in {ids:?}");
            }
            assert_eq!(m.push(&cr, &w(Some(&id1), e2.as_deref(), None)).await.unwrap(), Change::Delete { id: id1.clone() });
            let bad = cursor_of(&format!("{API}/me/calendars/{cal}/calendarView/delta?$deltatoken=garbled"), nitya_device::now());
            assert_eq!(m.fetch(&cr, Some(&bad)).await, Err(DriverError::CursorExpired));
            println!("against Microsoft: insert, edit, stale edit and delete refused, series with EXDATE, moved occurrence, delta, delete, refused cursor: all as expected");
        };
        let out = tokio::spawn(run).await;
        let _ = m.call(&rt, "DELETE", &url(&["me", "calendars", &cal], &[]), None, None).await;
        out.unwrap();
    }
}
