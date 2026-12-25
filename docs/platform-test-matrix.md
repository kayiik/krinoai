# Package and platform test matrix

Reference for the release targets, their artifacts and build runners, and the
repeatable build-only and install procedure for each. Installer sources are
`scripts/install.ps1` and `scripts/install.sh`; this document only describes
them.

## Targets, artifacts, and runners

| Target | Release artifact / image | Build runner | Install / onboarding runner |
| --- | --- | --- | --- |
| Windows x64 | `krino-windows-x86_64.zip` (`x86_64-pc-windows-msvc`) | GitHub-hosted `windows-latest` (`.github/workflows/release.yml`) | Windows desk for clean install, service, and onboarding; a hosted runner covers build and offline-install smoke only |
| Linux x64 | `krino-linux-x86_64.tar.gz` (`x86_64-unknown-linux-gnu`, built on `ubuntu-22.04`) | GitHub-hosted `ubuntu-22.04`, or any Linux x86_64 host | Linux host; disposable-state install and onboarding. A persistent systemd user service needs a working user session |
| macOS arm64 | `krino-macos-arm64.tar.gz` (`aarch64-apple-darwin`) | GitHub-hosted `macos-15` | Apple Silicon Mac |
| macOS x64 | `krino-macos-x86_64.tar.gz` (`x86_64-apple-darwin`) | GitHub-hosted `macos-15-intel` | Intel Mac |
| Docker amd64 | `ghcr.io/kayiik/krinoai:<tag>` `linux/amd64` (`Dockerfile`) | GitHub-hosted `ubuntu-latest` + Buildx (tag pushes) | Any host with Docker |
| Docker arm64 | `ghcr.io/kayiik/krinoai:<tag>` `linux/arm64` | GitHub-hosted `ubuntu-latest` + QEMU/Buildx (tag pushes) | arm64 Docker host; QEMU emulation proves the image builds, not that it runs natively |

Linux arm64 (non-Docker) is not a target: `scripts/install.sh` rejects it with a
build-from-source message and CI produces no such archive. Docker `linux/arm64`
is the arm64 Linux path.

## Build and installer contract

`tests/platform_matrix.py` pins the load-bearing parts of this contract.

1. **Build-only path.** `workflow_dispatch` on `release.yml` builds all four
   archives and uploads them as workflow artifacts. The `release` job (which
   generates `SHA256SUMS.txt`) and the `docker` job run only on `v*` tag pushes,
   and the Docker job publishes to GHCR. A build-only rehearsal dispatches the
   workflow for archives, generates `SHA256SUMS.txt` from the downloaded
   artifacts exactly as the `release` job does (`sha256sum krino-* >
   SHA256SUMS.txt`), and builds images locally with Buildx OCI output (below),
   without publishing an image or pushing a tag.
2. **Artifact and installer names agree.** CI produces
   `krino-windows-x86_64.zip`, `krino-macos-arm64.tar.gz`,
   `krino-macos-x86_64.tar.gz`, `krino-linux-x86_64.tar.gz`; `install.ps1`
   downloads the first, `install.sh` constructs
   `krino-<macos|linux>-<arm64|x86_64>.tar.gz` from `uname`.
3. **Offline install.** `install.sh`: `KRINO_ARCHIVE=<path>` plus an optional
   `<archive>.sha256` sidecar. `install.ps1`: `-Archive <path>` plus
   `-ChecksumFile` or a `<zip>.sha256` sidecar, and `-NoModifyPath`. Both
   installers honor `KRINO_INSTALL_DIR`. This makes the fixture matrix runnable
   without network access or a published release.
4. **Docker contract.** `Dockerfile` builds `--release --locked --bin krino` on
   `rust:1.100-bookworm`, runs on `debian:bookworm-slim`, keeps state in the
   volume `/data`, listens on port 7878, and has a healthcheck on
   `GET /api/health`. Persisted-state checks mount a named volume at `/data` and
   prove state survives container replacement; the healthcheck alone is not
   install evidence.
5. **glibc baseline.** The Linux archive is built on `ubuntu-22.04`; installs on
   newer distros do not prove that baseline. Record `ldd --version` (or the
   distro release) with Linux results.

## Offline installer fixtures

`python3 tests/platform_matrix.py` generates fixtures in a temp directory (no
network, no real release, no committed binaries) and drives the real
`scripts/install.sh` against them on POSIX:

| Fixture | Construction | Expected result |
| --- | --- | --- |
| Good archive | `krino-linux-x86_64.tar.gz` containing an executable `krino` stub printing a version, plus matching `.sha256` sidecar | Exit 0; `krino` installed mode 755 in `KRINO_INSTALL_DIR`; "Verified SHA-256" and "Ready:" in output |
| Checksum mismatch | Same archive, sidecar with a wrong hash | Non-zero exit; nothing installed |
| Missing binary | Archive containing only `README.md` | Non-zero exit ("did not contain a 'krino' binary"); nothing installed |
| Corrupt archive | Truncated gzip bytes | Non-zero exit; nothing installed |
| Missing archive | `KRINO_ARCHIVE` pointing at a nonexistent path | Non-zero exit; nothing installed |

Windows equivalents use the same fixture shapes as `.zip` with `krino.exe`
inside, driven by `install.ps1 -Archive <zip> -ChecksumFile <sums>
-NoModifyPath` with `KRINO_INSTALL_DIR` pointed at a temp dir. The fixture
generator (`tests/platform_matrix.py --make-fixtures <dir>`) writes both the
`.tar.gz` and `.zip` sets plus `SHA256SUMS.txt`.

A stub binary proves installer mechanics (extraction, checksum, placement, exit
codes) only. Candidate acceptance repeats the install with the real candidate
archive and then runs clean-state onboarding.

## Clean-state onboarding procedure

Prerequisites: the candidate binary installed by the platform procedure below,
a fresh disposable state directory, and no real CLI credentials (placeholder
runtime). Record the exact candidate commit and archive hash first.

1. Start: `krino serve --state <fresh-dir> --port <free-port>` (Windows:
   `krino.exe serve ...`). Capture the startup log.
2. `GET /api/health` returns 200 with `{"ok": true, ...}` and the candidate
   version. Health alone is not acceptance; continue.
3. Authenticate with the operator token from `<state>/operator.token` (never
   copy it into evidence). `GET /api/onboarding/scan` reports
   `onboarding_state: "pending"`, `agent_seeding: "unseeded"`.
4. `POST /api/onboarding/apply` with a placeholder primary runtime and no
   starters (assistant-only), or with the fake agent (`examples/fake_agent.rs`,
   built with `--bins --examples`) as in `tests/journeys.py` when a worker is
   needed. Expect 200; a second apply returns `409 ONBOARDING_APPLIED`.
5. Restart the process against the same state dir: health is 200 again,
   onboarding stays `applied`, and the assistant row persists.
6. Capture: candidate commit, archive SHA-256, OS/arch (`uname -a` / `winver` +
   `$env:PROCESSOR_ARCHITECTURE`), binary `--version`, each request's status
   code, and the state-dir file listing (names and sizes only, no token
   contents).

## Populated desk snapshot (upgrade and restore test data)

Prepare one populated snapshot per candidate line, generated and never
hand-edited:

1. Run clean-state onboarding with the fake agent as primary runtime plus
   Coder/Writer/Analyst starters, then create one mission and let it complete
   against the fake agent, so the database holds agents, a runtime instance,
   settings, audit rows, and a finished mission.
2. Stop the process cleanly. The snapshot is a copy of the state directory
   **excluding** `operator.token` and any `tls/` private keys; a restored desk
   mints its own token. Record a manifest: candidate commit, binary version,
   per-file SHA-256 and size (`tests/platform_matrix.py --snapshot-manifest
   <dir>` writes this and refuses to include secret-named files).
3. Restore check: unpack the snapshot into a fresh dir, start the same binary;
   health is 200, onboarding is `applied`, agents and the mission are present.
4. Upgrade check: start the new candidate against a copy of the snapshot;
   migrations run on open; repeat the restore assertions and confirm the
   version change. Rollback restores the pre-upgrade snapshot copy with the old
   binary; never roll a migrated database back in place (migrations are
   one-way, see `docs/install.md`).

## Per-platform build-only and install procedures

Common evidence for every row: candidate commit (full SHA), build command,
artifact name + SHA-256, build host/runner identity, OS/arch of the install
host, installer command + exit code, installed path, `--version` output, and
onboarding step results. No secrets in evidence.

### Windows x64

- Build-only: dispatch `release.yml` (`workflow_dispatch`) or locally
  `cargo build --release --locked --target x86_64-pc-windows-msvc --bin krino`,
  and package `krino.exe` + `README.md` as `krino-windows-x86_64.zip` exactly as
  the workflow does. `scripts/package.ps1` is the local Windows packaging path
  (its zip naming differs: `krino-<version>-windows-x64.zip`), so record which
  path produced the artifact.
- Install (offline): `.\scripts\install.ps1 -Archive .\krino-windows-x86_64.zip
  -ChecksumFile .\SHA256SUMS.txt -NoModifyPath` with `KRINO_INSTALL_DIR` set to
  a disposable dir for rehearsal; the default dir is
  `%LOCALAPPDATA%\Programs\Krino`. Then run clean-state onboarding; check the
  service with `krino service install` / `krino status` on a real desk.
- Verify: the fixture set from `--make-fixtures` plus the candidate zip,
  expecting exit 0 or non-zero per the fixture table.

### Linux x64

- Build-only: dispatch `release.yml`, or locally
  `cargo build --release --locked --target x86_64-unknown-linux-gnu --bin krino`
  and `tar -C package -czf krino-linux-x86_64.tar.gz .` with `krino` +
  `README.md` in `package/`, mirroring CI.
- Install (offline): `KRINO_ARCHIVE=./krino-linux-x86_64.tar.gz
  KRINO_INSTALL_DIR=<disposable> sh scripts/install.sh` with the `.sha256`
  sidecar or a `SHA256SUMS.txt` entry present. Then run clean-state onboarding.
  Fixtures (`tests/platform_matrix.py`) and a locally built candidate both run
  on any Linux host.
- Service: a persistent systemd user service needs a host with a working user
  bus; otherwise record foreground `serve` evidence.

### macOS arm64 and x64

- Build-only: dispatch `release.yml` (`macos-15` / `macos-15-intel` legs);
  artifacts `krino-macos-arm64.tar.gz` / `krino-macos-x86_64.tar.gz`.
- Install (offline, on the Mac): `KRINO_ARCHIVE=./krino-macos-<arch>.tar.gz
  KRINO_INSTALL_DIR=<disposable> sh scripts/install.sh`; confirm
  `file $(which krino)` matches the target arch (guards against Rosetta masking
  an x64 binary on arm64 and vice versa), then run clean-state onboarding; the
  launchd service is `krino service install` on a real desk.
- Hosted runners can additionally run the offline fixture install as a smoke
  step, which proves installer mechanics but not desk onboarding.

### Docker amd64 and arm64

- Build-only (no publish, no tag):
  `docker buildx build --platform linux/amd64 --output type=oci,dest=krino-amd64.tar .`
  and the same with `linux/arm64` / `krino-arm64.tar`; record the OCI manifest
  digest from buildx metadata and each tar's SHA-256.
- Install/run: `docker load -i krino-<arch>.tar` (or build directly),
  `docker run -d --name krino-test -v krino-data:/data -p 7878:7878 <image>`,
  wait for the healthcheck, run clean-state onboarding against
  `http://127.0.0.1:7878`, then `docker rm -f krino-test` and re-run with the
  same volume to prove persisted state (onboarding still `applied`). Record
  `docker version`, host arch, and image digest.
- Native arm64 evidence needs an arm64 Docker host; a QEMU build-only run works
  on any Docker host.

## Deterministic verification

```sh
python3 tests/platform_matrix.py
```

Offline; asserts the CI matrix, artifact/installer name agreement, Docker
contract, and the offline installer fixture outcomes above, including a negative
control (a mutated workflow copy must be rejected). It does not dispatch CI,
publish anything, or touch installer source.
