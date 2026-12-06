# Launcher Web

Launcher Desktop ships this client. In **Settings → launcher-daemon**, enable daemon
exposure, enter a connection password (at least eight characters), then turn on
**Enable Web UI**. Open it on this computer or copy the network link to another
device. The page connects to the same host and port. Select **Remember me** to stay signed in on this browser for 30 days, including
after a daemon restart. The browser saves a signed session ticket. Changing the
password invalidates every previous ticket. With the box unchecked, reloading
the page asks for the password again.
Changing the password or disabling the Web UI restarts the managed daemon
and disconnects existing clients. Use HTTP on a trusted network only. For
remote access, forward both HTTP and WebSocket traffic through an HTTPS proxy
that preserves the original Host header.

The separately hosted browser client also supports existing daemons. The Cloudflare Worker serves the
TanStack Start application only; it does not start, proxy, or store credentials
for a daemon.

```sh
bun --filter @launcher/web dev
```

Then add a daemon WebSocket URL and token in the connection screen. The daemon
must be reachable through `wss://` in production and started with this site's
exact browser origin in its `--allow-origin` list. For local development the
origin is `http://localhost:3001`.

```sh
LAUNCHER_DAEMON_TOKEN=replace-me cargo run -p launcher-daemon --bin launcher-daemon -- \
  --bind 127.0.0.1:34123 \
  --allow-origin http://localhost:3001
```

Launcher Desktop can expose the daemon it manages from Settings → launcher-daemon, where you
choose the port and exact browser origins and copy the URL/token. A standalone
daemon requires the explicit `--allow-non-loopback` flag for a non-loopback
bind. For access outside a private network, put a trusted TLS reverse proxy or
tunnel in front of the listener, forward WebSockets, and use `wss://`.

```sh
bun --filter @launcher/web build
bun --filter @launcher/web deploy
```

The token is a full-control daemon capability. It is sent directly from the
browser to the configured daemon and is never submitted to the Cloudflare
Worker. Persistent connections use browser local storage; leave “Remember” off
to keep it in session storage instead.

Task state, transcripts, workspaces, Git operations, attachments, and provider
processes all remain daemon-owned. The browser only keeps rendered query state
and composer input in memory.
