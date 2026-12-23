import { expect, test } from 'bun:test';
import type { AgentSession, Command, DaemonSettings, LauncherClient, ProviderMcpServer } from '@launcher/client';
import { mcpDraft, parseMcp, providerEditor, providerSettings, workspaceTargets } from './provider-settings';

const base: DaemonSettings = {
  disabled_providers: ['claude'], provider_binary_overrides: { claude: 'claude' },
  computer_use_enabled: false, computer_use_allowed_apps: [],
};

function fixture() {
  const requests: Command[] = [];
  const socket = {
    generation: 4, connected: true, daemonInfo: { capabilities: ['conditionalSettings'] },
    request: async (command: Command) => {
      requests.push(command);
      if (command.type === 'patchSettings') return { type: 'settings', settings: command.settings };
      if (command.type === 'refreshProviderModels') return { type: 'providerProbe', version: 'ok' };
      return { type: 'ack' };
    },
  };
  const api = providerEditor(socket as unknown as LauncherClient, 'codex', '/host/tree');
  return { socket, requests, api };
}

test('provider edits are conditional and only an explicit probe requests discovery', async () => {
  const f = fixture();
  const settings = providerSettings(base, 'codex', false, ' /host/bin/custom ');
  expect(settings.provider_binary_overrides).toEqual({ claude: 'claude', codex: '/host/bin/custom' });
  expect(base.provider_binary_overrides).toEqual({ claude: 'claude' });
  expect(settings.disabled_providers).toEqual(['claude', 'codex']);
  expect(f.requests).toHaveLength(0);
  const saved = await f.api.saveSettings(base, settings);
  expect(f.requests).toEqual([{ type: 'patchSettings', base, settings }]);
  await f.api.probe(saved);
  expect(f.requests.at(-1)).toEqual({ type: 'refreshProviderModels', provider: 'codex', binaryOverride: '/host/bin/custom' });
  f.socket.daemonInfo.capabilities = [];
  await expect(f.api.saveSettings(settings, base)).rejects.toThrow('Update the daemon');
  expect(f.requests).toHaveLength(2);
});

test('main and worktree targets never alias projectless or unmaterialized workspaces', () => {
  const targets = workspaceTargets({
    projects: [{ id: 'p', name: 'Product', path: '/repo', created_at: 1 },
      { id: 'other', name: 'No project', path: '/tmp', created_at: 2 }],
    projectlessRoot: '/tmp',
    sessions: [
      { project_id: 'p', workspace: { kind: 'newWorktree' } },
      { project_id: 'p', workspace: { kind: 'worktree', branch: 'feat', path: '/tree' } },
      { project_id: 'p', workspace: { kind: 'worktree', branch: 'feat', path: '/tree' } },
    ] as AgentSession[],
  });
  expect(targets.map(item => item.root)).toEqual([undefined, '/repo', '/tree']);
});

test('MCP and skill edits preserve the bound host path and reject stale confirmations', async () => {
  const f = fixture();
  const mcp: ProviderMcpServer = {
    name: 'docs', transport: 'stdio', scope: 'project', source: 'project',
    target: 'docs', enabled: true, editable: true, configPath: '/host/tree/.mcp.json',
  };
  await f.api.toggleMcp(mcp);
  await f.api.saveSkill({ name: 'ask', description: 'ask', path: '', body: 'reply', scope: 'project' });
  expect(f.requests).toMatchObject([
    { type: 'setProviderMcpEnabled', projectRoot: '/host/tree', configPath: mcp.configPath, enabled: false },
    { type: 'upsertProviderSkill', projectRoot: '/host/tree', scope: 'project' },
  ]);
  const close = f.api.bind();
  close();
  await expect(f.api.removeMcp(mcp)).rejects.toThrow('workspace changed');
  const second = fixture();
  second.socket.generation++;
  await expect(second.api.removeSkill('/host/tree/foo')).rejects.toThrow('workspace changed');
  expect(second.requests).toHaveLength(0);
});

test('MCP arguments keep spaces and values keep embedded equals signs', () => {
  const draft = mcpDraft({
    name: 'test', transport: 'stdio', command: '/host/custom', args: ['one two', 'three'],
    scope: 'user', env: [['KEY', 'a=b=c']], headers: [], enabled: true,
  });
  expect(parseMcp(draft)).toMatchObject(draft.config);
  expect(() => parseMcp({ ...draft, pairs: 'invalid' })).toThrow('NAME=value');
});
