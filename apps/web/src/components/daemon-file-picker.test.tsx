import { editPaths, pendingPath } from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { act, type ComponentProps, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { createSession, displayTitle } from '@/lib/daemon-api'
import { translate } from '@/lib/i18n'
import { DaemonFilePicker } from './daemon-file-picker'
import { PathEditor } from './path-editor'

const client = vi.hoisted(() => ({
  request: vi.fn(), connected: true, generation: 1, daemonInfo: { capabilities: ['hostWorkspace'] },
}))
vi.mock('@/lib/daemon-context', () => ({
  useDaemon: () => ({ client, phase: client.connected ? 'connected' : 'disconnected', config: { address: 'host' } }),
}))
vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles, defineVars: (tokens: unknown) => tokens, props: () => ({}),
}))
vi.mock('./launcher-icon', () => ({ FileTypeIcon: () => null, LauncherIcon: () => null }))
vi.mock('react-virtuoso', () => ({
  Virtuoso: ({ data, itemContent }: { data: unknown[], itemContent: (i: number, entry: unknown) => ReactNode }) =>
    data.map((item, index) => <div key={index}>{itemContent(index, item)}</div>),
}))
vi.mock('./primitives', () => ({
  // The dialog retains its children while the exit animation is playing.
  ModalDialog: ({ children }: { children: ReactNode }) => <>{children}</>,
  ModalTitle: () => null,
  IconButton: () => null,
  TextField: () => null,
  Button: ({ children, disabled, onClick }: ComponentProps<'button'>) =>
    <button disabled={disabled} onClick={onClick}>{children}</button>,
}))

const setLanguage = (language: string | null) => act(() => {
  window.dispatchEvent(new StorageEvent('storage', { key: 'launcher.language', newValue: language }))
})

function setup() {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  notifyManager.setScheduler(queueMicrotask)
  const host = document.createElement('div')
  document.body.append(host)
  const root = createRoot(host)
  const cache = new QueryClient()
  setLanguage('en')
  const render = (children: ReactNode) => act(async () => {
    root.render(<QueryClientProvider client={cache}>{children}</QueryClientProvider>)
  })
  onTestFinished(() => {
    act(() => root.unmount())
    host.remove()
    cache.clear()
    notifyManager.setScheduler(defaultScheduler)
    client.connected = true
    client.generation = 1
    client.request.mockReset()
    setLanguage(null)
    vi.unstubAllGlobals()
  })
  return { host, render }
}

test('closing keeps the last host listing, while a real disconnect reports the connection issue', async () => {
  const { host, render } = setup()
  const paths: string[] = []
  client.request.mockImplementation(async ({ operation: { path } }) => {
    paths.push(path)
    return { type: 'workspace', result: {
      type: 'directoryPage', path, parent: null, next_cursor: null,
      entries: [{ name: 'subfolder', absolutePath: path + '/subfolder', isDir: true }],
    } }
  })
  const show = (open: boolean, path: string) => render(
    <DaemonFilePicker open={open} onOpenChange={vi.fn()} mode="directory" workspacePath={path} onSelect={vi.fn()} />,
  )
  await show(true, '/first')
  const find = (text: string) => Array.from(host.querySelectorAll('button')).find(button => button.textContent === text)
  expect(find('Go')?.disabled).toBe(false)
  expect(find('Open')?.disabled).toBe(false)
  await act(async () => find('subfolder')!.click())
  await show(false, '/first')
  expect(host.querySelector('[role="alert"]')).toBeNull()
  expect(host.textContent).toContain('/first/subfolder')
  expect(find('Open')?.disabled).toBe(true)
  client.generation++
  await show(true, '/other')
  expect(paths).toEqual(['/first', '/first/subfolder', '/other'])
  client.connected = false
  await show(true, '/other')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('The daemon is not connected')
})

test('changing language updates a pending upload without replacing its focused chip', async () => {
  const { host, render } = setup()
  const doc = editPaths({ text: '', attachments: [] }, { start: 0, end: 0 }, '', [pendingPath('id')])
  await render(<PathEditor doc={doc} progress={{ id: 75 }} selection={{ current: { start: 1, end: 1 } }}
    onChange={vi.fn()} onCursor={vi.fn()} onKeyDown={vi.fn()} onOpen={vi.fn()} onFiles={vi.fn()} />)
  const chip = host.querySelector<HTMLElement>('[data-upload]')!
  expect(chip.title).toBe('Cancel upload · 75%')
  chip.focus()
  setLanguage('zh-CN')
  expect(chip.title).toBe('取消上传 · 75%')
  expect(host.querySelector('[data-upload]')).toBe(chip)
  expect(document.activeElement).toBe(chip)
  expect(host.querySelector('[role="textbox"]')?.getAttribute('aria-label')).toBe('消息')
})

test.each([
  ['en', 'Go', 'New task', 'Opened 🧪', 'Confirm'],
  ['zh-CN', '前往', '新任务', '已打开项目「🧪」', '确认'],
  ['ja', '移動', '新規タスク', 'プロジェクト「🧪」を開きました', '確認'],
] as const)('localizes the picker, project toast and only the fallback task title in %s', (locale, go, title, toast, confirm) => {
  const session = createSession('project', 'codex', false)
  const fallback = translate(locale, 'session.new_task')
  expect(displayTitle(session, fallback)).toBe(title)
  expect(displayTitle({ ...session, auto_title: 'auto' }, fallback)).toBe('auto')
  expect(displayTitle({ ...session, title: 'manual' }, fallback)).toBe('manual')
  expect(translate(locale, 'file_picker.go')).toBe(go)
  expect(translate(locale, 'project.opened', { project: '🧪' })).toBe(toast)
  expect(translate(locale, 'common.confirm')).toBe(confirm)
})
