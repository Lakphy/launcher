import type {
  Command, DaemonSettings, LauncherClient, ProviderKind, ProviderMcpConfig,
  ProviderMcpServer, ProviderSkillDocument, ResponsePayload,
} from '@launcher/client';
import type { TaskState } from './daemon-api';
import { gitWorkspacePath } from './mobile-runtime';

export type WorkspaceTarget = { key: string; name: string; root?: string };

export function workspaceTargets(state?: Pick<TaskState, 'projects' | 'sessions' | 'projectlessRoot'>) {
  const targets: WorkspaceTarget[] = [{ key: 'global', name: 'Global' }];
  if (!state) return targets;
  const projects = new Map(state.projects.map(project => [project.id, project]));
  const roots = new Set<string>();
  for (const project of state.projects) {
    const root = gitWorkspacePath(project, state.projectlessRoot);
    if (!root) continue;
    roots.add(root);
    targets.push({ key: project.id, name: project.name + ' · main', root });
  }
  for (const session of state.sessions) {
    if (session.workspace?.kind !== 'worktree') continue;
    const project = projects.get(session.project_id);
    const root = gitWorkspacePath(project, state.projectlessRoot, session);
    if (!project || !root || roots.has(root)) continue;
    roots.add(root);
    targets.push({ key: project.id + '/' + root, name: project.name + ' · ' + session.workspace.branch, root });
  }
  return targets;
}

export function providerSettings(base: DaemonSettings, provider: ProviderKind, enabled: boolean, path: string): DaemonSettings {
  const overrides = { ...base.provider_binary_overrides };
  if (path.trim()) overrides[provider] = path.trim();
  else delete overrides[provider];
  const disabled = new Set(base.disabled_providers);
  if (enabled) disabled.delete(provider);
  else disabled.add(provider);
  return { ...base, disabled_providers: [...disabled], provider_binary_overrides: overrides };
}

// The daemon is the only writer. Bind an editor to the exact socket and
// project root it opened on, including confirmations arriving after a switch.
export function providerEditor(client: LauncherClient, provider: ProviderKind, projectRoot?: string) {
  const generation = client.generation;
  const target = { provider, projectRoot };
  let open = true;
  function verify() {
    if (!open || !client.connected || generation !== client.generation) {
      throw new Error('The daemon or workspace changed. Reopen the editor.');
    }
  }
  async function request<T extends ResponsePayload['type']>(command: Command, type: T) {
    verify();
    const response = await client.request(command);
    verify();
    if (response.type !== type) throw new Error('Unexpected daemon response to ' + command.type);
    return response as Extract<ResponsePayload, { type: T }>;
  }
  function serverKey(server: ProviderMcpServer) {
    if (!server.editable) throw new Error('This MCP entry is read-only.');
    return { ...target, name: server.name, scope: server.scope ?? 'user', configPath: server.configPath };
  }
  return {
    bind() {
      open = true;
      return () => { open = false; };
    },
    async inspect(binaryOverride?: string) {
      return (await request({ type: 'inspectProvider', ...target, binaryOverride }, 'providerInspection')).snapshot;
    },
    async saveSettings(base: DaemonSettings, settings: DaemonSettings) {
      if (!client.daemonInfo?.capabilities.includes('conditionalSettings')) {
        throw new Error('Update the daemon to edit provider settings safely.');
      }
      return (await request({ type: 'patchSettings', base, settings }, 'settings')).settings;
    },
    async probe(settings: DaemonSettings) {
      return request({ type: 'refreshProviderModels', provider,
        binaryOverride: settings.provider_binary_overrides[provider] ?? null }, 'providerProbe');
    },
    async readSkill(path: string) {
      return (await request({ type: 'readProviderSkill', ...target, path }, 'providerSkillDocument')).document;
    },
    saveSkill(doc: ProviderSkillDocument) {
      return request({ type: 'upsertProviderSkill', ...target, scope: doc.scope,
        originalPath: doc.path || undefined, name: doc.name.trim(), description: doc.description.trim(), body: doc.body }, 'ack');
    },
    removeSkill(path: string) {
      return request({ type: 'deleteProviderSkill', ...target, path }, 'ack');
    },
    async readMcp(server: ProviderMcpServer) {
      return (await request({ type: 'readProviderMcp', ...serverKey(server) }, 'providerMcpConfig')).config;
    },
    saveMcp(config: ProviderMcpConfig, originalName?: string) {
      return request({ type: 'upsertProviderMcp', ...target, config, originalName }, 'ack');
    },
    removeMcp(server: ProviderMcpServer) {
      return request({ type: 'deleteProviderMcp', ...serverKey(server) }, 'ack');
    },
    toggleMcp(server: ProviderMcpServer) {
      return request({ type: 'setProviderMcpEnabled', ...serverKey(server), enabled: !server.enabled }, 'ack');
    },
  };
}

export type McpDraft = { config: ProviderMcpConfig; originalName?: string; args: string; pairs: string };

export function mcpDraft(config: ProviderMcpConfig): McpDraft {
  const pairs = config.transport === 'stdio' ? config.env : config.headers;
  return {
    config, originalName: config.name || undefined,
    args: config.args.join('\n'),
    pairs: pairs.map(([name, value]) => name + '=' + value).join('\n'),
  };
}

export function parseMcp(draft: McpDraft): ProviderMcpConfig {
  const { config } = draft;
  const name = config.name.trim();
  if (!name) throw new Error('Enter the server name.');
  const stdio = config.transport === 'stdio';
  const command = config.command?.trim();
  const url = config.url?.trim();
  if (stdio && !command) throw new Error('Enter a command on the host.');
  if (!stdio && (!url || !/^https?:\/\/[^\s/]+/i.test(url))) throw new Error('Enter an HTTP or HTTPS URL.');
  const pairs = draft.pairs.split(/\r?\n/).filter(line => line.trim()).map((line): [string, string] => {
    const equals = line.indexOf('=');
    if (equals <= 0 || !line.slice(0, equals).trim()) throw new Error('Use one NAME=value pair per line.');
    return [line.slice(0, equals).trim(), line.slice(equals + 1)];
  });
  return { ...config, name, command: stdio ? command : undefined,
    args: stdio && draft.args ? draft.args.split(/\r?\n/) : [],
    env: stdio ? pairs : [], url: stdio ? undefined : url, headers: stdio ? [] : pairs };
}
