# Security

How secrets and mail data are handled today, and what is planned. Reasons: [decisions.md](decisions.md) ADR-015 to ADR-018, ADR-025.

## 1. Assets

| Asset | Where it lives | Sensitivity |
|---|---|---|
| Google OAuth client id and secret | `~/.config/dev.patra.app/google_client.json` (user-created) | Medium. The "secret" of a Desktop client is not truly secret, but keep it private. README says `chmod 600`. |
| Refresh token | OS keystore (Secret Service), entry `dev.patra.app` / `gmail:<account_id>` | High. Gives mailbox read access. |
| Access token | Process memory only (`Api.access_token`, inside the cached session per account) | High, short-lived (about 1 hour). |
| `needs_login` flag | `sync_state` (SQLite), per account | Low. Says only that Google rejected the sign-in. |
| Mail metadata | `patra.db` (SQLite, unencrypted) | High (privacy). |
| PKCE verifier, `state` | Process memory during login | Single use. |

## 2. Authentication flow protections

| Threat | Mitigation | Code |
|---|---|---|
| Authorization code intercepted | PKCE S256: code is useless without the verifier | `oauth::Pkce`, `exchange_code` |
| Forged redirect / CSRF | Random `state` compared on return; mismatch gives 400 and an error | `oauth::wait_for_code` |
| Other local processes reading the redirect | Loopback on `127.0.0.1` with an OS-chosen random port, accepted once | `gmail_login` |
| Hanging login | 5-minute overall timeout; 5 s read timeout per connection; 8 KB request cap | `LOGIN_TIMEOUT`, `READ_TIMEOUT` |
| Renewing the wrong account (a different Google account chosen in "Sign in again") | `login_hint` preselects the expected account; the returned email is checked before anything is saved; a mismatch is `wrong_account` and nothing is stored. The wrong token stays in memory only and is dropped, not revoked (revoking might hit an account added earlier with that email; UNVERIFIED). | `oauth::auth_url`, `check_signed_in_as` |
| Two sign-ins at once (two loopback listeners, mixed-up state) | `LoginLock`: a second `gmail_login` fails with `busy` | `gmail::session::LoginLock` |
| Lost refresh token | Always request `access_type=offline` + `prompt=consent` | `auth_url` |
| Token left behind on sign-out | Revoke at Google (best effort), delete keystore entry, delete local rows, drop the cached session. Sign-out holds the account lock, so it cannot overlap a sync. | `gmail_logout` |
| Rejected token keeps being retried | Google `invalid_grant` sets `needs_login`, drops the session, and unified sync skips the account until a new sign-in | `mark_needs_login`, `sync_account` |

`wait_for_code` serves only `GET /`. Other paths (favicon) get 404 without consuming the login.

## 3. Scope

`gmail.readonly` only. The app cannot send, delete, or modify mail. Adding `gmail.modify` or `gmail.send` needs re-consent (planned for actions and compose).

## 4. Secret handling in code

- `ClientConfig` has no `Debug` derive, so it cannot be printed by accident.
- `From<reqwest::Error>` uses `without_url()`, so URLs (which can carry codes or tokens in query strings) are not put into error text.
- Gmail error bodies are logged at warn/debug level for diagnosis and are not returned to the UI.
- Refresh token is serialized as JSON into the keystore only.
- Tests cannot reach Google: base and revoke URLs are unresolvable hosts in test builds (ADR-024).

## 5. Known gaps

| Gap | Impact | Plan |
|---|---|---|
| `tauri.conf.json` has `"csp": null` | The app page has no Content Security Policy. Today the UI renders only trusted text, so low risk. Must be fixed before rendering mail. | Set a strict CSP in Phase 3. |
| SQLite database not encrypted | Anyone with file access can read headers and snippets | Not planned; rely on disk encryption. Document if that changes. |
| Keystore only on Linux | No secure storage on Android, macOS, Windows | Needed before Android works. |
| A wrong-account sign-in leaves an unused grant at Google | The user authorized Patra for the other account; nothing is stored locally, but the grant remains until removed in their Google account settings | Accepted (ADR-034). |
| `google_client.json` permissions are advice only | A world-readable file leaks the client secret | Could check permissions at load. |
| `open_browser` uses `xdg-open` with the URL as an argument (no shell) | No injection, since arguments are not shell-parsed | none |

## 6. Rendering mail (planned, ADR-025)

Not built. Intended design:

1. Store raw HTML. Sanitize at render time with `ammonia`.
2. Render in a sandboxed iframe: `srcdoc`, `sandbox` without `allow-scripts`, CSP `default-src 'none'`, `style-src 'unsafe-inline'`.
3. Block remote images by default (tracking pixels). Per-sender "always load" allow list.
4. Links open in the system browser. Show the real URL if it differs from the link text.
5. `cid:` images resolved locally from attachments.
6. Plain-text fallback when sanitizing fails or HTML is empty.

## 7. Data deletion

Sign out removes: keystore entry, Google grant (revoke), and every row for that account (`delete_account`). To start over completely, delete `~/.local/share/dev.patra.app/patra.db`; Patra recreates it.

## 8. Reporting and review checklist

When touching auth, storage, logging, or rendering, check:
- [ ] No token, secret, or full URL is logged or returned in an error.
- [ ] New keystore entries are removed on sign-out (per account).
- [ ] New per-account secrets or flags are deleted by `delete_account` (they live in `sync_state` or the keystore).
- [ ] New network calls go through `Api::get` (retry, pacing, 401 handling).
- [ ] New files holding secrets are listed in section 1.
- [ ] Update this file.
