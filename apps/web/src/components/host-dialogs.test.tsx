import type { ServiceController } from '@launcher/client'
import { act, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { useHostDialogs } from './host-dialogs'
import { ServicePanel } from './settings-view'
import { TerminalSurface } from './terminal-surface'

vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  keyframes: () => '',
  props: () => ({}),
}))
// Keep the actual form controls, replace only the SDK portal.
vi.mock('./primitives/dialog', () => ({
  ModalDialog: ({ children, onOpenChange }: { children: ReactNode, onOpenChange: (open: boolean) => void }) => (
    <section role="dialog">
      <button data-backdrop onClick={() => onOpenChange(false)} />
      {children}
    </section>
  ),
  ModalTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  ModalDescription: ({ children }: { children: ReactNode }) => <p>{children}</p>,
}))
vi.mock('./provider-settings-page', () => ({ ProviderSettingsPage: () => null }))
vi.mock('./quota-settings', () => ({ QuotaSettings: () => null }))
vi.mock('./usage-settings', () => ({ UsageSettings: () => null }))
const fixture = vi.hoisted(() => ({
  client: { connected: true, generation: 1 },
  terminate: vi.fn(async () => {}),
}))
vi.mock('@/lib/daemon-context', () => ({ useDaemon: () => ({ client: fixture.client }), bundledWebUI: true }))
vi.mock('@wterm/ghostty', () => ({ GhosttyCore: { load: async () => ({}) } }))
vi.mock('@/lib/web-terminal', () => ({
  WebTerminal: class {
    constructor(_host: unknown, _core: unknown, _target: unknown, _title: unknown, status: (value: object) => void) {
      status({ phase: 'ready', resumable: true, writable: true })
    }
    session = { start: () => {}, terminate: fixture.terminate }
    init = async () => {}
    getSelectionText = () => ''
    focus() {}
    destroy() {}
  },
}))

function setup() {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  vi.stubGlobal('confirm', () => { throw Error('Native confirmation unsupported') })
  vi.stubGlobal('prompt', () => { throw Error('Native prompt unsupported') })
  const host = document.createElement('div')
  document.body.appendChild(host)
  const root = createRoot(host)
  onTestFinished(() => {
    act(() => root.unmount())
    host.remove()
    vi.unstubAllGlobals()
  })
  return {
    host,
    render: (element: ReactNode) => act(async () => root.render(element)),
    click: (label: string) => act(async () => {
      const button = [...host.querySelectorAll('button')].find(node => node.textContent === label)
      expect(button, label).toBeDefined()
      button!.click()
    }),
    enter: (value: string) => act(async () => {
      const field = host.querySelector<HTMLInputElement>('form input')!
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(field, value)
      field.dispatchEvent(new Event('input', { bubbles: true }))
    }),
  }
}

test('path requests retain spaces and Unicode, disable blank submissions and cancel on Escape', async () => {
  const { host, click, render, enter } = setup()
  const done = vi.fn()
  function Path() {
    const { dialogs, askPath } = useHostDialogs()
    return <>{dialogs}<button onClick={() => void askPath('Save as', 'abc').then(done)}>start</button></>
  }
  await render(<Path />)
  await click('start')
  expect(host.querySelector('input')?.value).toBe('abc')
  await enter('   ')
  expect(host.querySelector<HTMLButtonElement>('button[type=submit]')?.disabled).toBe(true)
  await enter('项目/目标 🐱.md')
  await click('Confirm')
  expect(done).toHaveBeenLastCalledWith('项目/目标 🐱.md')
  await click('start')
  await act(async () => {
    host.querySelector('input')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))
  })
  expect(done).toHaveBeenLastCalledWith(null)
  expect(host.querySelector('form')).toBeNull()
})

test('overlapping requests, owner changes, outside clicks and unmount cannot confirm an operation', async () => {
  const { host, click, render } = setup()
  const done = vi.fn()
  function Confirm({ owner }: { owner: string }) {
    const { dialogs, askConfirm } = useHostDialogs(owner)
    return <>{dialogs}<button onClick={() => void askConfirm(owner).then(done)}>start</button></>
  }
  await render(<Confirm owner="one" />)
  await click('start')
  await click('start')
  expect(done).toHaveBeenCalledExactlyOnceWith(false)
  await render(<Confirm owner="two" />)
  expect(host.querySelector('form')).toBeNull()
  await click('start')
  await act(async () => { host.querySelector<HTMLButtonElement>('[data-backdrop]')!.click() })
  await click('start')
  await render(null)
  expect(done.mock.calls).toEqual([[false], [false], [false], [false]])
})

test('service confirmation applies only the exact plan displayed', async () => {
  const { host, click, render } = setup()
  const plan = { latestEligible: '2', targetDigest: 'digest', planId: 'plan', canApplyNow: true }
  const state = { status: { instanceId: 'host-A', runningVersion: '1' }, update: plan, busy: false, paused: false }
  const service = { address: 'localhost', subscribe: () => () => {}, snapshot: () => state, refresh: vi.fn(), apply: vi.fn() }
  await render(<ServicePanel service={service as unknown as ServiceController} />)
  await click('Update service now')
  expect(host.querySelector('form')?.textContent).toContain('host-A')
  expect(host.querySelector('form')?.textContent).toContain('digest')
  state.update = { ...plan, planId: 'replacement' }
  await click('Confirm')
  expect(service.apply).not.toHaveBeenCalled()
  await click('Update service now')
  await click('Confirm')
  expect(service.apply).toHaveBeenCalledExactlyOnceWith('now', state.update)
})

test('host path and shell termination require the original terminal connection', async () => {
  const { click, enter, render } = setup()
  const open = vi.fn()
  const target = { terminalId: 'id', runtimeId: 'rid', cwd: '/host' }
  await render(<TerminalSurface target={target} onHostLink={open} />)
  await click('Open path or link')
  await enter('src/page.ts:42')
  await click('Confirm')
  expect(open).toHaveBeenCalledExactlyOnceWith({
    kind: 'file', path: 'src/page.ts', base: '/host', location: { line: 42, column: 1 },
  })
  await click('End shell')
  await click('Cancel')
  await click('End shell')
  fixture.client.generation++
  await click('Confirm')
  expect(fixture.terminate).not.toHaveBeenCalled()
  await click('End shell')
  await click('Confirm')
  expect(fixture.terminate).toHaveBeenCalledTimes(1)
})
