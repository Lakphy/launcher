import type { CommitSnapshot, LauncherClient } from '@launcher/client'
import { act, useState, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, expect, onTestFinished, test, vi } from 'vitest'
import { runGitOperation } from '@/hooks/use-git-operation'
import { CommitDialog } from './commit-dialog'

// Vitest doesn't run the StyleX compiler. Keep the real dialog controls,
// repository lock and daemon RPC wrappers.
vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  props: () => ({}),
}))
vi.mock('./primitives/dialog', () => ({
  ModalDialog: ({ children }: { children: ReactNode }) => children,
  ModalTitle: ({ children }: { children: ReactNode }) => children,
}))
// The app deduplicates the SDK's React runtime in Vite. Vitest's external
// SDK resolves another React instance, so use the native input in this test.
vi.mock('./primitives/checkbox', () => ({
  CheckBox: ({ checked, disabled, onCheckedChange }: {
    checked: boolean
    disabled: boolean
    onCheckedChange: (value: boolean) => void
  }) => (
    <input type="checkbox" role="checkbox" checked={checked} disabled={disabled}
      onChange={(event) => onCheckedChange(event.target.checked)} />
  ),
}))
vi.mock('@ui-sdk/react/toast', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))

const client = vi.hoisted(() => ({ request: vi.fn(), phase: 'connected', connectionCount: 1 }))
vi.mock('@/lib/daemon-context', () => ({
  useDaemon: () => ({ client, phase: client.phase, connectionCount: client.connectionCount, config: { address: 'host' } }),
}))

afterEach(() => {
  client.request.mockReset()
  client.phase = 'connected'
  client.connectionCount = 1
})

const cwd = '/project'
const repository = '/project/packages/nested'
const invocation = { provider: 'codex' as const, binary: 'codex', model: null, reasoning_effort: null }
const staged: CommitSnapshot = {
  branch: 'topic',
  additions: 5,
  deletions: 0,
  staged_additions: 5,
  staged_deletions: 0,
  has_staged: true,
  has_unstaged: false,
  can_push: false,
  push_destination: 'origin/topic',
  revision: 'first',
}

function inspected(snapshot: CommitSnapshot) {
  return { type: 'workspace', result: { type: 'commitSnapshot', snapshot } }
}

const generated = { type: 'workspace', result: { type: 'commitMessage', message: 'generated' } }

function setupDialog() {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const host = document.createElement('div')
  const root = createRoot(host)
  onTestFinished(() => {
    act(() => root.unmount())
    vi.unstubAllGlobals()
  })
  const onCompleted = vi.fn()
  const onOpenChange = vi.fn()
  function Dialog({ target }: { target: string | null }) {
    const [open, setOpen] = useState(true)
    return (
      <CommitDialog
        open={open}
        cwd={cwd}
        checkoutRoot="/"
        repository={target}
        invocation={invocation}
        onCompleted={onCompleted}
        onOpenChange={(value) => {
          onOpenChange(value)
          setOpen(value)
        }}
      />
    )
  }
  const button = (label: string) => Array.from(host.querySelectorAll('button'))
    .find((item) => item.textContent.startsWith(label))
  const show = (target: string | null) => act(async () => root.render(<Dialog target={target} />))
  return { show, host, button, onCompleted, onOpenChange }
}

test('a local commit followed by a failed push refreshes the checkout and retries only the push', async () => {
  let sendInspection!: (response: ReturnType<typeof inspected>) => void
  const reinspection = new Promise((resolve) => { sendInspection = resolve })
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'commitMessage', message: 'first change' } })
    .mockRejectedValueOnce(new Error('commit succeeded but push failed'))
    .mockReturnValueOnce(reinspection)
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'ack' } })
  const { show, host, button, onCompleted, onOpenChange } = setupDialog()
  await show(repository)
  expect(host.textContent).toContain('origin/topic')
  expect(host.querySelector('[role="checkbox"]')).toBeNull()
  await act(async () => button('Commit and push')!.click())
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Committed locally')
  expect(onCompleted).toHaveBeenCalledTimes(1)
  expect(onOpenChange).not.toHaveBeenCalled()
  const retry = button('Push')!
  expect(retry.disabled).toBe(true)

  // Another client staged a different change before the reinspection returned.
  await act(async () => sendInspection(inspected({ ...staged, can_push: true, staged_additions: 12, revision: 'after' })))
  expect(retry.disabled).toBe(false)
  expect(button('Commit')).toBeUndefined()
  await act(async () => retry.click())
  expect(onCompleted).toHaveBeenCalledTimes(2)
  expect(onOpenChange).toHaveBeenCalledExactlyOnceWith(false)
  expect(client.request.mock.calls.map(([command]) => command.operation)).toEqual([
    { type: 'inspectCommit', cwd, repository },
    { type: 'generateCommitMessage', cwd, repository, invocation, include_unstaged: false },
    { type: 'reviewCommit', cwd, repository, message: 'first change', push: true, expected_revision: 'first' },
    { type: 'inspectCommit', cwd, repository },
    { type: 'reviewPush', cwd, repository, expected_revision: 'after' },
  ])
})

test('a generated message from a previous repository cannot trigger a commit or replace the current draft', async () => {
  let release!: () => void
  const generation = new Promise<void>((resolve) => { release = resolve })
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockReturnValueOnce(generation.then(() => ({
      type: 'workspace', result: { type: 'commitMessage', message: 'old change' },
    })))
    .mockResolvedValueOnce(inspected({ ...staged, branch: 'other' }))
  const { show, host, button, onCompleted, onOpenChange } = setupDialog()
  await show(repository)
  await act(async () => button('Commit')!.click())
  await show('/project/other')
  await act(async () => release())
  expect(host.textContent).toContain('other')
  expect(host.querySelector('textarea')?.value).toBe('')
  expect(onOpenChange).not.toHaveBeenCalled()
  expect(onCompleted).not.toHaveBeenCalled()
  expect(client.request.mock.calls.map(([command]) => command.operation)).toEqual([
    { type: 'inspectCommit', cwd, repository },
    { type: 'generateCommitMessage', cwd, repository, invocation, include_unstaged: false },
    { type: 'inspectCommit', cwd, repository: '/project/other' },
  ])
})

test('a partial success survives reconnect and cannot push a different destination', async () => {
  const committed = { ...staged, can_push: true, revision: 'committed' }
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockResolvedValueOnce(generated)
    .mockRejectedValueOnce(new Error('commit succeeded but push failed'))
    .mockResolvedValueOnce(inspected(committed))
    .mockResolvedValueOnce(inspected({ ...committed, push_destination: 'other/topic' }))
  const { show, host, button } = setupDialog()
  await show(repository)
  await act(async () => button('Commit and push')!.click())
  expect(button('Push')?.disabled).toBe(false)
  client.phase = 'error'
  await show(repository)
  expect(button('Push')?.disabled).toBe(true)
  client.phase = 'connected'
  client.connectionCount++
  await show(repository)
  expect(button('Commit')).toBeUndefined()
  expect(button('Push')?.disabled).toBe(true)
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Reopen')
  await act(async () => button('Push')!.click())
  expect(client.request).toHaveBeenCalledTimes(5)
})

test('a generator from an earlier connection cannot commit after reconnect', async () => {
  let release!: () => void
  const generation = new Promise<void>((resolve) => { release = resolve })
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockReturnValueOnce(generation.then(() => generated))
    .mockResolvedValueOnce(inspected(staged))
  const { show, host, button, onCompleted } = setupDialog()
  await show(repository)
  await act(async () => button('Commit')!.click())
  client.connectionCount++
  await show(repository)
  await act(async () => release())
  expect(host.querySelector('textarea')?.value).toBe('')
  expect(onCompleted).not.toHaveBeenCalled()
  expect(client.request.mock.calls.map(([request]) => request.operation.type)).toEqual([
    'inspectCommit', 'generateCommitMessage', 'inspectCommit',
  ])
})

test('a daemon revision conflict blocks retry on a newly staged index', async () => {
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockResolvedValueOnce(generated)
    .mockRejectedValueOnce(new Error('Git target changed since inspection'))
    .mockResolvedValueOnce(inspected({ ...staged, revision: 'other' }))
  const { show, host, button } = setupDialog()
  await show(repository)
  await act(async () => button('Commit')!.click())
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Reopen')
  expect(button('Commit')?.disabled).toBe(true)
  await act(async () => {
    host.querySelector('textarea')!.dispatchEvent(new KeyboardEvent('keydown', {
      key: 'Enter', ctrlKey: true, bubbles: true,
    }))
  })
  expect(client.request).toHaveBeenCalledTimes(4)
  expect(client.request.mock.calls[2]![0].operation.expected_revision).toBe('first')
})

test('an older daemon gets a second preview after generation before a staged-only write', async () => {
  const legacy = { ...staged, revision: undefined }
  client.request
    .mockResolvedValueOnce(inspected(legacy))
    .mockResolvedValueOnce(generated)
    .mockResolvedValueOnce(inspected({ ...legacy, branch: 'other' }))
  const { show, host, button } = setupDialog()
  await show(repository)
  await act(async () => button('Commit')!.click())
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Reopen')
  expect(button('Commit')?.disabled).toBe(true)
  expect(client.request.mock.calls.map(([request]) => request.operation.type)).toEqual([
    'inspectCommit', 'generateCommitMessage', 'inspectCommit',
  ])
})

test('include-unstaged rechecks working-tree totals and requires renewed confirmation', async () => {
  const changed = { ...staged, additions: 14, has_unstaged: true }
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockResolvedValueOnce(generated)
    .mockResolvedValueOnce(inspected(changed))
    .mockResolvedValueOnce(generated)
    .mockResolvedValueOnce(inspected(changed))
    .mockResolvedValueOnce({ type: 'workspace', result: { type: 'ack' } })
  const { show, host, button, onCompleted } = setupDialog()
  await show(null)
  await act(async () => button('Commit')!.click())
  expect(host.textContent).toContain('+14')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('changed')
  expect(host.querySelector('textarea')?.value).toBe('')
  expect(onCompleted).not.toHaveBeenCalled()
  await act(async () => button('Commit')!.click())
  expect(onCompleted).toHaveBeenCalledOnce()
  expect(client.request.mock.calls[5]![0].operation).toEqual({
    type: 'commit', cwd, message: 'generated', include_unstaged: true, push: false, expected_revision: 'first',
  })
})

test('an ordinary subdirectory dialog waits for the checkout root and reloads after a competing write', async () => {
  client.request
    .mockResolvedValueOnce(inspected(staged))
    .mockResolvedValueOnce(inspected({ ...staged, has_staged: false, revision: 'after' }))
  const { show, button } = setupDialog()
  await show(null)
  expect(button('Commit')?.disabled).toBe(false)
  let release!: () => void
  let operation!: Promise<void>
  await act(async () => {
    operation = runGitOperation(client as unknown as LauncherClient, '/', () =>
      new Promise<void>((resolve) => { release = resolve }))
  })
  expect(button('Commit')?.disabled).toBe(true)
  await act(async () => {
    release()
    await operation
  })
  expect(button('Commit')?.disabled).toBe(true)
  expect(client.request).toHaveBeenCalledTimes(2)
})
