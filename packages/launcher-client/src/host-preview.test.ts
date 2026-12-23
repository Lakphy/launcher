import { expect, test } from 'bun:test'
import type { LauncherClient } from './client'
import { isHostPreview, isMcpApprovalUrl, openHostPreview } from './host-preview'

test('MCP approval never opens or confirms a device-local or ambiguous URL from a legacy host', () => {
  for (const authority of ['localhost', 'a.LocalHost.', '127.1', '0.0.0.0', '2130706433', '[::1]', '[::]',
    '[::ffff:127.0.0.1]', '@public.example', 'user@public.example', '/public.example']) {
    expect(isMcpApprovalUrl('https://' + authority + ':8443/login')).toBe(false)
  }
  expect(isMcpApprovalUrl('https://example.org/login?key=foo%2Bbar')).toBe(true)
  expect(isMcpApprovalUrl('http://example.org/login')).toBe(false)
})

function fixture() {
  const operations: unknown[] = []
  const host = {
    generation: 3, connected: true, daemonInfo: { capabilities: ['servicePreview'] },
    async request({ operation }: { operation: { type: string } }) {
      operations.push(operation)
      return { type: 'workspace', result: operation.type === 'openPreview'
        ? { type: 'servicePreview', url: 'https://isolated.example/ticket', expires_in: 600, preview_id: 'abc' }
        : { type: 'ack' } }
    },
  }
  return { client: host as unknown as LauncherClient, host, operations }
}

test('the preview lifecycle remains bound to the connection that opened it', async () => {
  const { client, host, operations } = fixture()
  const preview = await openHostPreview(client, 'http://localhost:7103')
  expect(preview.expiresIn).toBe(600)
  await preview.close()
  await preview.close()
  expect(operations[1]).toEqual({ type: 'closePreview', preview_id: 'abc' })
  const second = await openHostPreview(client, 'http://127.0.0.1:7103')
  host.generation++
  await second.close()
  expect(operations).toHaveLength(3)
})

test('unavailable previews do not navigate the device to its own loopback', async () => {
  const { client, host, operations } = fixture()
  host.daemonInfo.capabilities = []
  expect(isHostPreview('http://[::1]:7103')).toBe(true)
  expect(isHostPreview('https://public.example')).toBe(false)
  expect(isHostPreview('https://127.example.org')).toBe(false)
  expect(isHostPreview('http://127.1:9000')).toBe(true)
  expect(isHostPreview('http://localhost.:9000')).toBe(true)
  expect(isHostPreview('http://[::ffff:127.0.0.1]:9000')).toBe(true)
  expect(isHostPreview('http://[::ffff:7f:1]:9000')).toBe(false)
  await expect(openHostPreview(client, 'http://localhost:7103')).rejects.toThrow('isolated')
  expect(operations).toHaveLength(0)
})
