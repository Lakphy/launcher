import { act, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { SessionInfo } from './session-info'

vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  props: () => ({}),
}))
vi.mock('./primitives/popover', () => ({
  FloatingPopover: ({ trigger, children }: { trigger: ReactNode; children: ReactNode }) => (
    <>{trigger}<section>{children}</section></>
  ),
}))

test('session info exposes only available IDs and copies each full value independently', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const write = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue(undefined)
  const host = document.createElement('div')
  const root = createRoot(host)
  onTestFinished(() => {
    act(() => root.unmount())
    write.mockRestore()
    vi.unstubAllGlobals()
  })
  const id = '4f4b82af-cc35-44a0-a11b-346c12d2f022'
  const native = 'thread-69b22e8a-ceff-44a9-ab43-7cc50bc152b0'
  const show = (threadId: string | null) => act(async () => root.render(
    <SessionInfo session={{ id, provider_cursor: threadId ? { provider: 'codex', threadId } : null }} />,
  ))
  await show(null)
  expect(host.querySelector('button')?.getAttribute('aria-label')).toBe('Session info')
  expect(host.textContent).toBe('Task ID' + id)
  await show(' ')
  expect(host.querySelectorAll('section button')).toHaveLength(1)
  await show(native)
  expect(host.textContent).toBe('Task ID' + id + 'Agent CLI thread ID' + native)
  const buttons = Array.from(host.querySelectorAll('section button')) as HTMLButtonElement[]
  expect(buttons.map((b) => b.getAttribute('aria-label'))).toEqual(['Copy Task ID', 'Copy Agent CLI thread ID'])
  await act(async () => buttons[0]!.click())
  expect(buttons.map((b) => b.getAttribute('aria-label'))).toEqual(['Copied', 'Copy Agent CLI thread ID'])
  await act(async () => buttons[1]!.click())
  expect(write.mock.calls).toEqual([[id], [native]])
})
