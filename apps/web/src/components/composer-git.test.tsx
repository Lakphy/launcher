import type { SequencedEvent } from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { act, createRef, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, expect, test, vi } from 'vitest'
import { useWorkspaceGitAccess } from '@/hooks/use-daemon-data'
import { createSession, daemonKeys } from '@/lib/daemon-api'
import { mergeDeferredDraft, type DraftInput } from '@/lib/composer-drafts'
import { RuntimeProvider, useRuntime } from '@/lib/runtime-context'
import { Composer, type ComposerProps } from './composer'

const client = vi.hoisted(() => ({
  request: vi.fn(), phase: 'connected', connected: true,
  notify: async () => {},
  subscribe: vi.fn((_sessionId: string, _runtimeId: string, _listener: (event: SequencedEvent) => void) => () => {}),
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
  ActionMenu: ({ sections }: { sections: { items: { id: string; onSelect: () => void }[] }[] }) => {
    const local = sections.flatMap(({ items }) => items).find((item) => item.id === 'local')
    return local ? <button data-worktree-menu="" onClick={local.onSelect} /> : null
  },
  IconButton: () => null,
  Button: ({ children, onClick, disabled }: { children: ReactNode; onClick: () => void; disabled?: boolean }) => (
    <button type="button" data-action="" disabled={disabled} onClick={onClick}>{children}</button>
  ),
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
  overrides: Partial<Omit<ComposerProps, 'git'>> = {},
  acceptSuggestion = false,
  staleCatalog = false,
  branches: typeof snapshot | null | 'pending' | 'error' = snapshot,
  nested: string[] = [],
) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const host = document.createElement('div')
  const root = createRoot(host)
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  cache.setQueryData(daemonKeys.settings('host'), {})
  if (branches === 'pending') client.request.mockReturnValueOnce(new Promise(() => {}))
  else if (branches === 'error') client.request.mockRejectedValueOnce(new Error('offline'))
  else cache.setQueryData(daemonKeys.workspace('host', cwd), branches)
  if (!branches) {
    cache.setQueryData(daemonKeys.workspaceRepositories('host', cwd), {
      type: 'repositories', entries: nested.map((path) => ({ root: path, status: null })), incomplete: false,
    })
  }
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
  } satisfies Omit<ComposerProps, 'git'>
  function WorkspaceComposer() {
    const git = useWorkspaceGitAccess(cwd)
    return <Composer {...props} git={git} />
  }
  await act(async () => root.render(
    <QueryClientProvider client={cache}>
      <WorkspaceComposer />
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

test('a non-Git project accepts a prompt without a warning', async ({ onTestFinished }) => {
  const { props, host, cleanup } = await submitGitCommand({ draftText: 'fix file' }, false, false, null)
  onTestFinished(cleanup)
  expect(host.querySelector('[role="status"]')).toBeNull()
  expect(host.querySelector('[data-worktree-menu]')).toBeNull()
  expect(props.onSubmit).toHaveBeenCalledExactlyOnceWith('fix file', [], undefined)
  expect(client.request).not.toHaveBeenCalled()
})

test('project changes probe children only for non-checkouts and keep empty scans quiet', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  notifyManager.setScheduler(queueMicrotask)
  const root = createRoot(document.createElement('div'))
  const cache = new QueryClient()
  onTestFinished(() => {
    act(() => root.unmount())
    cache.clear()
    notifyManager.setScheduler(defaultScheduler)
  })
  client.request.mockImplementation(async ({ operation }) => ({
    type: 'workspace',
    result: operation.recursive
      ? {
          type: 'repositories',
          entries: operation.cwd === '/parent' ? [{ root: '/parent/child', status: null }] : [],
          incomplete: true,
        }
      : { type: 'branches', snapshot: operation.cwd === cwd ? snapshot : null },
  }))
  let git!: ReturnType<typeof useWorkspaceGitAccess>
  function Probe({ path }: { path?: string }) {
    git = useWorkspaceGitAccess(path)
    return null
  }
  const select = (path?: string) => act(async () => root.render(
    <QueryClientProvider client={cache}><Probe path={path} /></QueryClientProvider>,
  ))
  await select(cwd)
  expect(git.canReview).toBe(true)
  expect(git.outsideCheckout).toBe(false)
  await select('/parent')
  expect(git.canReview).toBe(true)
  expect(git.outsideCheckout).toBe(true)
  await select('/plain')
  expect(git.canReview).toBe(false)
  expect(git.outsideCheckout).toBe(true)
  await select()
  expect(git.canReview).toBe(false)
  expect(git.outsideCheckout).toBe(false)
  await select('/parent')
  expect(git.canReview).toBe(true)
  expect(client.request.mock.calls.map(([command]) => command.operation)).toEqual([
    { type: 'inspectBranches', cwd },
    { type: 'inspectBranches', cwd: '/parent' },
    { type: 'inspectBranches', cwd: '/parent', recursive: true },
    { type: 'inspectBranches', cwd: '/plain' },
    { type: 'inspectBranches', cwd: '/plain', recursive: true },
  ])
  expect(toast).not.toHaveBeenCalled()
  expect(toast.error).not.toHaveBeenCalled()
})

for (const name of ['branch', 'commit', 'diff']) {
  test(`a plain folder hides local /${name} and does not forward it`, async ({ onTestFinished }) => {
    const { props, host, cleanup } = await submitGitCommand({ draftText: `/${name}` }, true, false, null)
    onTestFinished(cleanup)
    expect(host.querySelector('[role="option"]')).toBeNull()
    expect(props.onSubmit).not.toHaveBeenCalled()
    expect(props.onLocalSlashCommand).not.toHaveBeenCalled()
    expect(props.onDraftChange).not.toHaveBeenCalled()
  })
}

for (const state of ['pending', 'error'] as const) {
  test(`a ${state} probe leaves the worktree plan intact until explicitly cancelled`, async ({ onTestFinished }) => {
    const { props, host, cleanup } = await submitGitCommand({
      session: createSession('project', 'codex', true),
    }, false, false, state)
    onTestFinished(cleanup)
    expect(props.onUpdateSession).not.toHaveBeenCalled()
    await act(async () => host.querySelector<HTMLButtonElement>('[data-worktree-menu]')!.click())
    expect(props.onUpdateSession).toHaveBeenCalledExactlyOnceWith({ workspace: { kind: 'local' } })
  })
}

test('a folder with nested repositories offers review without a worktree picker', async ({ onTestFinished }) => {
  const { props, host, cleanup } = await submitGitCommand(
    { draftText: '/di' }, true, false, null, [cwd + '/nested'],
  )
  onTestFinished(cleanup)
  expect(host.querySelector('[data-worktree-menu]')).toBeNull()
  expect(props.onLocalSlashCommand).toHaveBeenCalledExactlyOnceWith('diff', '')
  expect(client.request).not.toHaveBeenCalled()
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
  expect(draft.attachments[0]?.tag?.source).toBe('pending')
  props.onDraftChange(draft.text + ' new typing', draft.attachments)
  await act(async () => {
    finish({ type: 'attachmentStored', attachment: { name: 'README.txt', path: '/doc', isDir: false } })
  })
  expect(draft.text).toBe('/doc new typing')
  expect(draft.attachments.map((file) => file.name)).toEqual(['README.txt'])
  await act(async () => { reject(new Error('send failed')) })
  expect(draft.text).toBe('submitted\n\n/doc new typing')
  expect(draft.attachments[0]?.tag?.start).toBe('submitted\n\n'.length)
  expect(draft.attachments.map((file) => file.name)).toEqual(['README.txt'])
})

test('queue buttons and the empty-draft shortcut steer the original row without deleting it first', async ({ onTestFinished }) => {
  const file = { name: 'a.ts', path: '/repo/a.ts', mention: 'a.ts', is_dir: false, is_image: false }
  const first = { id: 'one', content: 'review @a.ts', display_content: 'review', attachments: [file], created_at: 123 }
  const second = { ...first, id: 'two' }
  let fail!: (reason: Error) => void
  const onSteer = vi.fn().mockImplementationOnce(() => new Promise<void>((_, reject) => { fail = reject }))
  const { props, host, cleanup } = await submitGitCommand({
    session: { ...createSession('project', 'codex', false), status: 'working', queued_messages: [first, second] },
    isRunning: true,
    supportsSteer: true,
    draftText: '',
    onSteer,
  })
  onTestFinished(cleanup)
  const buttons = Array.from(host.querySelectorAll('button')).filter((button) => button.textContent === 'Steer')
  expect(buttons).toHaveLength(2)
  await act(async () => {
    props.textareaRef.current!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', metaKey: true, bubbles: true }))
    buttons[0]!.click()
    buttons[1]!.click()
  })
  expect(onSteer).toHaveBeenCalledTimes(2)
  expect(onSteer).toHaveBeenNthCalledWith(1, 'review', [file], first.content, first)
  expect(onSteer).toHaveBeenNthCalledWith(2, 'review', [file], second.content, second)
  await act(async () => { fail(new Error('disconnected')) })
  expect(toast.error).toHaveBeenCalledWith('disconnected')
  await act(async () => buttons[0]!.click())
  expect(onSteer).toHaveBeenNthCalledWith(3, 'review', [file], first.content, first)
  expect(props.onRemoveQueued).not.toHaveBeenCalled()
  expect(props.onDraftChange).not.toHaveBeenCalled()
})

test.for(['idle', 'failed', 'connecting'] as const)('the %s queue only offers valid submissions', async (status, { onTestFinished }) => {
  const first = { id: 'one', content: 'first', created_at: 1 }
  const second = { id: 'two', content: 'second', created_at: 2 }
  const { props, host, cleanup } = await submitGitCommand({
    session: { ...createSession('project', 'codex', false), status, queued_messages: [first, second] },
    isRunning: status === 'connecting',
    supportsSteer: true,
    draftText: '',
  })
  onTestFinished(cleanup)
  const buttons = Array.from(host.querySelectorAll<HTMLButtonElement>('button[data-action]'))
  expect(buttons.map((button) => button.disabled)).toEqual([status !== 'idle', true])
  await act(async () => { for (const button of buttons) button.click() })
  expect(props.onSteer).toHaveBeenCalledTimes(status === 'idle' ? 1 : 0)
  if (status === 'idle') expect(props.onSteer).toHaveBeenCalledWith('first', [], 'first', first)
  expect(props.onRemoveQueued).not.toHaveBeenCalled()
})

test('a local task sends its first and queued prompts without workspace requests', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const root = createRoot(document.createElement('div'))
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const session = createSession('project', 'codex', false)
  const project = { id: 'project', path: cwd, name: 'Example', created_at: 1 }
  cache.setQueryData(daemonKeys.taskState('host'), { type: 'taskState', projects: [project], sessions: [] })
  client.request.mockImplementation(async (command) => {
    switch (command.type) {
      case 'attachSession': return { type: 'sessionRuntime', runtimeId: 'runtime', supportsSteer: true }
      case 'loadTaskState': return { type: 'taskState', projects: [project], sessions: [] }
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
  await act(async () => runtime.sendPrompt(session, 'edit file'))
  await act(async () => runtime.sendPrompt(session, 'cancel me'))
  await act(async () => runtime.sendPrompt(session, 'next file'))
  const queued = cache.getQueryData<typeof session>(daemonKeys.session('host', session.id))!.queued_messages!
  const prompts = () => client.request.mock.calls
    .map(([command]) => command)
    .filter((command) => command.type === 'prompt')
    .map((command) => command.prompt)
  expect(prompts()).toEqual(['edit file'])
  const [, runtimeId, receive] = client.subscribe.mock.calls[0]!
  await act(async () => {
    receive({
      sessionId: session.id, runtimeId, epoch: 'epoch', sequence: 1,
      event: { kind: 'turnFinished', payload: { success: true, summary: null } },
    })
    // The save triggered by turnFinished still contains both queued rows.
    await runtime.removeQueuedMessage(session.id, queued[0]!.id)
    await vi.waitFor(() => expect(prompts()).toEqual(['edit file', 'next file']))
  })
  expect(client.request.mock.calls.map(([command]) => command.type)).not.toContain('workspace')
  expect(cache.getQueryData(daemonKeys.session('host', session.id))).toMatchObject({
    queued_messages: [],
    turns: [{ status: 'completed' }, { status: 'running' }],
  })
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
  expect(host.querySelector('[data-worktree-menu]')).not.toBeNull()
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

test('a provider-owned /branch remains available outside a checkout', async ({ onTestFinished }) => {
  const session = createSession('project', 'codex', false)
  session.available_commands = [{ name: 'branch', description: 'Provider action' }]
  const { props, button, cleanup } = await submitGitCommand({ session }, false, false, null)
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
