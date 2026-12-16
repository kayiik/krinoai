# Linux worker setup

Use the relay for a Linux host that runs a native agent CLI. A direct OpenCode Server can continue to receive ordinary prompts without a relay. Run the relay as a dedicated unprivileged user with access only to the intended repositories. Keep the native CLI login on the worker.

## Install and start

Use a Linux x86_64 archive and checksums from the same trusted candidate. For a local archive, copy its SHA256SUMS.txt alongside it with the suffix shown below. The installer replaces only the selected executable. For a release download, omit KRINO_ARCHIVE and supply KRINO_VERSION.

```sh
cp SHA256SUMS.txt krino-linux-x86_64.tar.gz.sha256
KRINO_COMPONENT=krino-relay KRINO_ARCHIVE="$PWD/krino-linux-x86_64.tar.gz" sh scripts/install.sh
install -Dm644 deploy/krino-relay.service "$HOME/.config/systemd/user/krino-relay.service"
systemctl --user daemon-reload
systemctl --user enable --now krino-relay
systemctl --user status krino-relay
```

The service uses the default installation directory and a dedicated state directory. Adjust the unit for a custom binary path. For operation across logouts, the host administrator can enable user lingering. After an upgrade, restart the unit and check its status.

## Pair and revoke

1. On the worker, run `~/.local/bin/krino-relay key --state "$HOME/.local/share/krino-relay" --label desk`. Store the one-time value in the desk's secret manager. Never copy the TLS private key or the desk operator token.
2. Copy the public `~/.local/share/krino-relay/tls/cert.pem` through a trusted channel. The default certificate covers loopback. Maintain a private forward such as `ssh -NT -L 127.0.0.1:17879:127.0.0.1:7879 worker` from the desk, or use an authenticated private route and a certificate matching the worker name. Give each forwarded worker a distinct local port.
3. On the desk, register `krino machine --name worker-a --url https://127.0.0.1:17879 --tls-cert /trusted/worker-a.pem --secret-env KRINO_WORKER_A_KEY`. Supply that variable to the desk process through its service environment. Create a relay runtime with the returned machine ID, absolute CLI and working directory paths. Use a separate pairing and credential per worker.
4. Restart the worker with `systemctl --user restart krino-relay`. Verify that the same desk can reconnect and the certificate matches. A changed identity requires verification before re-pairing.
5. To cut access on the worker, use `~/.local/bin/krino-relay key --state "$HOME/.local/share/krino-relay" --revoke desk`. Verify the old credential fails, then remove the machine from the desk after retiring its runtimes. To retire the service, run `systemctl --user disable --now krino-relay`. This leaves state in place.

The default service binds only to loopback. A relay key authorizes native CLI launches on the worker. Keep it separate from operator credentials and give agents only their own session tools.

## Local acceptance checks

Build both binaries and the fake CLI with `cargo build --locked --bins --examples`.
Run the following from the repository root on Linux. Use an OpenCode 2.x
executable that supports `run --standalone`.

```sh
python3 tests/relay_package.py target/debug/krino-relay
python3 tests/relay_collaboration.py
python3 tests/relay_opencode.py --opencode /absolute/path/to/opencode
```

The last check repeats the two-worker delegation test and launches the
actual OpenCode executable against a local scripted provider. It requires
the model to see a unique mission value via the state tool and report it
back through MCP. Both checks wait for clean worker exits. The TLS relay
processes run on the same host. Repeat the pairing and collaboration
scenario across independent machines before claiming a multi-host result.

To test direct dispatch separately, run
`python3 tests/opencode_pair.py --opencode /absolute/path/to/opencode`.
The check starts two authenticated OpenCode servers with separate temporary
Git repositories and scripted providers. It restarts the desk, sends two
overlapping assignments and inspects each resulting file without executing
it. Both providers claim success. Exactly one file must be correct. The
check also stops one server and verifies that the surviving one still works.
It exercises the server protocol and file tools without live model inference.

Add `--workers 8` to rehearse a larger batch. This checks all eight file
edits and expects two deliberate errors. Register all project paths before
dispatch. Adding projects during launch can change the approval context and
put work on hold. Keep the approval check enabled. The test sets the desk
concurrency limit to match the number of disposable workers.

## Repeatable two-container pairing check

`tests/relay_containers.py` recreates an independent pair for #16/#17:
desk on host loopback, two worker containers with separate networks,
state volumes, workspaces, keys and certificates, published only on
distinct loopback ports. It proves pairing, scope/expiry/revocation,
and #17 live collaboration: worker A reads its mission, reports
progress, delegates to B, messages B, and receives B's question and
result during the same run (exactly one run per session), with the
desk showing both sessions, the matching replies, B's artifact ref
and file hash, mission/session IDs, and the authorized model receipt
(`scripted-free`: a scripted fake CLI, no provider inference). Direct
dispatch is exercised separately, and an assignment requiring
in-session worker tools on a dispatch-only relay runtime is rejected
before launch (`409 WORKER_TOOLS_REQUIRED`, no mission or session
created). It then proves restart identity, disconnect/reconnect and
selective revocation, and removes all disposable resources. CI runs
it as the `relay-pairing` workflow on staging PRs/pushes and manual
dispatch. This is same-runner containers, not multi-host proof.
