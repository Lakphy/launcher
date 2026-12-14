# Launcher daemon

`launcher-daemon` runs the native Launcher CLI. The platform package includes
the CLI, service manager and worker. Installing the package alone leaves the
service stopped and unregistered. The desktop app and provider CLIs are separate.

Use Node.js 22.15 or later on the 22.x line, or Node.js 24 or later.
Supported targets are Apple Silicon macOS and Linux x64 or arm64 with glibc
(Ubuntu 22.04 build baseline). Use native arm64 Node on Apple Silicon.
The entry point uses Node's [process.execve](https://nodejs.org/docs/latest-v22.x/api/process.html#processexecvefile-args-env)
to pass control to Rust. There are no install scripts or runtime downloads.

## Local packages

The source workspace contains a private template. Build all three binaries
and pack them on each target OS and architecture.

```sh
cargo build --locked --release -p launcher-daemon --bin launcher-daemon-cli --bin launcher-daemon \
  -p launcher-manager --bin launcher-manager
bun scripts/package-daemon.ts
bun scripts/test-daemon-package.ts
```

To package artifacts from another build directory, pass `--cli <path>`,
`--manager <path>` and `--worker <path>`. Both scripts accept `--out <directory>`, defaulting to
`dist/daemon`. Use signed artifacts for distribution. Local packing checks
the target, versions and hashes. It does not sign, notarize or publish files.

For a local install, pass both the main and matching platform tarball to
`npm install --offline --ignore-scripts` in an empty npm project. Run
`./node_modules/.bin/launcher-daemon --version --json`. If an installation
omits optional dependencies, the command reports the exact package and
version it needs. Install both matching tarballs again in that case.

## Managed instance

For a local test, create an instance and run its manager in the foreground.
The manager owns the listener and supervises a worker. It uses the programs
copied to the instance during initialization and can run independently of npm.

```sh
launcher-daemon init --instance home --bind 127.0.0.1:0 --no-background-quota --json
launcher-daemon service run --instance home
```

In a second shell, use the `tokenFile` path from initialization and the actual
loopback `address` printed at startup. Keep the token file owner-only. Anyone
with its contents has full access. A saved remote references this file.

```sh
launcher-daemon remote add home --address "ws://$ADDRESS" --token-file "$TOKEN_FILE" --json
launcher-daemon remote version home --json
```

Stop with Ctrl-C. The example uses an ephemeral port. For an alias that
survives restarts, choose a fixed port at initialization. A non-loopback
listener requires `--remote --tls-cert /absolute/cert.pem --tls-key /absolute/key.pem`
alongside `--bind`. Remote clients must use `wss://` with a trusted certificate.

For a user service, stop the foreground manager first. Run
`launcher-daemon service install --instance home`, then
`launcher-daemon service start --instance home`. Check the reported
autostart policy. A macOS LaunchAgent stops at logout. Linux unattended
startup depends on user lingering. The `stop` action preserves registration,
and `uninstall` removes registration while keeping the instance data.

## Standalone worker

Set `LAUNCHER_DAEMON_TOKEN` in the host and client environments using a
secret store. Anyone with this credential has full access to the instance.
Use a fresh, absolute data directory separate from the desktop application.

```sh
launcher-daemon run --bind 127.0.0.1:34123 --data-dir "$HOME/launcher-test"
# From a second shell on the same machine
launcher-daemon remote version ws://127.0.0.1:34123 --json
```

Keep this listener on loopback. Use Ctrl-C to stop the foreground process.
See [Launcher source](https://github.com/Lakphy/launcher) and the included
`NOTICE` and `LICENSE` files.

## Pairing and access

Use a TLS certificate trusted by each device, keep the private key readable
only by the service account, and pass an exact browser origin with
`--allow-origin https://your-web-client.example`. For a separate Web login,
add `--web-password-file /absolute/password` when initializing the host. Use a
private single-line file of at least 12 bytes. The host stores a verifier.
Browser assets are served separately.

Every authenticated credential has full access, including updates and token
rotation. Use a single-use invitation for a second trusted device. Send the
invitation file via a private channel and delete it after use. It expires in
five minutes. The output paths below must be absolute, new files. Existing
files are never overwritten.

```sh
# Existing device
launcher-daemon remote pair-code home --out "$INVITATION" --json
# New device, after receiving the invitation at mode 0600
launcher-daemon remote pair home --invite-file "$INVITATION" --token-file "$DEVICE_TOKEN" --json
launcher-daemon remote devices home --json
# Either device
launcher-daemon remote revoke home --device-id "$DEVICE_ID" --yes --json
launcher-daemon remote rotate home --out "$NEW_PRIMARY_TOKEN" --yes --json
```

Revocation disconnects that device and invalidates its remembered sessions.
A primary-token rotation changes the calling alias to use the new file. It
invalidates the old primary token and its remembered logins. Independently
paired devices still have access. On a lost response, keep the newly written
file and test it with `remote version ADDRESS --token-file PATH`. A named
remote pins the host instance ID. A changed identity needs a fresh alias
after verifying the host.

## Check, schedule and recover a remote update

The host must have a trusted update feed. Without one, `remote version` still
works and `remote update --check` reports `updateSourceUnavailable`. The host
operator sets `updates/trust.json` under the instance root, mode 0600. The
file contains schema 1, a `source` HTTPS base URL or absolute local directory,
and a `publicKey` with the 32-byte Ed25519 verification key in hexadecimal.
Verify the key independently. Keep signing keys off the host. The feed must
serve the signed `stable.json` and the exact platform tarball. HTTPS feeds
require `/usr/bin/curl` on the service host.

```sh
launcher-daemon remote version home --json
launcher-daemon remote update home --check --json
# Review the exact version, build and digest. Save REQUEST_ID before sending.
REQUEST_ID=$(node -p "require('node:crypto').randomUUID()")
launcher-daemon remote update home --to "$TARGET_VERSION" --when-idle --request-id "$REQUEST_ID" --yes --json
launcher-daemon remote update-status home --request-id "$REQUEST_ID" --json
launcher-daemon remote update-cancel home --operation-id "$OPERATION_ID" --json
```

Omit `--when-idle` for an immediate update. It waits for a terminal state by
default and returns busy if the host cannot drain safely. Use `--no-wait` to
return after acceptance or `--wait` to track an idle reservation. A timeout
leaves the host operation intact. Always query its original request ID. Only
`succeeded` confirms a completed upgrade. Verify the manager, running daemon
and server CLI with `remote version`. The npm wrapper version can stay older.

The response uses schema 1. Exit codes are 0 for a successful query or
accepted request, 2 for invalid configuration, 3 for an unavailable or
unknown result, 4 for authentication failure, 5 for busy or changed state,
6 for incompatibility, 7 for verification or update failure including a
rollback, and 8 for required recovery.

After a provider disconnect, `remote review home --json` lists operations
whose external effects are uncertain. Inspect the provider and working tree
first. Acknowledge an already reviewed action with
`remote resolve home --session-id UUID --operation-id UUID --revision NUMBER --yes`.
This does not send the action to the provider again.

If a release cannot recover, stop the instance and preserve its directory,
including SQLite, WAL, attachments, settings and update records. A verified
local package matching the selected release can run
`launcher-daemon service repair --instance home`. Repair refuses an active
instance and keeps the database intact. Check the installation with
`doctor --instance home --json`, start the service, then verify remote status.
