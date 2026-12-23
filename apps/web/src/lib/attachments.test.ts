import { describe, expect, test } from 'vitest'
import type { LauncherClient } from '@launcher/client'
import { clipboardUploads, importDaemonPathAttachment } from './attachments'

describe('importDaemonPathAttachment', () => {
  test('asks the daemon to import an absolute path without sending file bytes', async () => {
    let command: unknown
    const client = {
      request: async (next: unknown) => {
        command = next
        return {
          type: 'attachmentStored',
          attachment: {
            reference: 'launcher-attachment:one',
            path: '/home/me/.launcher/attachments/one/logo.png',
            name: 'logo.png',
            isDir: false,
          },
        }
      },
    } as unknown as LauncherClient

    const attachment = await importDaemonPathAttachment(client, '/Users/me/Pictures/logo.png')

    expect(command).toEqual({
      type: 'importPathAttachment',
      path: '/Users/me/Pictures/logo.png',
    })
    expect(attachment).toEqual({
      path: '/home/me/.launcher/attachments/one/logo.png',
      mention: '/Users/me/Pictures/logo.png',
      name: 'logo.png',
      is_dir: false,
      is_image: true,
      blob_reference: 'launcher-attachment:one',
    })
  })
})


test('a pasted directory with an empty file placeholder includes all entry pages and empty children', async () => {
  const folder = (name: string, entries: unknown[]) => ({
    name, isDirectory: true, isFile: false,
    createReader() {
      let index = 0
      return { readEntries: (done: (page: unknown[]) => void) => done(entries.slice(index, ++index)) }
    },
  })
  const data = { items: [{
    kind: 'file', getAsFile: () => new File([], 'project'),
    getAsFileSystemHandle: async () => null,
    webkitGetAsEntry: () => folder('project', [folder('one', []), folder('two', [])]),
  }] } as unknown as DataTransfer
  const requests: unknown[] = []
  const host = {
    daemonInfo: { capabilities: ['pathTransfers'] },
    request: async (cmd: unknown) => {
      requests.push(cmd)
      return { type: 'transfer', result: requests.length === 1
        ? { type: 'ready', id: '1', name: 'project', entries: [] }
        : { type: 'resolved', path: '/project', name: 'project', isDir: true, reference: 'ref' } }
    },
  } as unknown as LauncherClient
  const item = await clipboardUploads(host, data)[0]!({})
  expect(item.is_dir).toBe(true)
  expect(requests[0]).toMatchObject({ operation: { type: 'beginUpload', entries: [
    { isDir: true, components: [] }, { isDir: true, components: ['one'] }, { isDir: true, components: ['two'] },
  ] } })
})
