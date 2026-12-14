# launcher-daemon

For a remote host, see the [npm CLI and managed service](../../packages/launcher-daemon/README.md)
and [implementation status](../../docs/daemon-service-progress.md). The CLI,
manager and worker are separate programs. The manager terminates TLS and
serves authenticated management and business traffic on one address.

## Desktop and standalone worker

`launcher-daemon` is the standalone process that hosts Launcher's provider sessions.
It defaults to a loopback-only listener, authenticates clients with
`LAUNCHER_DAEMON_TOKEN`, and
prints one JSON listener record to stdout containing its address, protocol
version, and process ID. This record precedes database initialization. Use an
authenticated Hello to check readiness. In managed mode, `workerReady` reports
the result of that check.

```text
LAUNCHER_DAEMON_TOKEN=<secret> launcher-daemon --bind 127.0.0.1:0 [--parent-pid PID] [--allow-origin ORIGIN]...
```

Launcher Desktop supervises this process. Debug builds use the feature-gated
`launcher-debug-daemon` target at `target/debug/launcher-debug-daemon`, so rebuilding
provider code replaces only the daemon. Release distributions place the signed
`launcher-daemon` binary beside the desktop executable.

The token is a full-control capability for a trusted Launcher client, not a user or
workspace-scoped credential. Browser handshakes are rejected unless their exact
Origin was supplied with `--allow-origin`; native clients send no Origin. A
non-loopback bind is refused unless `--allow-non-loopback` is also present.
Launcher Desktop adds that flag only after the user enables exposure in Settings →
launcher-daemon. The standalone worker does not terminate TLS itself. For access outside a private
network, put a trusted TLS proxy or tunnel in front of it and use `wss://`. Do
not give the daemon token to untrusted page JavaScript.
