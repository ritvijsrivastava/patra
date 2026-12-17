# Patra

A local-first email client for Linux and Android, built with Tauri (Rust) and SvelteKit.
Gmail first, Fastmail (JMAP) later. Design notes are in [PLAN.md](PLAN.md). Architecture, schema, data flow and decisions are in [docs/](docs/README.md).

Status: early development. On Linux you can sign in with one or more Gmail accounts, sync message headers into a local SQLite database, browse them in a list (all accounts together, or one account), and open a message in a reading pane next to the list. The first time you open a message its body is downloaded and stored; after that it opens offline. HTML mail is sanitized and shown in a sandbox with remote images blocked until you press Load images. You can search all stored mail (pieces of words, accents and case ignored, `from:` `to:` `subject:` filters, best match, newest or oldest first); full text covers the messages you opened. You can archive, move to Trash and restore, star, mark read or unread, and mark as spam from the reading pane; starred mail is pinned in a Starred section. Actions work offline: they change the local copy at once and are sent to Gmail when the connection is back. You can select many messages and act on all of them (every action shows an Undo for 5 seconds, and changes reach Gmail only after that), save an attachment or all of a message's attachments to your Downloads folder, and see the pictures that mail carries inside itself. Not yet: permanent delete, keyboard shortcuts for actions, compose (so no sending attachments).

## Gmail setup (bring your own Google credentials)

Patra ships no Google credentials. You create your own, which takes about 10 minutes.

1. In [Google Cloud Console](https://console.cloud.google.com/), create a project.
2. APIs & Services → Library → enable **Gmail API**.
3. Google Auth Platform → set up the app: name, support email, audience **External**.
4. Data Access → add the scope `https://www.googleapis.com/auth/gmail.modify` (read mail and change labels: archive, trash, star, read state; it cannot send mail or delete it permanently). If you set Patra up earlier with `gmail.readonly`, add this scope too, then use **Sign in again** for each account.
5. Audience → add your Gmail address under **Test users**.
   (In "Testing" status, Google expires the sign-in every 7 days. Publishing the app, which stays unverified, avoids that.)
6. Clients → create a client of type **Desktop app**, then download its JSON.
7. Save it where Patra looks for it:
   ```
   mkdir -p ~/.config/dev.patra.app
   mv ~/Downloads/client_secret_*.json ~/.config/dev.patra.app/google_client.json
   chmod 600 ~/.config/dev.patra.app/google_client.json
   ```

Google shows an "unverified app" warning at first sign-in. Click Advanced, then continue.

If Google shows "Something went wrong" (`accounts.google.com/info/unknownerror`) and your console settings are correct,
open the sign-in link in a private window. A browser extension or a multi-account session can cause it.

## Sync

Press **Sync Inbox** after signing in. In the "All accounts" view it syncs every account at once; pick one account's tab to sync only that account. The first sync downloads the header (sender, recipients, subject, date, labels, snippet) of every Inbox message, newest first.
If you close the app halfway, the next sync continues where it stopped. Later syncs only fetch what changed.
If Gmail has forgotten the change history (after a long absence), Patra re-reads the stored mail and the Inbox to repair the local copy.

Other folders (Archive, Sent, Drafts, Spam, Trash) sync only when you pick them in the folder menu and press **Sync**. Archive is mail in none of Inbox, Sent and Drafts.
Bodies are not downloaded yet.

Files (Linux):
- Database: `~/.local/share/dev.patra.app/patra.db` (delete it to start over; Patra recreates it)
- Sign-in: Secret Service keystore, one entry per account
- Logs: printed to the terminal in `npm run tauri dev`, and written to the app log directory

Add more accounts with **+ Add account**. Sign out (shown in an account's tab) removes that account and all its local mail. If Google stops accepting a saved sign-in, the account shows "sign in needed" and keeps its stored mail; use **Sign in again**.

Offline: the app starts and shows stored mail. Syncing and signing in show a "not connected to the internet" message.

## Develop

Requires Rust, Node 22.17 or newer, the Tauri Linux prerequisites, and a Secret Service keystore (KWallet or GNOME Keyring).

```
npm install
npm run tauri dev
cd src-tauri && cargo test
```

Android: `npm run tauri android dev` (needs the Android SDK, NDK and JDK 17 or newer).
