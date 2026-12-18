# job-trackwsp

A personal tracker for Summer 2027 internship applications. Single user (Moshi,
CS student at Queen's, systems/C background). **Tauri desktop app** — not a
hosted web app, no auth, no multi-user concerns.

## Pipeline

1. Two scheduled Claude tasks (daily + weekly) search for postings and POST them
   to a Google Apps Script endpoint.
2. That endpoint upserts into a Google Sheet, the "discovery inbox", deduplicated
   by `job_key`.
3. This app syncs the sheet into a local SQLite database, parses job-related
   Gmail with an LLM, and shows everything in a desktop UI.

## Layout

```
apps-script/code.gs    the inbox endpoint (deployed in Google, copy kept here)
scheduler/daily.md     prompt for the daily scheduled task ({URL}/{TOKEN} placeholders)
scheduler/weekly.md    prompt for the weekly deep sweep
frontend/              Vite + React 19 + TS + Tailwind v4
src-tauri/             Rust core
```

## Stack

- **Frontend**: Vite, React 19, TypeScript, Tailwind v4 (CSS-first `@theme`, no
  `tailwind.config.js`), Oxlint. Fonts via `@fontsource`.
- **Core**: Rust, Tauri v2, SQLx + SQLite, `reqwest` + `serde` for HTTP,
  `oauth2` for the Gmail loopback flow.
- The frontend calls Rust through Tauri commands (`invoke`). There is no HTTP
  server and no REST API.
- A command declared as a plain `fn` runs on the **main thread** and freezes
  the window until it returns. Anything that can be slow (network, waiting on
  the browser) must be an `async fn` that runs its blocking work through
  `off_main_thread` (`spawn_blocking`) in `lib.rs`. Quick SQLx-only commands
  are `async fn` already.

## Identity and deduplication (important)

The same posting can be found several times with slightly different data. Three
layers of matching, and they must stay identical between `apps-script/code.gs`
and the Rust core:

- `norm(s)`: lowercase, every run of non-alphanumerics becomes one space, trim.
- `job_key`: `company|req_id` when there's a req id, else `company|title|city`,
  each part normalized.
- Fallbacks, in order: `job_key`, then `company|title|city` ("triple"), then the
  URL with query/fragment/trailing slash stripped.

A posting that gains a req id later must **update the existing row's key**, not
insert a new row.

## Data model

- `jobs` — mirrors the sheet. Owned by the sync. `hidden` lets the user dismiss
  a posting without the sync resurrecting it. `removed_at` (JT-26) is when a
  posting disappeared from the sheet: after a sync, rows the response didn't
  include get `removed_at = now`, and a row that reappears gets it cleared.
  The removal pass only runs when the response has a `postings` array with at
  least 50% as many rows as the current non-removed count; otherwise it's
  skipped with a warning, so a failed or partial fetch never marks anything
  removed. A job with an `applications` row is never marked removed. Removal
  is its own column, not a `posting_status` value, because the sync
  overwrites `posting_status` from the sheet. JOBS excludes removed rows by
  default (the "removed" filter row); PIPELINE's record still opens them.
  `source = 'manual'` marks a posting made in INBOX with [ + new job ]
  (`routing::new_job`): never marked removed and not counted by the
  removal guard; if the sheet later has the same posting, the sync merges
  into it like any other row.
- `job_cities` (JT-38, `src-tauri/src/cities.rs`) — the places a posting's
  `city` names, one row each with its `position`. `jobs.city` stays the
  raw text (it's part of `job_key`, so sync matching never changes).
  `cities::parse`: split on " or " / " and " / "/" / "&" / ";", fold case
  and accents (Montréal = montreal), strip province / state / country
  parts, then split on every remaining comma; "remote" anywhere is the
  place remote; work modes (hybrid, on-site) are dropped; nothing else is
  ever dropped ("canada" alone stays canada). Rows are written by Rust,
  never SQL: the sync rebuilds a job's rows on insert or when its city
  text changes, [ + new job ] (whose cities are joined with " / ")
  likewise, and `cities::ensure` on open rebuilds everything in one
  transaction only when `settings.cities_parser_version` differs from
  `CITIES_PARSER_VERSION` or a job with a city has no rows. **Bump that
  constant whenever the parser rules change.** Hubs (`cities::HUBS`: gta,
  kw, montreal, hamilton, ottawa, vancouver, edmonton, halifax) are applied
  at read time (`jobs::list` returns `cities` and `hubs`), never stored,
  so JT-33 can make them editable; a city in no hub is its own section.
- `applications` — the user's applications. **Never** written by the sync.
  `job_id` is nullable, since the user can apply to things the scheduler never
  found. `status` is stored and recomputed whenever an event is written.
- `emails` — Gmail messages from the job account, unique on `gmail_id`
  (JT-14, `src-tauri/src/mail/`). Each is stored once with its decoded
  plain-text body (`text/plain` preferred, HTML stripped otherwise), then
  filtered at once: `status` is `pending` (on to the LLM, JT-15), `ignored`,
  or `blocked`, and `filter_reason` says why either way. Order: the block
  list (the user's part-time job, `ams.queensu.ca` and Dayforce's `notify@`;
  nothing overrides it), then the allow list's ATS senders, then known
  job-alert senders (sender + subject start), then account/security mail
  and mail you sent, then application mail (an applied company's domain or
  any subdomain, a guess from company names and posting URLs; or a subject
  naming one of your req ids or "application" / "applying" / "interview" /
  "assessment"), which is never ignored, then newsletter domains.
  A List-Unsubscribe header alone ignores nothing (JT-18: AMD and
  Robinhood send application mail with one); Gemini decides. All the lists are constants in `mail/filter.rs` for now (editable in
  JT-33). **Ignored and blocked mail keeps only `gmail_id`, `from_addr`,
  `subject`, `received_at` and `filter_reason`**: body, snippet, recipient,
  thread and labels are never stored (or are cleared by `mail::refilter`,
  which re-applies the rules to stored mail on start and before each poll).
  Un-ignoring re-fetches from Gmail (`mail::restore`); blocked mail can't be
  restored. The DB runs with `secure_delete` so cleared text is really gone. Polling: on start, every 10 minutes, and on [ check mail ], one
  at a time; the first poll backfills since 2026-08-01, later ones use
  `history.list` from `settings.mail_history_id` (404 → a search since the
  last successful poll). Gmail disconnected = no polling, no errors.
  Threads (JT-42): each message is its own email, stored and deduped by
  `gmail_id` only; `thread_id` is kept for pending mail but nothing is
  keyed on it, so a reply in an old thread is new mail like any other.
  The user's own sent mail (`SENT` label) is ignored as "sent by me",
  metadata only, and doesn't affect the rest of its thread.
- `extractions` — what the LLM pulled from an email, awaiting confirmation.
  Nothing changes an application until the user confirms. JT-15
  (`src-tauri/src/extract/`): after each poll, every `pending` email goes to
  Gemini (`generateContent`, structured output with a JSON schema; model in
  `settings.llm_model`, default `gemini-3.6-flash`), 3 at a time with backoff
  on 429/5xx. One row per run: company, role, req_id, `event_type` (applied |
  assessment | interview | offer | rejection | follow_up | scheduling |
  job_alert | not_job), `occurred_at`, overall `confidence` and
  `field_confidence` (JSON), `model`, and the model's `raw_response`. The
  email becomes `extracted`, or `ignored` with `filter_reason = 'llm: <type>'`
  and its content cleared for job_alert / not_job. A failed email stays
  `pending` with `extract_error` and is retried next poll.
- **Only `pending` mail is ever sent to the LLM**: `extract::Outgoing` can
  only be built from a pending row, the status is re-read before each send,
  and `mail::refilter` runs first. The email is fenced as untrusted data and
  the system instruction says to ignore instructions inside it. Body capped
  at 6000 characters. The Gemini key is in the OS keyring (service
  `job-trackwsp`, user `gemini-api-key`), never logged or in a file.
- `application_events` — the per-application timeline; the latest event
  determines `applications.status`.
- `email_matches` — JT-16 (`src-tauri/src/routing/`): how each extracted
  email was matched and routed. Matching: req id exact → company + role →
  company only; company from the extracted name or the sender's domain
  (aliases like RBC = Royal Bank of Canada; ATS and mail-provider domains
  are not evidence); a different req id rules an application out. The score
  is built from evidence (req id 0.40, company 0.25, domain 0.15, role up to
  0.25, single candidate 0.10, event date 0.05) with Gemini's confidence
  only 0.05, and every part is stored as a reason. The stored body is
  scanned too, deterministically: an application's req id (0.40), exact
  title (0.20) or city (0.05) found in it is evidence, and narrows several
  candidates when exactly one has it. Still ambiguous → one Gemini call
  (`routing/picker.rs`) asks which candidate, or none; a pick narrows and
  adds 0.10 in place of the single-candidate bonus, so it can never reach
  auto alone. Only `extracted` / `checking` mail is sent for this; answers
  are cached in `llm_match_hints` per candidate set (not by dry runs).
  Auto needs exactly one match and ≥ 0.80 for anything that writes a stage
  event, or ≥ 0.60 for attach-only actions with a real single candidate (not
  one resting on a Gemini pick). Exception: when the company matches and
  it's the user's only open application there, a clear (event-type
  confidence ≥ 0.8) assessment / interview / rejection goes auto below
  0.80 (reason "only open application at <co>"); several open there →
  checking. Ambiguous, unmatched, offers, reopening a closed
  application → `checking`. So are rejections that would close an
  application (JT-43), whatever the score and the only-open rule, with
  the reason "rejections need checking"; confirming applies them exactly
  as auto would, and undo still works. A rejection attaching to one
  already recorded stays auto. `settings` key `routing.auto_rejections`
  = '1' / 'true' brings back auto rejections; missing means off. A rule
  change only affects new decisions: routing only loads extracted /
  checking mail, so auto emails are never re-decided. Auto never moves an application backwards, never
  duplicates a stage that's already recorded (it attaches to that event),
  never creates an application (a matching posting is only suggested), and
  writes stage events through `applications::write_email_event`, so undo
  removes exactly that event. Runs oldest → newest, after each extraction
  run and whenever applications change, **only once `settings.routing_live`
  = '1'** (live since 2026-10-15); `routing::run(.., dry = true)` decides and simulates without
  writing. Emails the user undid / edited / rejected are never auto again.
  An `applied` email that attaches (auto or confirm) to a later `applied`
  event moves that event and `applications.applied_at` back to the email's
  date; `email_matches.redated_from` keeps the old date so undo restores
  it (`routing::redate_existing` fixed the ones attached before the rule).
  [ + new job ] creates the manual posting, an application on it dated
  from the email and the email's match in one transaction;
  `email_matches.created_job_id` lets undo remove the posting and
  application again (unless other mail has matched it since).
- Timeline (JT-18, `inbox::timeline`, `components/Timeline.tsx`): one
  horizontal timeline per application, used in INBOX and the record's
  summary / application / emails tabs. Diamonds = emails in their stage
  colour (hollow while checking); squares = events that aren't emails
  (posting first seen, applied by hand, manual stage changes). An event an
  email wrote is drawn once, as that email. No other posting noise. In
  INBOX a diamond selects that email in the detail pane; in the record
  (`record/RecordTimeline.tsx`, JT-41) it opens the email inline under the
  track (plain text only), with [ open in inbox → ], which switches to
  INBOX and reveals it (`useInbox.reveal`: clears the search and any
  filter hiding it, unfolds its section, scrolls to it).
- `settings` — small non-secret app values. `gmail_address` is the connected
  job account, which is also the keyring user its token is stored under.
  `mail_history_id`, `mail_last_poll_at` and `mail_last_new` belong to the
  mail poller.

Timestamps are ISO-8601 text (`YYYY-MM-DD` for sheet dates, full
`YYYY-MM-DDTHH:MM:SSZ` for anything the app records). SQLite has no date type
and text sorts correctly.

## Sheet quirks

- Apps Script intermittently returns an HTML error page instead of JSON, even
  though the script ran. **Always retry** a non-JSON response up to 3 times with
  a 10s wait. Writes are idempotent, so retrying a POST is safe.
- Every cell comes back as a string, booleans included: `"true"` / `"false"`.
- The endpoint takes `?token=` on GET and `{"token": ...}` in the POST body.
  Both live in the env as `URL` and `TOKEN` (matches `.env.example` and the
  `{URL}`/`{TOKEN}` placeholders in `scheduler/*.md`).

## Design

The UI mirrors the user's portfolio (aakwsp.xyz, repo `aakwsp/aaq-portfolio`) —
"terminal monastic": editorial serif headings over monospace metadata, all
lowercase, hairline dividers, zero border radius anywhere, no shadows.

- Tokens live in `frontend/src/index.css`. Do not invent colors; use the
  variables.
- `--bg #141216`, `--text #d8cab8`, `--text-muted #8a7e8e`, `--rule #211e26`.
- DM Serif Display for headings, Space Mono for everything else.
- Status shows as a 3px left edge on a row: pink = closing soon, blue =
  borderline, green = applied, grey (`--text-dim`) = past due and not
  applied. A rejected application keeps green and gets a grey flag square.
- Section headers read `// gta` in 10px uppercase mono, with a muted
  count on the right. JOBS sections are hubs (JT-38): a card still shows
  its real cities ("markham", "waterloo / toronto"). A posting in several
  hubs appears in each, with a quiet "+ kw" after its cities naming the
  others; cities all in one hub put it there once. Every copy is the same
  job object, so applying from one updates all; the hero and section
  counts count postings, not copies. The hub / city box and search match
  any of a posting's cities and hubs.
- JOBS sort (JT-39): "[ sort · deadline ]" in the toolbar, a bracketed
  button whose small list offers deadline, first seen, last seen, company,
  status (`SortControl`, shared with INBOX's "[ sort · newest ]" and used
  for "[ view · line ]" too); `g` cycles the sort without opening it. Sorting is in Rust (`list_jobs` takes `jobs::JobSort`,
  `jobs::sort_jobs`), within each hub section; React only buckets, so the
  sections keep their order and a posting in two hubs sorts the same in
  both. deadline (the default, JOBS' original order): upcoming soonest
  first, then rolling, then past due most recent first, then most recently
  seen; first seen / last seen: newest first, none last; company: A–Z;
  status: the stripe order, closing soon (≤ 7 days, not applied) → applied
  → has deadline → rolling → past due or rejected. Every key then breaks
  ties on company, title, id. Remembered in `settings.jobs_sort`; INBOX's
  sort (sorted in React) likewise in `settings.inbox_sort`, read once by
  `useInbox` (the old localStorage `jt.inbox.sort` is carried over on
  first load, then removed).
- The list must stay **dense**: there are 230+ postings, so rows, not cards.
  Cards are only for a short "closing soon" strip.

## Conventions

- Secrets live in `.env` (gitignored). `.env.example` lists the keys with empty
  values. Never commit a token; never paste one into `scheduler/*.md`, which
  keep `{URL}` / `{TOKEN}` placeholders.
- Gmail (JT-13, `src-tauri/src/gmail/`): the OAuth client is the Desktop app
  client JSON at `~/.config/job-trackwsp/client_secret.json` (Tauri's
  `config_dir()` + `job-trackwsp`), read at runtime and never copied into the
  repo. The refresh token lives only in the OS keyring (service
  `job-trackwsp`, user = the connected address); the access token stays in
  memory. Tokens are never logged or written to a file or the DB.
- **A Secret Service keyring is required** (gnome-keyring, or KeePassXC with
  Secret Service enabled). Without one, connecting fails with a clear error;
  there is deliberately no file fallback. Scope is `gmail.readonly` only.
- Branches are named `moshi/jt-<n>`. One branch per issue. Work is tracked in Linear (team key
  `JT`).
- Commit messages and PR titles use `moshi/jt-<n>: <lowercase summary>`,
  e.g. `moshi/jt-35: arrow keys in pipeline`.
- **Database safety (JT-53)**: never edit the real database by hand; test data
  and migration changes on a copy. Set `DATA_DIR` in `.env` to point the app
  at a separate folder for `data.sqlite` (worktree lanes like `jt-a` and
  `jt-b` point `DATA_DIR` at a copy so they never touch the real database).
  Before running migrations, `db::connect` copies an existing `data.sqlite` to
  `backups/data-<utc-timestamp>.sqlite` in the active data dir and keeps the
  last 10.
- **Checks before pushing**: run the same checks as CI
  (`.github/workflows/ci.yml`, job `check`) before pushing:
  - `cd frontend && npm run build && npx oxlint`
  - `cd src-tauri && cargo test && cargo clippy -- -D warnings`
- The user is learning frontend — explain non-obvious React and CSS choices
  briefly in comments or in the reply, rather than silently doing the clever
  thing.

## Running locally

- `npm run dev` / `npm run build` from the **repo root** (not `frontend/`) —
  the Tauri CLI needs a cwd containing `src-tauri/`, so `npm --prefix frontend
  run tauri dev` doesn't work.
- On this machine (Wayland + WebKitGTK) two env vars are required, already set
  in the root `dev` script:
  - `GDK_BACKEND=x11` — without it, `Error 71 (Protocol error) dispatching to
    Wayland display`.
  - `WEBKIT_DISABLE_DMABUF_RENDERER=1` — without it, the window opens blank
    with `Failed to create GBM`.
