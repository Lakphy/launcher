import { describe, expect, test } from 'vitest'
import { QueryClient } from '@tanstack/react-query'
import type {
  AgentInvocation,
  ComposerDraftChange,
  DaemonSettings,
  Project,
  ProviderSessionHistory,
  ProviderSessionSummary,
  LauncherClient,
  WorkspaceOperation,
  WorkspaceResult,
} from '@launcher/client'
import {
  applyComposerDraftChanges,
  beginTurn,
  browseDaemonDirectory,
  collectWorkspaceDiff,
  commitWorkspace,
  createResumedSession,
  createSession,
  daemonKeys,
  fetchRepository,
  generateWorkspaceCommitMessage,
  inspectWorkspaceBranches,
  inspectWorkspaceCommit,
  inspectWorkspaceRepositories,
  listProviderSessions,
  loadProviderSessionHistory,
  materializeWorktree,
  persistProject,
  persistSession,
  probeProvider,
  pullRepository,
  pushWorkspace,
  removeSession,
  sameProviderSession,
  selectableProjects,
  setReviewFileStaged,
  writeWorkspaceTextFile,
  type DaemonDirectory,
} from './daemon-api'

describe('applyComposerDraftChanges', () => {
  test('sends keyed updates instead of replacing every client draft', async () => {
    let command: unknown
    const client = {
      request: async (next: unknown) => {
        command = next
        return { type: 'ack' }
      },
    } as unknown as LauncherClient
    const changes: ComposerDraftChange[] = [{
      target: { type: 'session', sessionId: 'session' },
      draft: { text: 'keep this', attachments: [] },
    }]

    await expect(applyComposerDraftChanges(client, changes)).resolves.toBeUndefined()
    expect(command).toEqual({ type: 'applyComposerDraftChanges', changes })
  })
})

function workspaceDaemon(
  answer: (operation: WorkspaceOperation) => WorkspaceResult = () => ({ type: 'ack' }),
) {
  const operations: WorkspaceOperation[] = []
  const client = {
    async request(command: { type: string; operation: WorkspaceOperation }) {
      expect(command.type).toBe('workspace')
      operations.push(command.operation)
      return { type: 'workspace', result: answer(command.operation) }
    },
  } as unknown as LauncherClient
  return { client, operations }
}

describe('daemon Git operations', () => {
  const cwd = '/srv/work tree'
  const worktreeProject = { id: 'project', name: 'Example', path: cwd, created_at: 1 }
  const repository = '/srv/work tree/packages/nested'
  const invocation: AgentInvocation = {
    provider: 'codex', binary: 'codex', model: null, reasoning_effort: null,
  }

  test('a worktree draft moved to a plain folder uses its cached checkout result', async () => {
    const { client, operations } = workspaceDaemon()
    const queryClient = new QueryClient()
    queryClient.setQueryData(daemonKeys.workspace('host', cwd), null)
    const draft = createSession(worktreeProject.id, 'codex', true)
    const task = await materializeWorktree(client, draft, worktreeProject, 'edit', { queryClient, address: 'host' })
    expect(task.workspace).toEqual({ kind: 'local' })
    expect(operations).toEqual([])
    queryClient.clear()
  })

  test('an outstanding branch probe must resolve before a worktree draft is sent', async () => {
    const worktree = { path: '/trees/topic', branch: 'topic' }
    const { client, operations } = workspaceDaemon(() => ({ type: 'worktreeCreated', worktree }))
    const queryClient = new QueryClient()
    let resolve!: () => void
    const ready = new Promise<void>((done) => { resolve = done })
    const probe = queryClient.fetchQuery({
      queryKey: daemonKeys.workspace('host', cwd),
      queryFn: async () => {
        await ready
        return { repository: cwd, current: 'trunk' }
      },
    })
    const draft = createSession(worktreeProject.id, 'codex', true)
    const task = materializeWorktree(client, draft, worktreeProject, 'edit', { queryClient, address: 'host' })
    expect(operations).toEqual([])
    resolve()
    await probe
    expect((await task).workspace).toEqual({ kind: 'worktree', ...worktree })
    expect(operations.map((operation) => operation.type)).toEqual(['createWorktree'])
    queryClient.clear()
  })

  test('a failed checkout probe never silently sends a worktree task locally', async () => {
    const { client, operations } = workspaceDaemon(() => { throw new Error('offline') })
    const queryClient = new QueryClient()
    const draft = createSession(worktreeProject.id, 'codex', true)
    const task = materializeWorktree(client, draft, worktreeProject, 'edit', { queryClient, address: 'host' })
    await expect(task).rejects.toThrow('offline')
    expect(operations).toEqual([{ type: 'inspectBranches', cwd }])
    queryClient.clear()
  })

  test('requests all checkouts in one RPC and preserves missing status and incomplete discovery', async () => {
    const repositories = {
      type: 'repositories' as const, incomplete: true, entries: [{ root: repository, status: null }],
    }
    const { client, operations } = workspaceDaemon(() => repositories)
    expect(await inspectWorkspaceRepositories(client, cwd)).toEqual(repositories)
    expect(operations).toEqual([{ type: 'inspectBranches', cwd, recursive: true }])
    expect(daemonKeys.workspaceRepositories('host', cwd)).not.toEqual(daemonKeys.workspace('host', cwd))
  })

  test('keeps the normal picker available on older daemons that ignore recursive', async () => {
    const { client, operations } = workspaceDaemon(() => ({ type: 'branches', snapshot: null }))
    expect(await inspectWorkspaceRepositories(client, cwd)).toBeNull()
    expect(await inspectWorkspaceBranches(client, cwd)).toBeNull()
    expect(operations).toEqual([
      { type: 'inspectBranches', cwd, recursive: true },
      { type: 'inspectBranches', cwd },
    ])
  })

  test('scopes diffs and their cache keys to a checkout', async () => {
    const { client, operations } = workspaceDaemon((op) => {
      if (op.type !== 'collectReviewDiff') throw new Error('unexpected operation')
      return {
        type: 'reviewDiff',
        data: {
          source: op.source, numstat: '', patch: '', completeContext: false,
          stagedPaths: ['both'], unstagedPaths: ['both'],
        },
      }
    })
    const result = await collectWorkspaceDiff(client, cwd, 'uncommitted', repository)
    expect(result).toMatchObject({ stagedPaths: ['both'], unstagedPaths: ['both'] })
    await collectWorkspaceDiff(client, cwd, 'staged')
    expect(operations).toEqual([
      { type: 'collectReviewDiff', cwd, repository, source: 'uncommitted' },
      { type: 'collectReviewDiff', cwd, source: 'staged' },
    ])
    const root = daemonKeys.workspaceDiffRoot('host', cwd)
    const base = daemonKeys.workspaceDiff('host', cwd, 'staged')
    expect(base).toEqual([...root, JSON.stringify('staged')])
    expect(daemonKeys.workspaceDiff('host', cwd, 'staged', repository)).toEqual([...base, repository])
  })

  test('uses literal checkout-relative filenames and sends fetch/pull to the selected root', async () => {
    const { client, operations } = workspaceDaemon()
    const relativePath = 'src/a b[1]*.ts'
    await setReviewFileStaged(client, cwd, repository, relativePath, true)
    await setReviewFileStaged(client, cwd, repository, relativePath, false)
    await fetchRepository(client, repository)
    await pullRepository(client, repository)
    expect(operations).toEqual([
      { type: 'setReviewFileStaged', cwd, repository, relative_path: relativePath, staged: true },
      { type: 'setReviewFileStaged', cwd, repository, relative_path: relativePath, staged: false },
      { type: 'fetch', cwd: repository },
      { type: 'pull', cwd: repository },
    ])
  })

  test('pins inspection, message generation, staged commit and push to one checkout', async () => {
    const { client, operations } = workspaceDaemon((op) => {
      if (op.type === 'inspectCommit') {
        return {
          type: 'commitSnapshot',
          snapshot: {
            branch: 'main', additions: 2, deletions: 0, staged_additions: 1, staged_deletions: 0,
            has_staged: true, has_unstaged: true, can_push: true, push_destination: 'origin/main',
          },
        }
      }
      if (op.type === 'generateCommitMessage') return { type: 'commitMessage', message: 'review' }
      return { type: 'ack' }
    })
    expect(await inspectWorkspaceCommit(client, cwd, repository)).toMatchObject({ push_destination: 'origin/main' })
    expect(await generateWorkspaceCommitMessage(client, cwd, true, invocation, repository)).toBe('review')
    await commitWorkspace(client, cwd, 'review', true, true, repository)
    await pushWorkspace(client, cwd, repository)
    expect(operations).toEqual([
      { type: 'inspectCommit', cwd, repository },
      { type: 'generateCommitMessage', cwd, repository, include_unstaged: false, invocation },
      { type: 'reviewCommit', cwd, repository, message: 'review', push: true },
      { type: 'reviewPush', cwd, repository },
    ])
  })

  test('passes the reviewed revision to all four writes without ever replaying stale actions', async () => {
    const { client, operations } = workspaceDaemon(() => {
      throw new Error('Git target changed since inspection')
    })
    for (const root of [repository, null]) {
      await expect(commitWorkspace(client, cwd, 'change', false, true, root, 'original'))
        .rejects.toThrow('target changed')
      await expect(pushWorkspace(client, cwd, root, 'original')).rejects.toThrow('target changed')
    }
    expect(operations).toMatchObject(['reviewCommit', 'reviewPush', 'commit', 'push']
      .map((type) => ({ type, expected_revision: 'original' })))
  })

  test('preserves legacy workspace commands and include-unstaged behavior without a target', async () => {
    const { client, operations } = workspaceDaemon((op) => op.type === 'generateCommitMessage'
      ? { type: 'commitMessage', message: 'all' }
      : { type: 'ack' })
    await generateWorkspaceCommitMessage(client, cwd, true, invocation)
    await commitWorkspace(client, cwd, 'all', true, false, null)
    await pushWorkspace(client, cwd)
    expect(operations).toEqual([
      { type: 'generateCommitMessage', cwd, include_unstaged: true, invocation },
      { type: 'commit', cwd, message: 'all', include_unstaged: true, push: false },
      { type: 'push', cwd },
    ])
  })

  test('never retries a failed review write against the workspace or accepts a non-ack', async () => {
    const { client, operations } = workspaceDaemon((op) => {
      if (op.type === 'reviewCommit') return { type: 'commitPushFailed', target_changed: false }
      return { type: 'branches', snapshot: null }
    })
    await expect(commitWorkspace(client, cwd, 'review', false, true, repository))
      .rejects.toThrow('commit succeeded but push failed')
    await expect(pushWorkspace(client, cwd, repository)).rejects.toThrow('unexpected push')
    await expect(pullRepository(client, repository)).rejects.toThrow('unexpected Git')
    expect(operations.map((op) => op.type)).toEqual(['reviewCommit', 'reviewPush', 'pull'])
  })
})

describe('beginTurn', () => {
  test('preserves the original queued message id while dequeuing', () => {
    const queued = createSession('project', 'codex', false)
    queued.queued_messages = ['first', 'next'].map((id) => ({
      id, content: id, display_content: null, attachments: [], created_at: 42,
    }))
    const started = beginTurn(queued, 'first', [], 'first')
    expect(started.messages.at(-1)?.id).toBe('first')
    expect(started.queued_messages?.map((message) => message.id)).toEqual(['next'])
    expect(queued.queued_messages).toHaveLength(2)
  })
  test('puts the submitted prompt in the transcript before runtime startup', () => {
    const draft = createSession('project', 'codex', false)
    const active = beginTurn(draft, 'Build the feature')

    expect(active.status).toBe('connecting')
    expect(active.messages).toHaveLength(1)
    expect(active.messages[0]).toMatchObject({
      role: 'user',
      content: 'Build the feature',
      streaming: false,
    })
    expect(active.turns).toHaveLength(1)
    expect(draft.messages).toHaveLength(0)
  })
})

describe('browseDaemonDirectory', () => {
  test('lists an absolute directory on the daemon host', async () => {
    let command: unknown
    const result: DaemonDirectory = {
      type: 'directory',
      path: '/Users/me',
      parent: '/Users',
      home: '/Users/me',
      filesystem_root: '/',
      entries: [],
    }
    const client = {
      request: async (next: unknown) => {
        command = next
        return { type: 'workspace', result }
      },
    } as unknown as LauncherClient

    await expect(browseDaemonDirectory(client, '/Users/me')).resolves.toEqual(result)
    expect(command).toEqual({
      type: 'workspace',
      operation: { type: 'browseDirectory', path: '/Users/me' },
    })
  })

  test('uses the daemon home when no path is provided', async () => {
    let command: unknown
    const result: DaemonDirectory = {
      type: 'directory',
      path: '/Users/me',
      parent: '/Users',
      home: '/Users/me',
      filesystem_root: '/',
      entries: [],
    }
    const client = {
      request: async (next: unknown) => {
        command = next
        return { type: 'workspace', result }
      },
    } as unknown as LauncherClient

    await expect(browseDaemonDirectory(client, null)).resolves.toEqual(result)
    expect(command).toEqual({
      type: 'workspace',
      operation: { type: 'browseDirectory', path: null },
    })
  })
})

describe('probeProvider', () => {
  test('can detect an executable without starting model or version discovery', async () => {
    let command: unknown
    const client = {
      request: async (next: unknown) => {
        command = next
        return {
          type: 'providerProbe',
          probe: {
            provider: 'codex',
            installed: true,
            path: '/opt/launcher/codex',
            models: [],
            agent_presets: [],
          },
          version: null,
        }
      },
    } as unknown as LauncherClient
    // Empty override maps are omitted by serde even though the generated
    // TypeScript type currently marks the field as required.
    const settings = {} as DaemonSettings

    await expect(probeProvider(client, 'codex', settings, {
      discoverModels: false,
      probeVersion: false,
    })).resolves.toMatchObject({ installed: true, path: '/opt/launcher/codex' })
    expect(command).toEqual({
      type: 'probeProvider',
      provider: 'codex',
      binaryOverride: null,
      discoverModels: false,
      probeVersion: false,
    })
  })
})

describe('writeWorkspaceTextFile', () => {
  test('writes the edited contents through the daemon workspace API', async () => {
    let command: unknown
    const client = {
      connected: true, generation: 1, daemonInfo: { capabilities: ['versionedFiles'] },
      request: async (next: unknown) => {
        command = next
        return { type: 'workspace', result: { type: 'textFileWritten', version: 'saved' } }
      },
    } as unknown as LauncherClient

    await expect(
      writeWorkspaceTextFile(client, '/srv/launcher', 'src/app.ts', 'export const ready = true\n', 'original'),
    ).resolves.toBe('saved')
    expect(command).toEqual({
      type: 'workspace',
      operation: {
        type: 'writeTextFile',
        root: '/srv/launcher',
        relative_path: 'src/app.ts',
        content: 'export const ready = true\n',
        expected_version: 'original',
      },
    })
  })
})

describe('persistProject', () => {
  test('accepts only the id assigned by the daemon and refreshes the catalog', async () => {
    const existing = project('server', 'launcher', '/srv/launcher')
    const commands: unknown[] = []
    const client = {
      connected: true, generation: 1,
      daemonInfo: { capabilities: ['hostWorkspace'] },
      request: async (command: { type: string }) => {
        commands.push(command)
        if (command.type === 'workspace') {
          return { type: 'workspace', result: { type: 'project', project: existing } }
        }
        return { type: 'taskState', projects: [existing], sessions: [], defaultCwd: '/srv' }
      },
    } as unknown as LauncherClient
    const result = await persistProject(client, project('duplicate', 'alias', '/srv/alias'))
    expect(result.project).toEqual(existing)
    expect(result.taskState.projects).toEqual([existing])
    expect(commands).toEqual([
      { type: 'workspace', operation: { type: 'ensureProject', path: '/srv/alias' } },
      { type: 'loadTaskState' },
    ])
  })
  test('passes UNC and Unix names verbatim, even with trailing whitespace', async () => {
    for (const path of ['\\\\server\\share\\sub folder\\', '/srv/folder /', '/srv/ends in space ']) {
      const existing = project('server', 'host name', path)
      const client = {
        connected: true, generation: 1, daemonInfo: { capabilities: ['hostWorkspace'] },
        request: async (command: { type: string; operation?: { path: string } }) => {
          if (command.type === 'workspace') {
            expect(command.operation?.path).toBe(path)
            return { type: 'workspace', result: { type: 'project', project: existing } }
          }
          return { type: 'taskState', projects: [existing], sessions: [] }
        },
      } as unknown as LauncherClient
      expect((await persistProject(client, { path })).project).toEqual(existing)
    }
  })

  test('rejects a catalog if the daemon changed before its reply', async () => {
    const existing = project('server', 'launcher', '/srv/project')
    const client = {
      connected: true, generation: 1, daemonInfo: { capabilities: ['hostWorkspace'] },
      request: async (command: { type: string }) => {
        if (command.type === 'workspace') return { type: 'workspace', result: { type: 'project', project: existing } }
        client.generation++
        return { type: 'taskState', projects: [existing], sessions: [] }
      },
    }
    await expect(persistProject(client as unknown as LauncherClient, existing)).rejects.toThrow('connection changed')
  })

  test('old hosts cannot silently reintroduce snapshot writes', async () => {
    await expect(persistProject({} as LauncherClient, { path: '/project' })).rejects.toThrow('Update the daemon')
  })
})

describe('persistSession', () => {
  test('does not report a removed task as saved', async () => {
    const client = { request: async () => ({ type: 'taskStateSaved', sessions: [] }) } as unknown as LauncherClient
    await expect(persistSession(client, createSession('project', 'codex', false))).rejects.toThrow('no longer exists')
  })

  test('saves one session without reloading or replacing the catalog', async () => {
    const saved = createSession('project', 'codex', false)
    const commands: unknown[] = []
    const client = {
      request: async (command: unknown) => {
        commands.push(command)
        return { type: 'taskStateSaved', sessions: [saved] }
      },
    } as unknown as LauncherClient

    await expect(persistSession(client, saved)).resolves.toEqual(saved)
    expect(commands).toEqual([{
      type: 'saveTaskState',
      projects: [],
      liveSessionIds: [saved.id],
      sessions: [saved],
    }])
  })
})

describe('provider session resume', () => {
  const summary: ProviderSessionSummary = {
    cursor: { provider: 'claude', sessionId: 'native-session' },
    title: 'Imported terminal task',
    cwd: '/srv/launcher',
    created_at: 100,
    updated_at: 200,
  }

  test('lists the catalog and loads only the selected history', async () => {
    const history: ProviderSessionHistory = { messages: [], turns: [] }
    const commands: unknown[] = []
    const client = {
      request: async (command: unknown) => {
        commands.push(command)
        return (command as { type: string }).type === 'listProviderSessions'
          ? { type: 'providerSessions', sessions: [summary] }
          : { type: 'providerSessionHistory', history }
      },
    } as unknown as LauncherClient

    await expect(listProviderSessions(client, 'claude')).resolves.toEqual([summary])
    await expect(loadProviderSessionHistory(client, summary)).resolves.toEqual(history)
    expect(commands).toEqual([
      { type: 'listProviderSessions', provider: 'claude', limit: 250 },
      { type: 'loadProviderSession', cursor: summary.cursor, cwd: '/srv/launcher' },
    ])
  })

  test('builds a local task with the provider cursor, history, and inherited access mode', () => {
    const history = {
      messages: [{ id: 'message' }],
      turns: [{ id: 'turn' }],
    } as unknown as ProviderSessionHistory
    const session = createResumedSession('project', summary, history, 'ask')

    expect(session).toMatchObject({
      project_id: 'project',
      provider: 'claude',
      auto_title: 'Imported terminal task',
      runtime_mode: 'ask',
      provider_cursor: summary.cursor,
      created_at: 100,
      updated_at: 200,
      last_reply_at: 200,
      messages: history.messages,
      turns: history.turns,
    })
  })

  test('matches Claude replay cursors by provider and native ID', () => {
    expect(sameProviderSession(
      { provider: 'claude', sessionId: 'native-session' },
      { provider: 'claude', sessionId: 'native-session', resumeAt: 'message-2' },
    )).toBe(true)
    expect(sameProviderSession(
      { provider: 'claude', sessionId: 'native-session' },
      { provider: 'codex', threadId: 'native-session' },
    )).toBe(false)
  })
})

describe('selectableProjects', () => {
  test('represents projectless tasks as one choice while preserving the selected workspace', () => {
    const ordinary = project('repo', 'launcher', '/srv/launcher')
    const first = project('one', 'No project', '/home/me/.launcher/projects/one')
    const selected = project('two', 'No project', '/home/me/.launcher/projects/two')

    expect(selectableProjects([ordinary, first, selected], selected)).toEqual([
      selected,
      ordinary,
    ])
  })
})

describe('removeSession', () => {
  test('removes only the selected session through the daemon', async () => {
    const commands: unknown[] = []
    const client = {
      request: async (next: unknown) => {
        commands.push(next)
        if ((next as { type: string }).type === 'removeSession') {
          return { type: 'ack' }
        }
        if ((next as { type: string }).type === 'loadTaskState') {
          return {
            type: 'taskState',
            projects: [],
            sessions: [{ id: 'keep' }],
            defaultCwd: '/srv',
            projectlessRoot: '/srv/.launcher/projects',
          }
        }
        throw new Error('unexpected command')
      },
    } as unknown as LauncherClient

    const next = await removeSession(client, 'remove')

    expect(next.sessions.map((session) => session.id)).toEqual(['keep'])
    expect(commands).toEqual([
      { type: 'removeSession' },
      { type: 'loadTaskState' },
    ])
  })
})

function project(id: string, name: string, path: string): Project {
  return { id, name, path, created_at: 0 }
}
