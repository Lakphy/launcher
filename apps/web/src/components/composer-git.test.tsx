import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { act, createRef, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, expect, test, vi } from 'vitest'
import { createSession, daemonKeys } from '@/lib/daemon-api'
import { mergeDeferredDraft, MissingRollbackNotice, type DraftInput } from '@/lib/composer-drafts'
import { RuntimeProvider, useRuntime } from '@/lib/runtime-context'
import { Composer, type ComposerProps } from './composer'

const client = vi.hoisted(() => ({
  request: vi.fn(), phase: 'connected', connected: true,
  notify: async () => {}, subscribe: () => () => {},
}))
vi.mock('@/lib/daemon-context', () => ({
  useDaemon: () => ({ client, config: { address: 'host' }, phase: client.phase }),
}))
vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  keyframes: () => '',
  props: () => ({}),
}))
vi.mock('@ui-sdk/react/toast', () => ({
  toast: Object.assign(vi.fn(), { success: vi.fn(), error: vi.fn() }),
}))
vi.mock('./daemon-file-picker', () => ({ DaemonFilePicker: () => null }))
vi.mock('./image-preview', () => ({ ImagePreview: () => null }))
vi.mock('./goal-dialog', () => ({ GoalDialog: () => null }))
vi.mock('./model-picker', () => ({ ModelPicker: () => null }))
vi.mock('./primitives', () => ({
  ActionMenu: () => null,
  IconButton: () => null,
  Button: () => null,
  Skeleton: () => null,
  HintTooltip: ({ children }: { children: ReactNode }) => children,
  MenuChip: ({ children }: { children: ReactNode }) => <span data-chip="">{children}</span>,
  TextField: () => null,
  FloatingPopover: ({ open, trigger, children }: {
    open: boolean
    trigger: ReactNode
    children: ReactNode
  }) => <>{trigger}{open && children}</>,
}))

const cwd = '/repo/pkg'
const snapshot = {
  repository: '/repo',
  current: 'main',
  default_branch: 'topic',
  branches: [
    { name: 'main', checked_out_elsewhere: false },
    { name: 'topic', checked_out_elsewhere: false },
    { name: 'occupied', checked_out_elsewhere: true },
  ],
}

afterEach(() => {
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  client.request.mockReset()
  client.phase = 'connected'
})

// Exercise the real command resolution, checkout RPC, cache and Git lock.
async function submitGitCommand(
  overrides: Partial<ComposerProps> = {},
  acceptSuggestion = false,
  staleCatalog = false,
  branches: typeof snapshot | null = snapshot,
) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const host = document.createElement('div')
  const root = createRoot(host)
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  cache.setQueryData(daemonKeys.settings('host'), {})
  cache.setQueryData(daemonKeys.workspace('host', cwd), branches)
  cache.setQueryData(daemonKeys.slashCommands('host', 'codex', cwd, null), [
    { name: 'branch', scope: 'Launcher', template: null, description: 'Branches' },
    { name: 'commit', scope: 'Launcher', template: null, description: 'Commit' },
    { name: 'diff', scope: 'Builtin', template: null, description: 'Diff', bridged: true },
  ])
  if (staleCatalog) await cache.invalidateQueries({ queryKey: daemonKeys.workspaceCommands('host', cwd) })
  const props = {
    session: createSession('project', 'codex', false),
    project: { id: 'project', path: cwd, name: 'Project', created_at: 1 },
    projects: [],
    cwd,
    settings: undefined,
    probes: {},
    isRunning: false,
    supportsSteer: false,
    modelPickerOpen: false,
    usageOpen: false,
    draftText: '/branch',
    draftAttachments: [],
    textareaRef: createRef<HTMLTextAreaElement>(),
    onDraftChange: vi.fn(),
    onLocalSlashCommand: vi.fn(() => true),
    onSubmit: vi.fn(),
    onUpdateSession: vi.fn(),
    onModelPickerOpenChange: vi.fn(),
    onUsageOpenChange: vi.fn(),
    onSteer: vi.fn(),
    onCancel: vi.fn(),
    onRemoveQueued: vi.fn(),
    onSelectProject: vi.fn(),
    onAddProject: vi.fn(),
    onGoalOperation: vi.fn(),
    onRespondPermission: vi.fn(),
    onRespondUserInput: vi.fn(),
    onOpenResumePicker: vi.fn(),
    ...overrides,
  } satisfies ComposerProps
  await act(async () => root.render(
    <QueryClientProvider client={cache}>
      <Composer {...props} />
    </QueryClientProvider>,
  ))
  if (acceptSuggestion) {
    const textarea = props.textareaRef.current!
    await act(async () => {
      textarea.setSelectionRange(props.draftText.length, props.draftText.length)
      textarea.click()
    })
  }
  await act(async () => {
    props.textareaRef.current!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
  })
  const button = (name: string) => Array.from(host.querySelectorAll('button'))
    .find((item) => item.textContent.startsWith(name))
  return {
    props,
    cache,
    button,
    host,
    cleanup: () => {
      act(() => root.unmount())
      cache.clear()
    },
  }
}

test('a non-Git project shows backup guidance and does not interrupt an informed send', async ({ onTestFinished }) => {
  const { props, host, cleanup } = await submitGitCommand({ draftText: 'fix file' }, false, false, null)
  onTestFinished(cleanup)
  expect(host.querySelector('[role="status"]')?.textContent).toContain('No Git working tree')
  expect(host.textContent).toContain('Copy important files outside this folder')
  expect(props.onSubmit).toHaveBeenCalledExactlyOnceWith('fix file', [], undefined)
  expect(client.request).not.toHaveBeenCalled()
})

test('a paused submission requests draft recovery for the original session', async ({ onTestFinished }) => {
  const { props, cleanup } = await submitGitCommand({
    draftText: 'edit file',
    onSubmit: vi.fn().mockRejectedValue(new MissingRollbackNotice('Not sent')),
  })
  onTestFinished(cleanup)
  expect(props.onDraftChange).toHaveBeenLastCalledWith(
    'edit file', [], { type: 'restore', pausedSessionId: props.session.id },
  )
})

test('an upload and a rejected send preserve input typed while both are pending', async ({ onTestFinished }) => {
  const target = { type: 'session', sessionId: 'task' } as const
  let draft: DraftInput = { text: 'submitted', attachments: [] }
  let reject!: (error: Error) => void
  const pending = new Promise<void>((_, fail) => { reject = fail })
  const { host, props, cleanup } = await submitGitCommand({
    draftText: draft.text,
    onSubmit: () => pending,
    onDraftChange(text, attachments, edit) {
      const next = { text, attachments }
      draft = edit ? mergeDeferredDraft({ 'session:task': draft }, {}, target, next, edit) : next
    },
  })
  onTestFinished(cleanup)
  expect(draft.text).toBe('')
  let finish!: (value: unknown) => void
  client.request.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve }))
  const input = host.querySelector<HTMLInputElement>('input[type="file"]')!
  Object.defineProperty(input, 'files', { value: [new File(['readme'], 'README.txt')] })
  await act(async () => { input.dispatchEvent(new Event('change', { bubbles: true })) })
  await vi.waitFor(() => expect(client.request).toHaveBeenCalledWith(
    expect.objectContaining({ type: 'importAttachment' }),
  ))
  props.onDraftChange('new typing', [])
  await act(async () => {
    finish({ type: 'attachmentStored', attachment: { name: 'README.txt', path: '/doc', isDir: false } })
  })
  expect(draft.text).toBe('new typing')
  expect(draft.attachments.map((file) => file.name)).toEqual(['README.txt'])
  await act(async () => { reject(new Error('send failed')) })
  expect(draft.text).toBe('submitted\n\nnew typing')
  expect(draft.attachments.map((file) => file.name)).toEqual(['README.txt'])
})

test('an unseen missing checkpoint restores a blank task and respects edits before retry', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const root = createRoot(document.createElement('div'))
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const session = createSession('project', 'codex', false)
  const project = { id: 'project', path: cwd, name: 'Example', created_at: 1 }
  cache.setQueryData(daemonKeys.taskState('host'), { type: 'taskState', projects: [project], sessions: [] })
  cache.setQueryData(daemonKeys.workspace('host', cwd), snapshot)
  client.request.mockImplementation(async (command) => {
    switch (command.type) {
      case 'attachSession': return { type: 'sessionRuntime', runtimeId: 'runtime', supportsSteer: true }
      case 'loadTaskState': return { type: 'taskState', projects: [project], sessions: [] }
      case 'workspace':
        expect(command.operation).toMatchObject({ type: 'captureTurnStart', cwd, report_available: true })
        return { type: 'workspace', result: { type: 'bool', value: false } }
      case 'saveTaskState': return { type: 'taskStateSaved', sessions: command.sessions }
      case 'prompt': return { type: 'ack' }
      default: throw new Error(command.type)
    }
  })
  let runtime!: ReturnType<typeof useRuntime>
  function Probe() {
    runtime = useRuntime()
    return null
  }
  onTestFinished(() => {
    act(() => root.unmount())
    cache.clear()
  })
  await act(async () => root.render(
    <QueryClientProvider client={cache}>
      <RuntimeProvider><Probe /></RuntimeProvider>
    </QueryClientProvider>,
  ))
  await act(async () => {
    await expect(runtime.sendPrompt(session, 'edit file')).rejects.toThrow('Message not sent')
  })
  expect(cache.getQueryData(daemonKeys.workspace('host', cwd))).toBeNull()
  expect(cache.getQueryData(daemonKeys.session('host', session.id))).toBeUndefined()
  expect(cache.getQueryData(daemonKeys.taskState('host'))).toMatchObject({ sessions: [] })
  const writes = () => client.request.mock.calls.map(([cmd]) => cmd.type)
    .filter((name) => ['saveTaskState', 'start', 'prompt'].includes(name))
  expect(writes()).toEqual([])
  const retry = { ...session, model: 'changed-model' }
  await act(async () => runtime.sendPrompt(retry, 'edit file', [], undefined, undefined, cwd))
  expect(writes()).toEqual(['saveTaskState', 'prompt'])
  expect(cache.getQueryData(daemonKeys.session('host', session.id))).toMatchObject({ model: retry.model })
})

test('/branch checks out via the daemon and refreshes branch, diff and file state', async ({ onTestFinished }) => {
  const { props, cache, button, cleanup } = await submitGitCommand()
  onTestFinished(cleanup)
  expect(props.onSubmit).not.toHaveBeenCalled()
  expect(props.onLocalSlashCommand).not.toHaveBeenCalled()
  expect(props.onDraftChange).toHaveBeenCalledWith('', [])
  expect(button('occupied')?.disabled).toBe(true)
  const diff = daemonKeys.workspaceDiff('host', cwd, 'uncommitted')
  const file = daemonKeys.workspaceFile('host', cwd, 'a.ts')
  cache.setQueryData(diff, {})
  cache.setQueryData(file, 'old')
  const updated = { ...snapshot, current: 'topic' }
  client.request
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'branchChanged', snapshot: updated } })
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'branches', snapshot: updated } })
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'slashCommands', commands: [] } })
  await act(async () => button('topic')!.click())
  expect(client.request.mock.calls.map(([request]) => request.operation)).toEqual([
    { type: 'checkoutBranch', cwd, branch: 'topic', create: false, repository: snapshot.repository },
    { type: 'inspectBranches', cwd },
    { type: 'discoverSlashCommands', provider: 'codex', project_root: cwd, binary_override: null },
  ])
  expect(cache.getQueryData(daemonKeys.slashCommands('host', 'codex', cwd, null))).toEqual([])
  expect(cache.getQueryData(daemonKeys.workspace('host', cwd))).toEqual(updated)
  expect(cache.getQueryState(diff)?.isInvalidated).toBe(true)
  expect(cache.getQueryState(file)?.isInvalidated).toBe(true)
})

test('a planned worktree only records its base branch', async ({ onTestFinished }) => {
  const { props, button, cleanup, host } = await submitGitCommand({
    draftText: '/br',
    session: createSession('project', 'codex', true),
    hasUnsavedFiles: true,
  }, true)
  onTestFinished(cleanup)
  expect(Array.from(host.querySelectorAll('[data-chip]'), (el) => el.textContent)).toContain('topic')
  await act(async () => button('occupied')!.click())
  expect(props.onUpdateSession).toHaveBeenCalledWith({ workspace: { kind: 'newWorktree', baseBranch: 'occupied' } })
  expect(client.request).not.toHaveBeenCalled()
})

test('unsaved files prevent a checkout, including for an existing worktree', async ({ onTestFinished }) => {
  const session = createSession('project', 'codex', false)
  session.workspace = { kind: 'worktree', path: cwd, branch: 'obsolete' }
  const { button, host, cleanup } = await submitGitCommand({ session, hasUnsavedFiles: true })
  onTestFinished(cleanup)
  expect(Array.from(host.querySelectorAll('[data-chip]'), (el) => el.textContent)).toContain('main')
  expect(host.textContent).not.toContain('obsolete')
  expect(host.querySelector('[role="status"]')).not.toBeNull()
  expect(button('topic')?.disabled).toBe(true)
  await act(async () => button('topic')!.click())
  expect(client.request).not.toHaveBeenCalled()
})

for (const name of ['commit', 'diff']) {
  test(`accepting /${name} from the keyboard opens its local UI`, async ({ onTestFinished }) => {
    const { props, cleanup } = await submitGitCommand({ draftText: `/${name.slice(0, 2)}` }, true)
    onTestFinished(cleanup)
    expect(props.onLocalSlashCommand).toHaveBeenCalledExactlyOnceWith(name, '')
    expect(props.onSubmit).not.toHaveBeenCalled()
    expect(props.onDraftChange).toHaveBeenCalledWith('', [])
  })
}

for (const state of ['running', 'disconnected']) {
  test(`${state} blocks /branch without sending it to the provider`, async ({ onTestFinished }) => {
    if (state === 'disconnected') client.phase = state
    const { props, button, cleanup } = await submitGitCommand({ isRunning: state === 'running' })
    onTestFinished(cleanup)
    expect(button('topic')).toBeUndefined()
    expect(props.onSubmit).not.toHaveBeenCalled()
    expect(client.request).not.toHaveBeenCalled()
  })
}

test('a failed checkout refreshes Git state and permits retry without exposing Git output', async ({ onTestFinished }) => {
  const { button, cleanup } = await submitGitCommand()
  onTestFinished(cleanup)
  client.request
    .mockRejectedValueOnce(new Error('sensitive remote details'))
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'branches', snapshot } })
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'slashCommands', commands: [] } })
  await act(async () => button('topic')!.click())
  expect(client.request.mock.calls[1]![0].operation).toEqual({ type: 'inspectBranches', cwd })
  expect(button('topic')?.disabled).toBe(false)
  expect(toast.error).toHaveBeenCalledOnce()
  expect(vi.mocked(toast.error).mock.calls[0]![0]).not.toContain('sensitive remote details')
})

test('a provider-owned /branch bypasses the local picker', async ({ onTestFinished }) => {
  const session = createSession('project', 'codex', false)
  session.available_commands = [{ name: 'branch', description: 'Provider action' }]
  const { props, button, cleanup } = await submitGitCommand({ session })
  onTestFinished(cleanup)
  expect(button('topic')).toBeUndefined()
  expect(props.onSubmit).toHaveBeenCalledWith('/branch', [], undefined)
  expect(props.onLocalSlashCommand).not.toHaveBeenCalled()
  expect(client.request).not.toHaveBeenCalled()
})

test('a catalog invalidated by checkout cannot intercept a new branch’s command', async ({ onTestFinished }) => {
  let release!: () => void
  const discovery = new Promise<void>((resolve) => { release = resolve })
  client.request.mockReturnValueOnce(discovery.then(() => ({
    type: 'workspace',
    result: { type: 'slashCommands', commands: [{ name: 'commit', scope: 'Project', template: 'custom' }] },
  })))
  const { props, cleanup } = await submitGitCommand({ draftText: '/commit' }, false, true)
  onTestFinished(cleanup)
  expect(client.request).toHaveBeenCalledOnce()
  expect(props.onDraftChange).not.toHaveBeenCalled()
  expect(props.onLocalSlashCommand).not.toHaveBeenCalled()
  expect(props.onSubmit).not.toHaveBeenCalled()
  await act(async () => release())
})
