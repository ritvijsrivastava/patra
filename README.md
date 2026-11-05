# Patra

A local-first email client for Linux and Android, built with Tauri (Rust) and SvelteKit.
Gmail first, Fastmail (JMAP) later. Design notes are in [PLAN.md](PLAN.md).

Status: early development. Read-only Gmail sign-in works on Linux.

## Gmail setup (bring your own Google credentials)

Patra ships no Google credentials. You create your own, which takes about 10 minutes.

1. In [Google Cloud Console](https://console.cloud.google.com/), create a project.
2. APIs & Services → Library → enable **Gmail API**.
3. Google Auth Platform → set up the app: name, support email, audience **External**.
4. Data Access → add the scope `https://www.googleapis.com/auth/gmail.readonly`.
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

## Develop

Requires Rust, Node 22.17 or newer, the Tauri Linux prerequisites, and a Secret Service keystore (KWallet or GNOME Keyring).

```
npm install
npm run tauri dev
cd src-tauri && cargo test
```

Android: `npm run tauri android dev` (needs the Android SDK, NDK and JDK 17 or newer).
