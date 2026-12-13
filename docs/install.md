# Install and first run

Krino runs on Windows, macOS and Linux. The prebuilt releases target
Windows x86_64, macOS arm64/x86_64 and Linux x86_64. Building from source needs
Rust **1.100 or newer** (the code uses `Child::main_thread_handle`, stable in
1.100).

## Windows

### One-line installer

```powershell
irm https://raw.githubusercontent.com/kayiik/krinoai/main/scripts/install.ps1 | iex
```

The installer downloads `krino-windows-x86_64.zip`, verifies its SHA-256 against
`SHA256SUMS.txt` when present, and installs `krino.exe` to
`%LOCALAPPDATA%\Programs\Krino`. Override with `KRINO_VERSION` (for example
`v0.7.0`), `KRINO_INSTALL_DIR`, `KRINO_REPO` or `KRINO_ARCHIVE`.

### From source

```powershell
cargo install --path . --locked
```

### Manual archive

Download `krino-windows-x86_64.zip` from GitHub Releases, verify it against
`SHA256SUMS.txt`, extract `krino.exe`, and put its folder on `PATH`.

```powershell
Get-FileHash .\krino-windows-x86_64.zip -Algorithm SHA256
Get-Content .\SHA256SUMS.txt
```

## macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/kayiik/krinoai/main/scripts/install.sh | sh
```

The installer places `krino` in `~/.local/bin`. Check the archive on any
platform with:

```sh
sha256sum -c SHA256SUMS.txt
```

## First 10 minutes

Do the setup and CLI sign-ins **before** handing Krino to the background service.
On Windows the service runs as S4U (non-interactive, no desktop), so a CLI that
still needs a browser login cannot finish it from session 0.

1. **Start the desk in your own session.**

   ```powershell
   krino serve --open
   ```

   The first visit asks for an access code. That code protects the desk and is
   stored as a salted PBKDF2 hash.

2. **Finish the setup wizard.** The wizard only detects what is already
   installed; it never downloads a CLI, edits `PATH` or captures credentials.

   - **Find your CLI** lists the runtimes Krino can see (`opencode`, Copilot CLI,
     Agency, an existing OpenCode server, or a custom ACP CLI), with the path,
     version and the login command to run if needed.
   - **Primary runtime** picks the runtime the Krino assistant uses. If nothing
     is installed you can create a placeholder runtime now and point it at the
     CLI later.
   - **Agents** optionally creates Coder, Writer and Analyst. The assistant is
     always created. Skipping every starter card is valid: the desk runs
     Assistant-only and missions stay disabled until you add a worker.

   Every agent is bound to a runtime instance. Manage instances in
   **Settings → Runtimes**. Full details, states and the API are in
   [`onboarding.md`](onboarding.md).

3. **Sign in to the CLIs you plan to use** in a normal terminal before the
   service handover, for example `opencode auth login` or the Copilot CLI login.

4. **Hand the desk to the background service.**

   ```powershell
   krino service install
   krino status
   ```

   `krino status` reports the desk URL, whether it is running, and
   `Service: installed`. The logon task starts Krino without a console window
   and restarts it on failure. On macOS and Linux the same commands manage the
   launchd agent or systemd user unit; sign-ins still belong in your desktop
   session for the same reason.

5. **Open the desk** at <http://127.0.0.1:7878/>. The browser session lasts
   30 days.

State lives in `%LOCALAPPDATA%\Krino` on Windows and `~/.local/share/krino` on
macOS/Linux. `krino serve --state <dir> --port <port>` runs a separate instance.

## Windows Defender false positive

An unsigned `krino.exe` plus a logon task that restarts on failure can be flagged
as `Behavior:Win32/Persistence.A!ml`. The behavior is the persistence mechanism,
not malware. Until the release binaries are Authenticode-signed:

```powershell
# Elevated PowerShell (Run as administrator)
Add-MpPreference -ExclusionPath "$env:LOCALAPPDATA\Programs\Krino"
Add-MpPreference -ExclusionProcess "krino.exe"
```

Remove them with `Remove-MpPreference -ExclusionPath ...` and
`Remove-MpPreference -ExclusionProcess "krino.exe"`.

Please also submit the file to Microsoft as a false positive so the signature
can be corrected:
<https://www.microsoft.com/en-us/wdsi/filesubmission>.

## Upgrade

```powershell
krino service stop
# run the installer again, or: cargo install --path . --locked --force
krino service start
```

The database migrates itself on start; migrations are one-way and idempotent.
Back up `%LOCALAPPDATA%\Krino` (or the `--state` folder) before a major upgrade.

## Uninstall

```powershell
krino service uninstall
```

Then remove the binary (`%LOCALAPPDATA%\Programs\Krino` or the Cargo bin
directory). Delete `%LOCALAPPDATA%\Krino` only if you also want to remove the
database, access code, MCP keys and workspaces.

## Troubleshooting

- **Port already in use:** `krino serve --port 7879`, or stop the other process.
- **Service installed but the desk is down:** `krino status`, then
  `krino service start`.
- **A CLI is missing in the wizard:** run Rescan after installing it, or type the
  executable path directly.
- **MCP clients cannot connect:** see [`mcp-access.md`](mcp-access.md). Keys are
  per client and can be revoked one at a time.

For Linux workers running native CLIs, see [relay installation and pairing](relay.md).
