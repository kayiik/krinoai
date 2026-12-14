# Package and platform test matrix (issue #10)

Preparation for the M5 candidate matrix (#25–#32). This document maps every
target to an authorized runner or an explicit gap, and records the repeatable
build-only and install procedure, test data, and results to capture per
platform. It was reviewed against the existing installer and CI commands at
staging `a7d9c864a17dc4e7a0761f9d020dba9d8d4671dc`.

Installer source is owned by #7 (`scripts/install.ps1`) and #8
(`scripts/install.sh`); this matrix only reads those scripts. Clean-install
verification evidence is owned by #15.

## Targets, runners, and gaps

| Target | Release artifact / image | Build runner | Install / onboarding runner | Status |
| --- | --- | --- | --- | --- |
| Windows x64 | `krino-windows-x86_64.zip` (`x86_64-pc-windows-msvc`) | GitHub-hosted `windows-latest` (`.github/workflows/release.yml`) | Real Windows desk required for clean install, S4U service, and onboarding (#27) | Build: available. Desk: **gap** — no accessible/paired Windows host (recorded in #12, owner: Abdul). A hosted runner proves build + offline-install smoke only, not desk onboarding. |
| Linux x64 | `krino-linux-x86_64.tar.gz` (`x86_64-unknown-linux-gnu`, built on `ubuntu-22.04`) | GitHub-hosted `ubuntu-22.04`; also this Muse Linux VM (Ubuntu 24.04, x86_64) | This VM for disposable-state install/onboarding (#26); persistent systemd user service unconfirmed here (no user bus, per #12) | Available now. Service persistence: **gap** on this VM. |
| macOS arm64 | `krino-macos-arm64.tar.gz` (`aarch64-apple-darwin`) | GitHub-hosted `macos-15` | No Mac available to the agents (#28) | Build: available. Desk: **gap** — owner: Abdul (provide a Mac or run the check there). |
| macOS x64 | `krino-macos-x86_64.tar.gz` (`x86_64-apple-darwin`) | GitHub-hosted `macos-15-intel` | No Intel Mac available to the agents (#28) | Build: available. Desk: **gap** — owner: Abdul. Note `macos-15-intel` is the last Intel image line; if GitHub retires it, this target needs a cross-compile or self-hosted replacement before #25 freezes. |
| Docker amd64 | `ghcr.io/kayiik/krinoai:<tag>` `linux/amd64` (`Dockerfile`) | GitHub-hosted `ubuntu-latest` + Buildx (tag pushes only today) | Any host with Docker; none in this VM (`docker: command not found`, verified 2026-12-14) | **Gap here** — dependency: a Docker host or an authorized Actions run. Runnable check below. |
| Docker arm64 | `ghcr.io/kayiik/krinoai:<tag>` `linux/arm64` | GitHub-hosted `ubuntu-latest` + QEMU/Buildx (tag pushes only today) | arm64 host, or QEMU emulation for smoke only (#29 requires persisted-state evidence; emulation does not prove native arm64) | **Gap here** — dependency: arm64 Docker host (owner: Abdul) for native evidence; QEMU build-only check below. |

There are no self-hosted Actions runners registered for this repository
(`GET /repos/kayiik/krinoai/actions/runners` → `total_count: 0`, checked
2026-12-14), so every "GitHub-hosted" entry above is the only CI runner
available, and dispatching it consumes Actions minutes — an authorized
maintainer decision, not something this preparation does.

Linux arm64 (non-Docker) is intentionally not a target: `scripts/install.sh`
rejects it with a build-from-source message and CI produces no such archive.
Docker `linux/arm64` is the arm64 Linux path.

## Review against existing installer and CI commands

Findings from reading `.github/workflows/release.yml`, `scripts/install.sh`,
`scripts/install.ps1`, `scripts/package.ps1`, and `Dockerfile` at the staging
commit above. `tests/platform_matrix.py` pins the load-bearing parts of this
review so a later edit that breaks the mapping fails deterministically.

1. **Build-only path exists for archives, not for Docker or checksums.**
   `workflow_dispatch` on `release.yml` builds all four archives and uploads
   them as workflow artifacts, but the `release` job (which generates
   `SHA256SUMS.txt`) and the `docker` job run only on `v*` tag pushes, and
   the Docker job publishes to GHCR. A build-only rehearsal (#25, #30) must
   therefore: dispatch the workflow for archives, generate `SHA256SUMS.txt`
   from the downloaded artifacts exactly as the `release` job does
   (`sha256sum krino-* > SHA256SUMS.txt`), and build images locally with
   Buildx OCI output (below) — never publish an image or push a tag to
   obtain evidence.
2. **Artifact names and installer asset names agree.** CI produces
   `krino-windows-x86_64.zip`, `krino-macos-arm64.tar.gz`,
   `krino-macos-x86_64.tar.gz`, `krino-linux-x86_64.tar.gz`;
   `install.ps1` downloads the first, `install.sh` constructs
   `krino-<macos|linux>-<arm64|x86_64>.tar.gz` from `uname`. The verifier
   asserts this agreement.
3. **Known installer defects are already owned elsewhere.** Windows checksum
   failure being swallowed on the download path is #7; POSIX silently
   skipping checksum verification when no SHA-256 tool exists is #8. The
   offline fixtures below exercise the local-archive paths, which do verify
   when a checksum sidecar/file is supplied, and must keep passing after
   #7/#8 land.
4. **Offline install is supported on both installers.**
   `KRINO_ARCHIVE=<path>` (+ optional `<archive>.sha256` sidecar) for
   `install.sh`; `-Archive <path>` (+ `-ChecksumFile` or `<zip>.sha256`
   sidecar) and `-NoModifyPath` for `install.ps1`. Install dir overrides:
   `KRINO_INSTALL_DIR` on both. This is what makes the fixture matrix
   runnable without network or a published release.
5. **Docker contract.** `Dockerfile` builds `--release --locked --bin krino`
   on `rust:1.100-bookworm`, runtime `debian:bookworm-slim`, state volume
   `/data`, port 7878, healthcheck `GET /api/health`. Persisted-state checks
   (#29) must mount a named volume at `/data` and prove state survives
   container replacement; the healthcheck alone is not install evidence
   (per #9).
6. **glibc baseline.** Linux archive is built on `ubuntu-22.04`; install
   checks on newer distros do not prove the 22.04 baseline. Record
   `ldd --version` (or distro release) with Linux results.

## Offline installer fixtures

`python3 tests/platform_matrix.py` generates fixtures in a temp directory
(no network, no real release, no committed binaries) and drives the real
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
-NoModifyPath` with `KRINO_INSTALL_DIR` pointed at a temp dir. They are
runnable on the Windows desk / `windows-latest` runner when available
(dependency below); the fixture generator in `tests/platform_matrix.py
--make-fixtures <dir>` writes both the `.tar.gz` and `.zip` sets plus
`SHA256SUMS.txt` so the Windows run needs no extra preparation.

A stub binary proves installer mechanics (extraction, checksum, placement,
exit codes) only. Candidate acceptance (#26–#29) must repeat the install
with the real candidate archive and then run clean-state onboarding.

## Clean-state onboarding procedure (per platform)

Prerequisites: candidate binary installed by the platform procedure below,
a fresh disposable state directory, and no real CLI credentials needed
(placeholder runtime). Record the exact candidate commit and archive hash
first.

1. Start: `krino serve --state <fresh-dir> --port <free-port>` (Windows:
   `krino.exe serve ...`). Capture startup log.
2. `GET /api/health` → 200 with `{"ok": true, ...}` and the candidate
   version. Health alone is not acceptance; continue.
3. Authenticate with the operator token from `<state>/operator.token`
   (never copy it into evidence). `GET /api/onboarding/scan` →
   `onboarding_state: "pending"`, `agent_seeding: "unseeded"`.
4. `POST /api/onboarding/apply` with a placeholder primary runtime and no
   starters (assistant-only) — or with the fake agent
   (`examples/fake_agent.rs`, built `--bins --examples`) as in
   `tests/journeys.py` when a worker is needed. Expect 200; a second apply
   must return `409 ONBOARDING_APPLIED`.
5. Restart the process against the same state dir; health 200 again,
   onboarding stays `applied`, assistant row persists.
6. Capture: candidate commit, archive SHA-256, OS/arch (`uname -a` /
   `winver` + `$env:PROCESSOR_ARCHITECTURE`), binary `--version`, each
   request's status code, and the state-dir file listing (names/sizes only,
   no token contents).

## Populated desk snapshot (upgrade / restore test data)

For #31 (upgrade, backup, rollback), prepare one populated snapshot per
candidate line, generated — never hand-edited — as follows:

1. Run clean-state onboarding (above) with the fake agent as primary runtime
   plus Coder/Writer/Analyst starters, then create one mission and let it
   complete against the fake agent, so the database holds agents, a runtime
   instance, settings, audit rows, and a finished mission.
2. Stop the process cleanly. Snapshot = copy of the state directory
   **excluding** `operator.token` and any `tls/` private keys; a restored
   desk must mint its own token. Record a manifest: candidate commit,
   binary version, per-file SHA-256 and size
   (`tests/platform_matrix.py --snapshot-manifest <dir>` writes this and
   refuses to include secret-named files).
3. Restore check: unpack the snapshot into a fresh dir, start the same
   binary, health 200, onboarding `applied`, agents/mission still present.
4. Upgrade check (#31): start the *new* candidate against a copy of the
   snapshot; migrations run on open; repeat the restore assertions plus
   version change. Rollback = restore the pre-upgrade snapshot copy with
   the old binary; never roll a migrated database back in place
   (migrations are one-way, per `docs/install.md`).

## Per-platform build-only and install procedures

Common evidence for every row: candidate commit (full SHA), build command,
artifact name + SHA-256, build host/runner identity, OS/arch of the install
host, installer command + exit code, installed path, `--version` output,
onboarding step results, and any gap encountered. No secrets in evidence.

### Windows x64 (#27)

- Build-only: dispatch `release.yml` (`workflow_dispatch`) or locally
  `cargo build --release --locked --target x86_64-pc-windows-msvc --bin krino`,
  package `krino.exe` + `README.md` as `krino-windows-x86_64.zip` exactly as
  the workflow does; `scripts/package.ps1` is the local Windows packaging
  path (its own zip naming differs — `krino-<version>-windows-x64.zip` —
  so record which path produced the artifact).
- Install (offline): `.\scripts\install.ps1 -Archive .\krino-windows-x86_64.zip
  -ChecksumFile .\SHA256SUMS.txt -NoModifyPath` with `KRINO_INSTALL_DIR` set
  to a disposable dir for rehearsal; default dir
  `%LOCALAPPDATA%\Programs\Krino` for the real desk check. Then
  clean-state onboarding; service check `krino service install` /
  `krino status` on the real desk only.
- Gap/dependency: real Windows desk access — owner Abdul (#12). Runnable
  check when available: the fixture set from `--make-fixtures` plus the
  candidate zip, commands above, expecting exit 0 / non-zero per fixture
  table.

### Linux x64 (#26)

- Build-only: dispatch `release.yml`, or locally
  `cargo build --release --locked --target x86_64-unknown-linux-gnu --bin krino`
  and `tar -C package -czf krino-linux-x86_64.tar.gz .` with `krino` +
  `README.md` in `package/`, mirroring CI.
- Install (offline): `KRINO_ARCHIVE=./krino-linux-x86_64.tar.gz
  KRINO_INSTALL_DIR=<disposable> sh scripts/install.sh` with the `.sha256`
  sidecar or `SHA256SUMS.txt` entry present. Then clean-state onboarding.
  Runnable today on this VM with fixtures (`tests/platform_matrix.py`) and
  with a locally built candidate.
- Gap: persistent systemd user service unconfirmed on this VM (no user
  bus) — dependency: a Linux host with a working user session, or accept
  foreground `serve` evidence for #26 and record the service gap.

### macOS arm64 and x64 (#28)

- Build-only: dispatch `release.yml` (`macos-15` / `macos-15-intel` legs);
  artifacts `krino-macos-arm64.tar.gz` / `krino-macos-x86_64.tar.gz`.
- Install (offline, on the Mac): `KRINO_ARCHIVE=./krino-macos-<arch>.tar.gz
  KRINO_INSTALL_DIR=<disposable> sh scripts/install.sh`; confirm
  `file $(which krino)` matches the target arch (guards against Rosetta
  masking an x64 binary on arm64 and vice versa), then clean-state
  onboarding; launchd service via `krino service install` on a real desk.
- Gap/dependency: arm64 and Intel Mac access — owner Abdul. Runnable check
  when available: commands above per arch; hosted runners can additionally
  run the offline fixture install as a smoke step, which proves installer
  mechanics but not desk onboarding.

### Docker amd64 and arm64 (#29)

- Build-only (no publish, no tag):
  `docker buildx build --platform linux/amd64 --output type=oci,dest=krino-amd64.tar .`
  and the same with `linux/arm64` / `krino-arm64.tar`; record the OCI
  manifest digest from buildx metadata and each tar's SHA-256.
- Install/run: `docker load -i krino-<arch>.tar` (or build directly),
  `docker run -d --name krino-test -v krino-data:/data -p 7878:7878 <image>`,
  wait for healthcheck, run clean-state onboarding against
  `http://127.0.0.1:7878`, then `docker rm -f krino-test` and re-run with
  the same volume to prove persisted state (onboarding still `applied`).
  Record `docker version`, host arch, and image digest.
- Gap/dependency: no Docker in this VM; native arm64 evidence needs an
  arm64 Docker host (owner Abdul). QEMU build-only is runnable on any
  Docker host and proves the image builds, not that it runs natively.

## Deterministic verification of this preparation

```sh
python3 tests/platform_matrix.py
```

Offline; asserts the CI matrix, artifact/installer name agreement, Docker
contract, and the offline installer fixture outcomes above, including a
negative control (a mutated workflow copy must be rejected). It does not
dispatch CI, publish anything, or touch installer source.
