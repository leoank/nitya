# Privacy

nitya is software you run yourself. There is no nitya service: each copy runs on its
owner's own server and devices, joined by the owner's own tailnet, and signs in to
Google, Microsoft and CalDAV accounts with an app the owner registers. The authors of
nitya never receive, see or store anyone's data.

## What nitya reads, and why

When you connect an account, nitya asks for access to your calendars (and, once mail is
built, your mail) so that it can keep a copy in sync on your server, show it on your
devices, and write back the changes you make. It asks for nothing else, and uses what it
reads only to provide these features to you.

## Where it is kept

- Events and messages are stored on your server, encrypted under keys that only your
  devices hold. The server can read a kind of data only while you consent to it, and you
  can withdraw that consent at any time (`nitya-node keys withdraw`).
- The account's sign-in tokens are stored on your server in the same way, under your
  `tokens` key.
- Every access by your devices, by the server's sync and by agents you grant is recorded
  in your audit log.

## Sharing

nitya does not sell, share or transfer your data to anyone. It sends data only to the
provider it came from, when it writes your own changes back. Agents act on your data only
with a grant you give them, and every use is in your audit log.

nitya's use and transfer of information received from Google APIs adheres to the
[Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy),
including the Limited Use requirements.

## Removing access

Revoke nitya's access to a Google account at
[myaccount.google.com/connections](https://myaccount.google.com/connections), and to a
Microsoft account at [account.microsoft.com/privacy/app-access](https://account.microsoft.com/privacy/app-access)
(or [myapps.microsoft.com](https://myapps.microsoft.com) for a work account). Deleting a
channel's data, or the whole server state, is in your hands as the server's owner.

## Contact

Questions about this page: open an issue at
[github.com/leoank/nitya](https://github.com/leoank/nitya/issues).
