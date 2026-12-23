import { describe, expect, test } from 'bun:test';
import type { LauncherClient } from '@launcher/client';

import { browseDaemonDirectory, daemonKeys, discoverComposerCommands, listComposerFiles, persistProject, providerSessionKey } from './daemon-api';

describe('mobile daemon API', () => {
  test('requests composer catalogs from the selected daemon workspace and provider override', async () => {
    const commands: unknown[] = [];
    const files = [{ path: 'src/', is_dir: true }];
    const client = {
      request: async (command: any) => {
        commands.push(command);
        return { type: 'workspace', result: command.operation.type === 'listProjectFiles'
          ? { type: 'projectFiles', entries: files }
          : { type: 'slashCommands', commands: [] } };
      },
    } as unknown as LauncherClient;
    expect(await discoverComposerCommands(client, 'codex', '/worktree', '/opt/codex')).toEqual([]);
    expect(await listComposerFiles(client, '/worktree')).toEqual(files);
    expect(commands).toEqual([
      { type: 'workspace', operation: { type: 'discoverSlashCommands', provider: 'codex', project_root: '/worktree', binary_override: '/opt/codex' } },
      { type: 'workspace', operation: { type: 'listProjectFiles', root: '/worktree', cap: 50_000 } },
    ]);
  });

  test('isolates command and file caches across daemons, projects, providers, and binaries', () => {
    const keys = [
      daemonKeys.composerCommands('one', 'codex', '/repo', null),
      daemonKeys.composerCommands('two', 'codex', '/repo', null),
      daemonKeys.composerCommands('one', 'claude', '/repo', null),
      daemonKeys.composerCommands('one', 'codex', '/worktree', null),
      daemonKeys.composerCommands('one', 'codex', '/repo', '/other/codex'),
      daemonKeys.composerFiles('one', '/repo'),
      daemonKeys.composerFiles('two', '/repo'),
      daemonKeys.composerFiles('one', '/worktree'),
    ];
    expect(new Set(keys.map((key) => JSON.stringify(key))).size).toBe(keys.length);
  });

  test('rejects unexpected catalog replies instead of caching an empty success', async () => {
    const client = { request: async () => ({ type: 'ack' }) } as unknown as LauncherClient;
    await expect(listComposerFiles(client, '/repo')).rejects.toThrow('Expected daemon response workspace');
    await expect(discoverComposerCommands(client, 'codex', '/repo', null)).rejects.toThrow('Expected daemon response workspace');
  });

  test('identifies provider history by its native session id', () => {
    expect(providerSessionKey({ provider: 'codex', threadId: 'thread' })).toBe('codex:thread');
    expect(providerSessionKey({ provider: 'claude', sessionId: 'session' })).toBe('claude:session');
  });
  test('browses a directory on the remote host', async () => {
    let command: unknown;
    const directory = {
      type: 'directory' as const,
      path: '/Users/me',
      parent: '/Users',
      home: '/Users/me',
      filesystem_root: '/',
      entries: [],
    };
    const client = {
      request: async (next: unknown) => {
        command = next;
        return { type: 'workspace', result: directory };
      },
    } as unknown as LauncherClient;

    await expect(browseDaemonDirectory(client, null)).resolves.toEqual(directory);
    expect(command).toEqual({
      type: 'workspace',
      operation: { type: 'browseDirectory', path: null },
    });
  });

  test('refuses to open a project removed between registration and refresh', async () => {
    const client = {
      connected: true, generation: 1, daemonInfo: { capabilities: ['hostWorkspace'] },
      request: async (command: { type: string }) => command.type === 'workspace'
        ? { type: 'workspace', result: { type: 'project', project: { id: 'removed' } } }
        : { type: 'taskState', projects: [], sessions: [] },
    } as unknown as LauncherClient;
    await expect(persistProject(client, { path: '/srv/launcher' })).rejects.toThrow('Project changed');
  });

  test('persists a project without replacing sessions', async () => {
    const commands: unknown[] = [];
    const client = {
      connected: true, generation: 1,
      daemonInfo: { capabilities: ['hostWorkspace'] },
      request: async (command: any) => {
        commands.push(command);
        if (command.type === 'loadTaskState') {
          return {
            type: 'taskState',
            revision: 2,
            projects: [project],
            sessions: [{ id: 'live' }],
          };
        }
        return { type: 'workspace', result: { type: 'project', project } };
      },
    } as unknown as LauncherClient;
    const project = { id: 'project', path: '/srv/launcher', name: 'launcher', created_at: 10 };

    const saved = await persistProject(client, project);
    expect(saved.project).toEqual(project);
    expect(commands[0]).toEqual({
      type: 'workspace',
      operation: { type: 'ensureProject', path: project.path },
    });
  });
});
