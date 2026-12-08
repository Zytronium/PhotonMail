# Photon Mail

Browse and send email at light speed with Photon Mail. A fast, native desktop 
email client built with pure Rust.

## Features

- **Amazing lightweight UI** - polished dark theme with resizable panes, keyboard navigation, search, and unread filtering
- **View and send emails** - real-time sync with IDLE, secure HTML rendering, rich compose editor, auto-discovery for popular providers, and credential storage in the OS keyring
- **IMAP accounts** - sign in to your IMAP account
- **Gmail accounts** - sign in with Google using OAuth 2.0; access tokens are refreshed automatically and never stored in the account settings file
- **Outlook and Microsoft 365 accounts** - sign in with Microsoft OAuth 2.0; IMAP and SMTP server settings are detected automatically and refresh tokens are stored in the OS keyring
- **Multiple accounts** - manage several email accounts in one window with a unified inbox view
- **New mail notifications and automatic sync** - desktop alerts for new unread messages, F5 resync, five-minute background refresh, and close-to-tray support on Linux, Windows, and macOS
- **More coming soon** - Photon Mail is early in development and is getting new features frequently. Stay tuned!

## Screenshots

**Main View**
![Photon Mail main view](readme-assets/main.png)

**Email Composer**
![Compose window](readme-assets/compose.png)

## Building

### Build Requirements

- Rust 1.90 or later
- A C compiler (for Skia/freya build dependencies)
- On Linux: `dbus` package (for keyring password storage via Secret Service)
- On Windows x86-64: the `x86_64-pc-windows-msvc` Rust toolchain and Visual Studio Build Tools with the **Desktop development with C++** workload (including the Windows SDK)

```bash
git clone https://github.com/Zytronium/PhotonMail.git
cd PhotonMail
cargo run --release
```

On Linux, manual builds need a desktop entry for the taskbar to associate the running window with its badge. Register the current build once with:

```bash
cargo run --release -- --install-desktop-entry
```

This adds a user-level `photon-mail.desktop` entry and icon only if no matching entry is already installed. Then launch Photon Mail normally; package installs already include the desktop entry.

On Windows x86-64, use the MSVC toolchain explicitly if your default is GNU:

```powershell
rustup toolchain install stable-x86_64-pc-windows-msvc
cargo +stable-x86_64-pc-windows-msvc run --release
```

For a release build without running it, replace `run` with `build`. Freya's Skia binaries for this project are not available for `x86_64-pc-windows-gnu`; a GNU build can fall back to building Skia from source and fail with a missing `skia/DEPS` file. Select the MSVC toolchain in your IDE as well, or use `rustup override set stable-x86_64-pc-windows-msvc` in the project directory to make it the default there.

## Configuration

Account settings are stored in `<config dir>/PhotonMail/accounts.json`. Passwords are stored in the OS keyring under the `PhotonMail` service and are never persisted in plain text.

Gmail sign-in uses the Google OAuth client ID for a **Desktop app**, bundled in Photon Mail. Sign-in opens Google's authorization page in your browser and returns to Photon Mail through a local loopback redirect protected with PKCE. Photon Mail sends authorization-code exchanges and refresh-token requests to the Photon Mail token proxy at `https://photon.zytronium.dev/api/google/token`; the proxy adds the Google client secret server-side and forwards the requests to Google. The app then uses the returned access token to verify the Google account and authenticate to Gmail over IMAP/SMTP with XOAUTH2. No build-time environment variable is needed for normal use; debug builds can use `PHOTON_TOKEN_PROXY_URL` to point to a local proxy during development.

Because the token proxy handles authorization codes, PKCE verifiers, and refresh tokens, these credentials pass through `photon.zytronium.dev`. The client secret is not included in the app, and the refresh token is stored locally in the OS keyring. If an account was authorized with another client, use **Reconnect Google** in its Edit Account view to obtain and save a new refresh token, then restart Photon Mail. The OAuth consent screen must include the `openid`, `email`, and `https://mail.google.com/` scopes. Google classifies full-mail access as restricted and requires OAuth app verification for public use; this scope is needed because Photon Mail supports permanently deleting messages without moving them to Trash. See Google's [desktop-app OAuth guide](https://developers.google.com/identity/protocols/oauth2/native-app) and [Gmail XOAUTH2 protocol](https://developers.google.com/workspace/gmail/imap/xoauth2-protocol).

### Microsoft Outlook and Microsoft 365 OAuth setup (developer, once)

Microsoft sign-in uses an Entra app registration owned by the Photon Mail developer. End users do not register an app, install extra tools, set environment variables, or change launch settings. The app uses the authorization-code flow with PKCE and a local browser callback; no client secret is created or shipped.

1. In the [Microsoft Entra admin center](https://entra.microsoft.com/), open **Entra ID → App registrations → New registration**. Name it `Photon Mail` and choose **Any Entra ID Tenant + Personal Microsoft accounts** so both work/school Microsoft 365 and Outlook.com accounts are supported.
2. After registering, open **Authentication → Redirect URI configuration → Add Redirect URI**. Select **Mobile and desktop applications** (also called **Public client/native**) and add `http://localhost` as a custom redirect URI. Photon Mail selects an available loopback port when it runs; see Microsoft's [current redirect URI instructions](https://learn.microsoft.com/en-us/entra/identity-platform/how-to-add-redirect-uri).
3. Add the Exchange Online delegated permissions. The Entra permission picker may return no results for **Office 365 Exchange Online**; rather than relying on that search, use Microsoft's documented [manifest method for adding API permissions](https://learn.microsoft.com/en-us/entra/identity-platform/howto-update-permissions). Open **Manifest** for the app registration (on the left sidebar, under "Manage"), find the `requiredResourceAccess` array, and add this object inside the array (preserve all existing entries), then save:

   ```json
   {
     "resourceAppId": "00000002-0000-0ff1-ce00-000000000000",
     "resourceAccess": [
       { "id": "195adc35-e27b-454b-a7ed-1ecdffa1c09f", "type": "Scope" },
       { "id": "76faac2a-0f20-42f1-928a-50de5b9dbe52", "type": "Scope" }
     ]
   }
   ```

   These entries are the Exchange Online delegated permissions `IMAP.AccessAsUser.All` and `SMTP.Send`, respectively. Confirm both appear under **API permissions** after saving. The app requests these delegated scopes plus `openid`, `profile`, `email`, and `offline_access` during sign-in. Microsoft's [Exchange OAuth instructions](https://learn.microsoft.com/en-us/exchange/client-developer/legacy-protocols/how-to-authenticate-an-imap-pop-smtp-application-by-using-oauth) explain the required Exchange permissions and scopes.

4. Copy the registration's **Application (client) ID** into `MICROSOFT_CLIENT_ID` in `src/mail/microsoft_oauth.rs`, then build and distribute Photon Mail normally. The ID is public; do not create or embed a client secret. No extra command-line flags or user-side configuration are needed.
5. Test sign-in with both an Outlook.com account and a Microsoft 365 account. Users consent during browser sign-in. If an organization's policy blocks user consent, its Microsoft 365 administrator must grant consent to the app once; the administrator may also need to enable IMAP and SMTP AUTH for affected mailboxes/tenants.

The delegated permissions let Photon Mail read and send mail as the signed-in user. Microsoft refresh-token rotations are saved to the local OS keyring. Users can replace an expired/revoked token from **Edit Account → Reconnect Microsoft**. See Microsoft's [Exchange OAuth guide](https://learn.microsoft.com/en-us/exchange/client-developer/legacy-protocols/how-to-authenticate-an-imap-pop-smtp-application-by-using-oauth) and [authorization-code flow documentation](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-auth-code-flow).

## Architecture

Photon Mail uses a two-thread architecture: the UI runs on Freya's main thread, while all IMAP I/O runs on a dedicated Tokio runtime. The UI communicates with the backend through an `async-channel` command/event pipeline, one worker per account.

```text
  UI thread (Freya)                       "photon-mail-io" thread (tokio)
  --------------------------------        --------------------------------
  AppState -- Command ----------------->  manager --> Worker (1 per account)
     ^                                                   |  sync, bodies, flags, moves
     +---------------- Event (async_channel) <--         |
                                                         + idle task: IMAP IDLE on INBOX
```

## Security

HTML emails are sanitized before rendering:

- `<script>` tags and `on*` event attributes are removed
- `javascript:` URLs are blocked
- Tracking pixels (1x1 images, invisible iframes, known tracking URLs) are stripped
- External link clicks show a confirmation dialog with a "do not show again" option per sender
- Links that embed credentials, contain hidden characters, or display a different site's URL are flagged as potentially deceptive

## License

MIT License. Copyright © 2026 Zytronium. See [LICENSE](LICENSE) for details.
