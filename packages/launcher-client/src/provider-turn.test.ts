import { expect, test } from 'bun:test'
import { SessionUpdates } from './provider-turn'
import { PROVIDER_CAPABILITIES } from './generated'

test('permission changes cannot be overtaken by a later update or prompt', async () => {
  const changes = new SessionUpdates()
  const actions: string[] = []
  let release!: () => void
  const wait = new Promise<void>((resolve) => { release = resolve })
  const a = changes.run('x', async () => { await wait; actions.push('ask') })
  const b = changes.run('x', async () => { actions.push('edit') })
  const prompt = changes.ready('x').then(() => actions.push('prompt'))
  await changes.run('other', async () => actions.push('parallel'))
  expect(actions).toEqual(['parallel'])
  expect(changes.busy).toBe(true)
  release()
  await Promise.all([a, b, prompt])
  expect(actions).toEqual(['parallel', 'ask', 'edit', 'prompt'])
  expect(changes.busy).toBe(false)
})

test('the client contract covers all drivers and never offers unenforceable modes', () => {
  expect(Object.keys(PROVIDER_CAPABILITIES)).toHaveLength(12)
  for (const [provider, capabilities] of Object.entries(PROVIDER_CAPABILITIES)) {
    expect(capabilities.accessModes).toEqual(['amp', 'ohMyPi', 'pi'].includes(provider)
      ? ['fullAccess'] : ['ask', 'autoAcceptEdits', 'auto', 'fullAccess'])
  }
})
