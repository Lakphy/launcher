import type { LauncherClient, TransferOperation, TransferResult } from '@launcher/client'
import { afterEach, expect, test, vi } from 'vitest'
import { downloadHostPath } from './device-transfer'

vi.mock('@ui-sdk/react/toast', () => ({ toast: { loading: vi.fn(), dismiss: vi.fn() } }))
afterEach(() => { vi.unstubAllGlobals() })

function host(log: string[]) {
  return {
    async request({ operation }: { operation: TransferOperation }) {
      log.push(operation.type)
      const result: TransferResult = operation.type === 'beginDownload'
        ? { type: 'ready', id: '1', name: 'project', entries: [
          { components: [], isDir: true, size: 0 },
          { components: ['file'], isDir: false, size: 1 },
        ] }
        : operation.type === 'readChunk' ? { type: 'chunk', offset: 0, data: 'AQ==' } : { type: 'done' }
      return { type: 'transfer', result }
    },
  } as unknown as LauncherClient
}

test('a cancelled folder picker never opens a remote transfer', async () => {
  vi.stubGlobal('showDirectoryPicker', async () => { throw new DOMException('cancelled', 'AbortError') })
  const calls: string[] = []
  await downloadHostPath(host(calls), '/project', true)
  expect(calls).toEqual([])
})

test('ask for a device destination on click and roll back a partial export in reverse order', async () => {
  const calls: string[] = []
  let created = false
  const missing = () => { throw new DOMException('missing', 'NotFoundError') }
  const file = {
    kind: 'file', isSameEntry: async () => true,
    createWritable: async () => ({
      write: async () => { throw new Error('full') }, abort: async () => calls.push('abort'),
    }),
  }
  const folder = {
    kind: 'directory', isSameEntry: async () => true,
    getDirectoryHandle: missing,
    getFileHandle: async () => file,
    removeEntry: async (part: string) => calls.push('remove ' + part),
  }
  vi.stubGlobal('showDirectoryPicker', async () => {
    calls.push('picker')
    return {
      getDirectoryHandle: async (_part: string, options?: { create: boolean }) => {
        if (options?.create) created = true
        if (!created) missing()
        return folder
      },
      removeEntry: async (part: string) => calls.push('remove ' + part),
    }
  })
  await expect(downloadHostPath(host(calls), '/project', true)).rejects.toThrow('full')
  expect(calls).toEqual(['picker', 'beginDownload', 'readChunk', 'finish', 'abort', 'remove file', 'remove project'])
})
