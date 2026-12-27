import type { LauncherClient } from './client'
import type { Project, WorkspaceOperation } from './generated'
import { isHostPreview } from './host-preview'

// Client generations restart at one for a new socket owner. Never use an
// address or a generation alone to decide whether a buffer may be saved.
const owners = new WeakMap<LauncherClient, string>()
let anonymous = 0
export function hostFileOwner(client?: LauncherClient | null): string {
  if (!client) return 'disconnected'
  const info = client.daemonInfo
  const owner = info?.instanceId ? 'instance:' + info.instanceId
    : info?.storeId ? 'store:' + info.storeId
    : info?.epoch ? 'worker:' + info.epoch
    : owners.get(client) ?? 'connection:' + (++anonymous)
  owners.set(client, owner)
  return owner
}

/** Resource caches must also refetch after a same-host reconnect. */
export function hostReadScope(client?: LauncherClient | null) {
  return [hostFileOwner(client), client?.generation]
}

/** Backslashes in Unix filenames are ordinary characters. */
export function hostParent(root: string, relativePath: string) {
  const windows = /^[a-z]:[\\/]/i.test(root) || root.startsWith('\\\\') || root.startsWith('//')
  const cut = Math.max(0, relativePath.lastIndexOf('/'), windows ? relativePath.lastIndexOf('\\') : -1)
  return relativePath.slice(0, cut)
}

export interface FileLocation {
  line: number
  column: number
}

export type HostLink =
  | { kind: 'file'; path: string; location?: FileLocation; base?: string }
  | { kind: 'external'; url: string }
  | { kind: 'blocked' }

/** Decode Markdown syntax only. Leave separators, roots, links and ".." to
 * the daemon, including when the client runs a different operating system. */
export function parseHostLink(raw: string, base?: string): HostLink {
  let path = raw.trim()
  if (!path || path.startsWith('#') || path.startsWith('//')) return { kind: 'blocked' }
  if (/^https?:\/\//i.test(path) || /^mailto:/i.test(path)) return { kind: 'external', url: path }
  if (/^(?:[a-z0-9.-]+|\[[\d:a-f.]+\]):\d+(?:[/?#]|$)/i.test(path) && isHostPreview('http://' + path)) {
    return { kind: 'external', url: 'http://' + path }
  }
  const fileUrl = /^file:/i.test(path)
  if (fileUrl) {
    path = path.replace(/^file:(?:\/\/(?:localhost)?)?(?=\/)/i, '')
    // file://server/share is a Windows UNC name. Do not open it on the device.
    if (path.startsWith('//')) path = '\\\\' + path.slice(2).replaceAll('/', '\\')
    if (/^\/[A-Za-z]:\//.test(path)) path = path.slice(1)
    if (!path || /^file:/i.test(path)) return { kind: 'blocked' }
  }
  const suffix = path.match(/(?:#L(\d+)(?:C(\d+))?|:(\d+)(?::(\d+))?)$/i)
  const line = Number(suffix?.[1] ?? suffix?.[3])
  const column = Number(suffix?.[2] ?? suffix?.[4] ?? 1)
  const location = Number.isSafeInteger(line) && line > 0 && Number.isSafeInteger(column) && column > 0
    ? { line, column }
    : undefined
  if (location && suffix) path = path.slice(0, -suffix[0].length)
  if (/^[a-z][a-z0-9+.-]*:/i.test(path) && !/^[A-Za-z]:[\\/]/.test(path)) return { kind: 'blocked' }
  try { path = decodeURIComponent(path) } catch { /* A literal % in a filename. */ }
  if (fileUrl && /^\/[A-Za-z]:[\\/]/.test(path)) path = path.slice(1)
  if (!path || /[\u0000-\u001f\u007f]/.test(path)) return { kind: 'blocked' }
  return { kind: 'file', path, ...(location && { location }), ...(base && { base }) }
}

/** The daemon accepts only these raster formats and verifies the bytes itself. */
export function isHostImagePath(path?: string | null) {
  return Boolean(path && /\.(?:png|jpe?g|gif|webp)$/i.test(path))
}

/** Never send a loopback image to a device image loader. Previewing a host
 * HTTP service requires an explicit user action and a separate permission. */
export function publicImageUrl(raw: string): string | null {
  if (!/^https?:\/\//i.test(raw)) return null
  try {
    const url = new URL(raw)
    if (!url.hostname || isHostPreview(url.href)) return null
    return url.href
  } catch { return null }
}

/** Native text selection uses UTF-16 offsets. Link columns are one-based
 * Unicode code points. Stop at EOL and never split a surrogate pair. */
export function fileOffset(text: string, { line, column }: FileLocation): number {
  let start = 0
  for (let n = 1; n < line; n++) {
    const end = text.indexOf('\n', start)
    if (end < 0) return text.length
    start = end + 1
  }
  for (let n = 1; n < column && start < text.length; n++) {
    if (text[start] === '\r' || text[start] === '\n') break
    start += text.codePointAt(start)! > 0xffff ? 2 : 1
  }
  return start
}

async function request(client: LauncherClient, operation: WorkspaceOperation) {
  const owner = hostFileOwner(client)
  const generation = client.generation
  if (!client.connected) throw new Error('The host is disconnected.')
  const response = await client.request({ type: 'workspace', operation })
  if (generation !== client.generation || owner !== hostFileOwner(client) || !client.connected) {
    throw new Error('The host connection changed. Refresh before trying again.')
  }
  if (response.type !== 'workspace') throw new Error('Unexpected workspace response')
  return response.result
}

export function supportsHostFiles(client?: LauncherClient | null) {
  return client?.daemonInfo?.capabilities.includes('hostWorkspace') === true
}

/** A host path is opaque to devices, including its separators and whitespace. */
export async function persistProject(client: LauncherClient, candidate: Pick<Project, 'path'>) {
  if (!supportsHostFiles(client)) throw new Error('Update the daemon to register a project on this host.')
  const owner = hostFileOwner(client)
  const generation = client.generation
  const result = await request(client, { type: 'ensureProject', path: candidate.path })
  if (result.type !== 'project') throw new Error('Unexpected project registration response.')
  const taskState = await client.request({ type: 'loadTaskState' })
  if (generation !== client.generation || owner !== hostFileOwner(client) || !client.connected) {
    throw new Error('Host connection changed during project registration.')
  }
  if (taskState.type !== 'taskState') throw new Error('Unexpected project catalog response.')
  const project = taskState.projects.find(p => p.id === result.project.id)
  if (!project || project.path !== result.project.path) throw new Error('Project changed. Refresh the catalog.')
  return { project, taskState }
}

export async function browseHostDirectory(
  client: LauncherClient, path: string | null, query: string, hidden: boolean,
  directoriesOnly: boolean, cursor: string | null,
) {
  if (!supportsHostFiles(client)) throw new Error('Update the daemon to browse host files.')
  const result = await request(client, {
    type: 'browseDirectoryPage', path, query, hidden, directories_only: directoriesOnly,
    cursor, limit: 200,
  })
  if (result.type !== 'directoryPage') throw new Error('Unexpected host directory response')
  return result
}

export async function resolveHostFile(
  client: LauncherClient, root: string, target: Extract<HostLink, { kind: 'file' }>, image = false,
) {
  if (!supportsHostFiles(client)) throw new Error('Update the daemon to open host links.')
  const result = await request(client, {
    type: 'resolveResource', root, base: target.base ?? null, path: target.path, image,
  })
  if (result.type !== 'resource') throw new Error('Unexpected host resource response')
  if (image && !result.image_data_url) throw new Error('No image preview available')
  return result
}

export async function readHostText(client: LauncherClient, root: string, path: string) {
  const result = await request(client, { type: 'readTextFile', root, relative_path: path })
  if (result.type !== 'textFile') throw new Error('Unexpected host text response')
  return { content: result.content, version: result.version }
}

export async function writeHostText(
  client: LauncherClient, root: string, path: string, content: string, version: string,
) {
  if (!version || !client.daemonInfo?.capabilities.includes('versionedFiles')) {
    throw new Error('This daemon cannot verify file changes. Reopen the file after updating.')
  }
  const result = await request(client, {
    type: 'writeTextFile', root, relative_path: path, content, expected_version: version,
  })
  if (result.type !== 'textFileWritten' || !result.version) throw new Error('File save was not confirmed')
  return result.version
}

/** The first request can only create. A confirmation authorizes exactly the
 * version returned by the daemon, never whichever file happens to exist later. */
export async function saveHostTextAs(
  client: LauncherClient, root: string, path: string, content: string,
  confirm: () => Promise<boolean> | boolean,
) {
  if (!supportsHostFiles(client)) throw new Error('Update the daemon to save a copy.')
  if (!path.trim()) throw new Error('Enter a workspace file name.')
  const owner = hostFileOwner(client)
  const generation = client.generation
  const save = (version: string | null) => request(client, {
    type: 'saveAs', root, relative_path: path, content, expected_version: version,
  })
  let result = await save(null)
  if (result.type === 'fileExists') {
    if (!result.version) throw new Error('The destination has no version. Refresh and try again.')
    if (!await confirm()) return null
    if (!client.connected || generation !== client.generation || owner !== hostFileOwner(client)) throw new Error('Reconnect and verify the destination.')
    result = await save(result.version)
  }
  if (result.type !== 'textFileWritten' || !result.version) {
    throw new Error('The destination changed. Refresh and try again.')
  }
  return result.version
}
