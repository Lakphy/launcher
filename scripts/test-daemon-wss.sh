#!/usr/bin/env bash
# End-to-end TLS, identity pinning and worker recovery. Never install a
# certificate or system service. All paths are local to this invocation.
set -euo pipefail
umask 077
cli="${1:-$PWD/target/release/launcher-daemon-cli}"
cli="$(cd "$(dirname "$cli")" && pwd)/$(basename "$cli")"
if [[ "${LAUNCHER_WSS_STRESS:-}" == 1 || "${LAUNCHER_WSS_NETWORK:-}" == 1 ]]; then
  # Optional stress test uses ws to destroy TCP sockets without a Close frame.
  # Resolve from the development workspace before entering the temporary HOME.
  LAUNCHER_TEST_WS="$(node -p "require.resolve('ws')")"
  export LAUNCHER_TEST_WS
  export LAUNCHER_NETWORK_SCRIPT="$(cd "$(dirname "$0")" && pwd)/daemon-network.mjs"
fi
sandbox="$(mktemp -d "${TMPDIR:-/tmp}/launcher-wss.XXXXXXXX")"
trap 'rm -rf "$sandbox"' EXIT
unset LAUNCHER_DAEMON_TOKEN LAUNCHER_DAEMON_ADDRESS SSL_CERT_DIR SSL_CERT_FILE
export HOME="$sandbox" TMPDIR="$sandbox" XDG_DATA_HOME="$sandbox/data" XDG_CONFIG_HOME="$sandbox/config"
cd "$sandbox"
# OpenSSL 1.1.1 appends -addext to the system's v3_ca defaults, which can
# duplicate basicConstraints. Issue each extension once from our own config.
cat > fixture.cnf <<'CONF'
[req]
distinguished_name = dn
[dn]
CN = Common Name
[test_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
[test_server]
subjectAltName = IP:127.0.0.1
basicConstraints = critical,CA:FALSE
extendedKeyUsage = serverAuth
CONF
openssl req -config fixture.cnf -newkey rsa:2048 -nodes -x509 -subj /CN=Launcher-Test-CA \
  -keyout ca.key -out ca.pem -days 1 -extensions test_ca -sha256 2>openssl.log
openssl req -config fixture.cnf -newkey rsa:2048 -nodes -subj /CN=localhost \
  -keyout host.key -out host.csr -sha256 2>>openssl.log
openssl x509 -req -in host.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
  -days 1 -extfile fixture.cnf -extensions test_server -sha256 -out host.pem 2>>openssl.log
openssl verify -CAfile ca.pem -purpose sslserver host.pem

NODE_EXTRA_CA_CERTS="$PWD/ca.pem" node --input-type=module - "$cli" <<'JS'
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { readFileSync, writeFileSync } from 'node:fs';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { resolve } from 'node:path';
import { createServer, request as httpRequest } from 'node:http';

const cli = process.argv[2];
const trusted = { ...process.env, SSL_CERT_FILE: resolve('ca.pem') };
const query = (args, code = 0, env = trusted) => {
  const run = spawnSync(cli, [...args, '--json'], { encoding: 'utf8', timeout: 10000, env });
  assert.equal(run.status, code, run.stderr || run.stdout);
  return JSON.parse(run.stdout);
};
const webPassword=randomUUID();
const origin='https://launcher.test';
writeFileSync('web-password',webPassword,{mode:0o600});
const host = query(['init', '--instance', 'tls', '--remote', '--bind', '127.0.0.1:0',
  '--allow-origin', origin, '--web-password-file',resolve('web-password'),
  '--tls-cert', resolve('host.pem'), '--tls-key', resolve('host.key'), '--no-background-quota']);
const token = readFileSync(host.tokenFile, 'utf8');
const run = ['service', 'run', '--instance', 'tls'];
const stress = process.env.LAUNCHER_WSS_STRESS === '1';
// Use the actual management gateway and worker with a disposable isolated
// listener. Access the loopback ingress as a TLS terminator would.
const spare = createServer();
spare.listen(0, '127.0.0.1');
await once(spare, 'listening');
const previewPort = spare.address().port;
await new Promise(resolve => spare.close(resolve));
const manager = spawn(cli, run, {
  stdio: ['ignore','pipe', stress ? 'pipe' : 'inherit'],
  env: { ...process.env, LAUNCHER_PREVIEW_DOMAIN:'preview.invalid', LAUNCHER_PREVIEW_PORT:String(previewPort) },
});
if (stress) manager.stderr.resume(); // Many expected abnormal-close diagnostics.
const finished = once(manager, 'exit');
const bench = process.env.LAUNCHER_WSS_BENCH === '1';
const timer = setTimeout(() => manager.kill('SIGTERM'), process.env.LAUNCHER_WSS_NETWORK === '1' ? 300000 : bench || stress ? 180000 : 35000);
const lines = createInterface({ input: manager.stdout });
try {
  const [line] = await Promise.race([once(lines,'line'), finished.then(() => {throw Error('no readiness')})]);
  const ready = JSON.parse(line);
  assert.equal(ready.workerReady, true);
  assert.equal(ready.pid, manager.pid);
  assert.equal(ready.tls, true);
  const address = 'wss://' + ready.address;
  const args = ['remote', 'add', 'tls', '--address', address, '--token-file', host.tokenFile];
  assert.equal(query(args, 3, process.env).error.code, 'connectionFailed');
  const info = query(args);
  assert.equal(info.instanceId, host.instanceId);
  const status = () => query(['remote', 'version', 'tls']);
  assert.equal(status().epoch, info.epoch);

  async function rpc(credential, samples = 0, expectedInstanceId = info.instanceId) {
    const socket = new WebSocket(address + '/v1');
    const next = async (event) => (await once(socket, event, { signal: AbortSignal.timeout(5000) }))[0];
    const roundtrip = async (body) => {
      const result = next('message');
      socket.send(JSON.stringify(body));
      return JSON.parse((await result).data);
    };
    try {
      await next('open');
      const hello = await roundtrip({ type:'hello', clientId:randomUUID(), token:credential,
        protocolVersion: info.protocolVersion, resumeFrom:[], expectedInstanceId });
      if (credential !== token || expectedInstanceId !== info.instanceId) {
        assert.deepEqual(hello, {type:'rejected',message:credential === token ? 'instance mismatch' : 'authentication failed'});
        return;
      }
      assert.equal(hello.instanceId,info.instanceId);
      if (!samples) assert.equal(hello.epoch, status().epoch);
      assert.equal(hello.installationKind, 'managed');
      const timings = [];
      const command = { type:'getSettings' };
      const sessionId = randomUUID(), runtimeId = randomUUID();
      for (let i = samples ? -10 : 0; i < Math.max(1, samples); i++) {
        const requestId = randomUUID();
        const start = performance.now();
        const response = await roundtrip({ type:'request', requestId, sessionId, runtimeId, command });
        if (i >= 0) timings.push(performance.now() - start);
        assert.equal(response.requestId, requestId);
        assert.equal(response.outcome.status, 'ok');
        assert.equal(response.outcome.payload.type, 'settings');
      }
      if (!samples) {
        const call = async operation => (await roundtrip({ type:'request', requestId:randomUUID(),
          sessionId, runtimeId, command:{ type:'workspace', operation } })).outcome;
        assert(hello.capabilities.includes('servicePreview'));
        const control = await call({ type:'openPreview', url:'https://' + ready.address });
        assert.equal(control.status,'error');
        const grant = await call({ type:'openPreview', url:'http://127.0.0.1:30123/app' });
        assert.equal(grant.status,'ok');
        const {url,preview_id} = grant.payload.result;
        const target = new URL(url);
        const use = () => new Promise((resolve,reject) => {
          const req = httpRequest({host:'127.0.0.1',port:previewPort,path:target.pathname,
            headers:{Host:target.host}}, response => {
            response.resume();
            resolve(response.statusCode);
          });
          req.on('error',reject);
          req.end();
        });
        assert.equal(await use(),303);
        assert.equal(await use(),403);
        assert.equal((await call({type:'closePreview', preview_id})).payload.result.type,'ack');
      }
      return timings;
    } finally { socket.close(); }
  }
  await rpc('invalid', 0, randomUUID());
  await rpc(token, 0, randomUUID());
  console.log('PASS business identity is checked independently of the management connection');
  await rpc(token);
  console.log('PASS TLS trust, authenticated business RPC and management on one WSS address');
  console.log('PASS managed preview ticket, replay rejection and gateway port exclusion');

  const remote=(...args)=>query(['remote',...args]);
  const invite=resolve('invite.json'), paired=resolve('device-token');
  const created=remote('pair-code','tls','--out',invite);
  assert(created.expiresAt > Date.now()/1000);
  const code=JSON.parse(readFileSync(invite)).code;
  assert(!JSON.stringify(created).includes(code));
  const device=remote('pair','guest','--invite-file',invite,'--token-file',paired);
  assert.equal(remote('version','guest').instanceId,info.instanceId);
  assert.equal(remote('update-status','guest').state,'idle');
  assert.equal(query(['remote','pair','reuse','--invite-file',invite,'--token-file',resolve('unused')],4).error.code,'authenticationFailed');
  assert(remote('devices','guest').devices.some(d=>d.current&&d.deviceId===device.deviceId));
  assert.deepEqual(remote('review','guest').operations,[]);
  const deviceToken=readFileSync(paired,'utf8');
  const active=new WebSocket(address+'/v1');
  const event=async(s,name)=>once(s,name,{signal:AbortSignal.timeout(5000)});
  await event(active,'open');
  const wait=event(active,'message');
  active.send(JSON.stringify({type:'hello',clientId:randomUUID(),token:deviceToken,protocolVersion:info.protocolVersion,resumeFrom:[]}));
  assert.equal(JSON.parse((await wait)[0].data).type,'hello');
  const closed=event(active,'close');
  assert.equal(remote('revoke','tls','--device-id',device.deviceId,'--yes').revoked,true);
  await closed;
  assert.equal(query(['remote','version','guest'],4).error.code,'authenticationFailed');
  console.log('PASS WSS single-use pairing, equal permissions, operation review and active revocation');
  if (stress) {
    const {default:Ws}=await import(process.env.LAUNCHER_TEST_WS);
    async function web(path,body) {
      const ws=new Ws(address+path,{origin});
      try {
        await event(ws,'open');
        const next=event(ws,'message');
        ws.send(JSON.stringify(body));
        return JSON.parse((await next)[0].toString());
      } finally {ws.close();}
    }
    const hello={type:'hello',clientId:randomUUID(),protocolVersion:info.protocolVersion,resumeFrom:[]};
    const remembered=await web('/web/v1?remember',{...hello,token:webPassword});
    const ticket=remembered.rememberedSession;
    assert(ticket && ticket!==webPassword);
    assert.equal((await web('/web/v1?resume',{...hello,token:ticket})).type,'hello');
    const auth={token:ticket,instanceId:info.instanceId,managementProtocol:1};
    const list=await web('/manage/v1',{...auth,type:'listDevices'});
    const device=list.result.devices.find(d=>d.current);
    assert.equal(device.kind,'web');
    assert.equal((await web('/manage/v1',{...auth,type:'getUpdate'})).result.state,'idle');
    remote('revoke','tls','--device-id',device.deviceId,'--yes');
    assert.equal((await web('/web/v1?resume',{...hello,token:ticket})).type,'rejected');
    console.log('PASS Web password, remembered ticket, cross-client management and revocation');
  }

  if (bench) {
    for (const connections of [1, 3, 8]) {
      for (let round = 1; round <= 3; round++) {
        const runs = await Promise.all(Array.from({length:connections}, () => rpc(token, 1000)));
        const samples = runs.flat().sort((a,b) => a - b);
        const pct = q => Number(samples[Math.ceil(samples.length * q) - 1].toFixed(3));
        console.log(JSON.stringify({metric:'managed.wss.getSettings', unit:'ms', connections, round,
          n:samples.length, p50:pct(.5), p95:pct(.95), p99:pct(.99)}));
      }
    }
  }

  if(process.env.LAUNCHER_WSS_NETWORK==='1'){
    const {default:Ws}=await import(process.env.LAUNCHER_TEST_WS);
    const {measureNetwork}=await import(process.env.LAUNCHER_NETWORK_SCRIPT);
    await measureNetwork(Ws,address,token,info.protocolVersion);
  }

  // Only signal the unique worker belonging to our temporary foreground manager.
  const worker = Number(execFileSync('pgrep', ['-P', String(manager.pid)], {encoding:'utf8'}).trim());
  assert(Number.isSafeInteger(worker) && worker > 1);
  if (stress) {
    const { default: Ws } = await import(process.env.LAUNCHER_TEST_WS);
    const sample = (role, pid) => {
      const ps = (...args) => execFileSync('ps', [...args, '-p', String(pid)], {encoding:'utf8'}).trim();
      const rss = Number(ps('-o', 'rss='));
      const threads = process.platform === 'darwin'
        ? ps('-M').split('\n').length - 1 : Number(ps('-o', 'nlwp='));
      const files = execFileSync('lsof', ['-nP', '-p', String(pid), '-F', 'f'], {encoding:'utf8'});
      return { role, rssKiB:rss, threads, fds:files.split('\n').filter(f => /^f[0-9]+$/.test(f)).length };
    };
    const census = () => [sample('manager',manager.pid), sample('worker',worker)];
    const abrupt = async () => {
      const socket = new Ws(address + '/v1');
      const next = event => once(socket,event,{signal:AbortSignal.timeout(5000)});
      try {
        await next('open');
        const response = next('message');
        socket.send(JSON.stringify({type:'hello',token,protocolVersion:info.protocolVersion,
          clientId:randomUUID(),resumeFrom:[]}));
        assert.equal(JSON.parse((await response)[0]).epoch,info.epoch);
      } finally { socket.terminate(); }
    };
    const burst = () => Promise.all(Array.from({length:8},abrupt));
    await burst();
    await delay(1500);
    const before = census();
    // Re-use one instance so allocator high-water marks and stranded tasks
    // can be distinguished from a fresh daemon on each run.
    const rounds = Number(process.env.LAUNCHER_WSS_STRESS_ROUNDS || 1);
    assert(Number.isInteger(rounds) && rounds >= 1 && rounds <= 5);
    for (let round=1; round<=rounds; round++) {
      for (let i=0; i<125; i++) await burst();
      await delay(5000);
      const after = census();
      console.log(JSON.stringify({metric:'managed.wss.abrupt', n:1000, round, before, after}));
      assert.equal(status().epoch,info.epoch);
      for (const [i, item] of after.entries()) {
        assert(item.fds <= before[i].fds + 2);
        assert(item.threads <= before[i].threads + 2);
      }
      await rpc(token);
    }
    console.log('PASS', 1000*rounds, 'abrupt disconnects and resource recovery');
  }
  process.kill(worker,'SIGTERM');
  let sawDown = false, changed = false;
  for (let i = 0; i < 60; i++) {
    const current = status();
    assert.equal(current.instanceId, info.instanceId);
    assert.equal(current.managerBuildId, info.managerBuildId);
    if (current.runningVersion === null) {
      assert.equal(current.lastHealthy.epoch, info.epoch);
      assert.equal(current.lastHealthy.buildId, info.buildId);
      assert(current.lastHealthy.checkedAt > 0);
      sawDown = true;
    }
    if (current.epoch && current.epoch !== info.epoch) { changed = true; break; }
    await delay(100);
  }
  assert(sawDown && changed);
  await rpc(token);
  const out=resolve('rotated-token');
  const result=remote('rotate','tls','--out',out,'--yes');
  assert(result.rotated);
  assert(!JSON.stringify(result).includes(readFileSync(out,'utf8')));
  assert.equal(status().instanceId,info.instanceId);
  assert.equal(query(['remote','version',address],4,{...trusted,LAUNCHER_DAEMON_TOKEN:token}).error.code,'authenticationFailed');
  console.log('PASS token rotation invalidates the previous primary credential');
  const profile = resolve('.launcher/remotes/tls.json');
  const saved = JSON.parse(readFileSync(profile));
  assert(!JSON.stringify(saved).includes(token));
  writeFileSync(profile, JSON.stringify({...saved,instanceId:randomUUID()}));
  assert.equal(query(['remote','version','tls'], 6).error.code, 'instanceMismatch');
  console.log('PASS management while worker unavailable, new epoch after restart, wrong instance rejected');
} finally {
  lines.close();
  manager.kill('SIGTERM');
  await finished;
  clearTimeout(timer);
}
JS

if [[ "$(uname -s)" == Darwin ]]; then
  # Run inside a fresh controlling terminal. Never touch the user's Keychain.
  python3 - "$cli" <<'PY'
import errno, os, pty, secrets, select, socket, sys, termios

# Withhold the HTTP upgrade until the CLI deadline. Check that terminal
# input and the resulting error both keep the token private.
with socket.socket() as reserved:
    reserved.bind(("127.0.0.1", 0))
    reserved.listen(1)
    address = f"ws://127.0.0.1:{reserved.getsockname()[1]}"
    pid, fd = pty.fork()
    if pid == 0:
        os.execv(sys.argv[1], [sys.argv[1], "remote", "version", address, "--json"])
    secret = secrets.token_hex(24).encode()
    output = bytearray()
    sent = False
    try:
        while True:
            assert select.select([fd], [], [], 10)[0], "CLI prompt timeout"
            try:
                chunk = os.read(fd, 4096)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            output.extend(chunk)
            if not sent and b"Launcher token: " in output:
                assert not termios.tcgetattr(fd)[3] & termios.ECHO, "token input has echo enabled"
                os.write(fd, secret + b"\n")
                sent = True
    finally:
        os.close(fd)
        _, status = os.waitpid(pid, 0)
    assert sent and secret not in output
    assert os.waitstatus_to_exitcode(status) == 3 and b'"code":"timeout"' in output
    print("PASS macOS hidden token input and redacted error")
PY
fi
