import { expect, test } from 'bun:test'
import type { LauncherClient } from './client'
import type { WorkspaceOperation, WorkspaceResult } from './generated'
import {
  browseHostDirectory, fileOffset, hostFileOwner, hostParent, hostReadScope, parseHostLink, publicImageUrl, readHostText,
  resolveHostFile, saveHostTextAs, writeHostText,
} from './host-files'

function fixture(fn: (operation: WorkspaceOperation) => WorkspaceResult) {
  const host = {
    generation: 1, connected: true, daemonInfo: { capabilities: ['hostWorkspace', 'versionedFiles'] },
    request: async ({ operation }: { operation: WorkspaceOperation }) => ({ type: 'workspace', result: fn(operation) }),
  }
  return { host, client: host as unknown as LauncherClient }
}

test('equal connection counters on different hosts cannot share a file cache or authorize a save', () => {
  const a = fixture(() => { throw Error() })
  const b = fixture(() => { throw Error() })
  expect(hostReadScope(a.client)).not.toEqual(hostReadScope(b.client))
  Object.assign(a.host.daemonInfo, { instanceId: 'first' })
  Object.assign(b.host.daemonInfo, { instanceId: 'first' })
  expect(hostFileOwner(a.client)).toBe(hostFileOwner(b.client))
  a.host.generation++
  expect(hostReadScope(a.client)).not.toEqual(hostReadScope(b.client))
  Object.assign(b.host.daemonInfo, { instanceId: 'second' })
  expect(hostFileOwner(a.client)).not.toBe(hostFileOwner(b.client))
})

test('link parsing keeps host path syntax and one-based positions on any client', () => {
  expect(parseHostLink('file:///C:/work/Hello%20world.rs#L8C3')).toEqual({
    kind: 'file', path: 'C:/work/Hello world.rs', location: { line: 8, column: 3 },
  })
  expect(parseHostLink('file:///C%3A/work/%23L2.cs#L2C2')).toEqual({
    kind: 'file', path: 'C:/work/#L2.cs', location: { line: 2, column: 2 },
  })
  expect(parseHostLink('file://server/share/a')).toEqual({ kind: 'file', path: '\\\\server\\share\\a' })
  expect(parseHostLink('../a:9:3', 'docs')).toEqual({
    kind: 'file', base: 'docs', path: '../a', location: { line: 9, column: 3 },
  })
  expect(parseHostLink('localhost:3000')).toEqual({ kind: 'external', url: 'http://localhost:3000' })
  for (const url of ['mailto:hello@example.org', 'https://example.org']) {
    expect(parseHostLink(url)).toEqual({ kind: 'external', url })
  }
  for (const raw of ['file:invalid', 'vscode://foo', 'javascript:hello', 'src/%00file', '//example.com']) {
    expect(parseHostLink(raw)).toEqual({ kind: 'blocked' })
  }
  const text = 'a\n🍋花\r\n'
  expect(fileOffset(text, { line: 2, column: 2 })).toBe(4)
  expect(fileOffset(text, { line: 2, column: 200 })).toBe(5)
  expect(fileOffset(text, { line: 3000, column: 10 })).toBe(text.length)
})

test('relative Markdown paths follow the host, including literal Unix backslashes', () => {
  expect(hostParent('/unix', 'docs/file\\part.md')).toBe('docs')
  expect(hostParent('C:/work', 'docs/sub\\page.md')).toBe('docs/sub')
  expect(hostParent('\\\\server\\share', 'docs\\page.md')).toBe('docs')
})

test('workspace images use the host root and source folder without a local fallback', async () => {
  for (const url of ['file:///work/img.png', 'src/x.png', 'http://127.1/a', 'http://[::1]/a', 'http://app.localhost:90/a']) {
    expect(publicImageUrl(url)).toBeNull()
  }
  expect(publicImageUrl('https://example.org/a')).toBe('https://example.org/a')
  const { client } = fixture((op) => {
    expect(op).toEqual({ type: 'resolveResource', image: true, root: '/project', base: 'docs', path: '../a.png' })
    return { type: 'resource', path: '/project/a.png', relative_path: 'a.png', is_dir: false, image_data_url: null }
  })
  await expect(resolveHostFile(client, '/project', { kind: 'file', base: 'docs', path: '../a.png' }, true))
    .rejects.toThrow('No image preview')
})

test('folder pages keep filter, hidden mode and opaque cursor on the host', async () => {
  const { client, host } = fixture((op) => {
    expect(op).toEqual({ type: 'browseDirectoryPage', path: '/work', query: 'foo', hidden: true,
      directories_only: false, cursor: 'opaque', limit: 200 })
    return { type: 'directoryPage', path: '/work', parent: '/', filesystem_root: '/', home: '/home',
      entries: [], next_cursor: 'next' }
  })
  const read = () => browseHostDirectory(client, '/work', 'foo', true, false, 'opaque')
  expect((await read()).next_cursor).toBe('next')
  const pending = read()
  host.generation++
  await expect(pending).rejects.toThrow('connection changed')
  host.daemonInfo.capabilities = []
  await expect(read()).rejects.toThrow('Update the daemon')
})

test('mobile reads and saves the entire file, including the old preview cutoff and CRLF', async () => {
  const content = 'a'.repeat(250_001) + '\r\nlast line 🍋'
  const { client } = fixture((op) => {
    if (op.type === 'readTextFile') return { type: 'textFile', content, version: 'old' }
    if (op.type !== 'writeTextFile') throw new Error('wrong operation')
    expect(op.expected_version).toBe('old')
    expect(op.content).toBe(content + '!')
    return { type: 'textFileWritten', version: 'new' }
  })
  const file = await readHostText(client, '/project', 'file.txt')
  expect(await writeHostText(client, '/project', 'file.txt', file.content + '!', file.version!)).toBe('new')
  await expect(writeHostText(client, '/project', 'file.txt', file.content, '')).rejects.toThrow('verify')
})

test('Save As creates first and replaces only the confirmed version', async () => {
  const versions: Array<string | null> = []
  const { client, host } = fixture((op) => {
    if (op.type !== 'saveAs') throw new Error('wrong operation')
    versions.push(op.expected_version)
    return op.expected_version === null ? { type: 'fileExists', version: 'original' }
      : { type: 'textFileWritten', version: 'saved' }
  })
  const save = (confirm: () => boolean) => saveHostTextAs(client, '/work', 'copy.txt', 'draft', confirm)
  expect(await save(() => false)).toBeNull()
  expect(versions).toEqual([null])
  expect(await save(() => true)).toBe('saved')
  expect(versions).toEqual([null, null, 'original'])
  await expect(save(() => { host.generation++; return true })).rejects.toThrow('verify the destination')
  expect(versions).toEqual([null, null, 'original', null])
})

test('a second destination change never triggers an unverified retry', async () => {
  let calls = 0
  const { client } = fixture(() => ({ type: 'fileExists', version: String(++calls) }))
  await expect(saveHostTextAs(client, '/work', 'copy.txt', 'draft', () => true)).rejects.toThrow('changed')
  expect(calls).toBe(2)
})
