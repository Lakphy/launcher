import type { LauncherClient } from './client'

export function isHostPreview(raw: string): boolean {
  try {
    const url = new URL(raw)
    const host = url.hostname.toLowerCase().replace(/\.+$/, '')
    return (url.protocol === 'http:' || url.protocol === 'https:') &&
      (host === 'localhost' || host.endsWith('.localhost') || /^127(?:\.\d{1,3}){3}$/.test(host) ||
       host === '[::1]' || host === '0.0.0.0' || host === '[::]' || /^\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\]$/.test(host) || host === '[::ffff:0:0]')
  } catch { return false }
}

// Old daemons may still present a URL elicitation targeting the device.
// Leave the cancel action available, but never link to or confirm that URL.
export function isMcpApprovalUrl(raw: string): boolean {
  if (!raw.startsWith('https://') || /[\\\s\p{Cc}\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/u.test(raw)) return false
  const authority = raw.slice('https://'.length).split(/[/?#]/u, 1)[0]
  if (!authority || authority.includes('@')) return false
  try {
    const url = new URL(raw)
    return url.protocol === 'https:' && !!url.hostname && !url.username && !url.password && !isHostPreview(url.href)
  } catch { return false }
}

export async function openHostPreview(client: LauncherClient, url: string) {
  if (!isHostPreview(url)) throw new Error('Choose a development server on the daemon host.')
  if (!client.daemonInfo?.capabilities.includes('servicePreview')) {
    throw new Error('This host has no isolated preview site configured.')
  }
  const generation = client.generation
  const reply = await client.request({ type: 'workspace', operation: { type: 'openPreview', url } })
  if (generation !== client.generation || !client.connected) throw new Error('Preview connection changed.')
  if (reply.type !== 'workspace' || reply.result.type !== 'servicePreview') {
    throw new Error('Unexpected preview response.')
  }
  const target = new URL(reply.result.url)
  if (target.protocol !== 'https:' || target.username || target.password || isHostPreview(target.href)) {
    throw new Error('Invalid preview origin.')
  }
  const { preview_id, expires_in } = reply.result
  let closed = false
  return {
    href: target.href,
    expiresIn: expires_in,
    async close() {
      if (closed || !client.connected || generation !== client.generation) return
      closed = true
      try {
        const ack = await client.request({ type: 'workspace', operation: { type: 'closePreview', preview_id } })
        if (ack.type !== 'workspace' || ack.result.type !== 'ack') throw new Error('Preview closure unconfirmed.')
      } catch (e) {
        closed = false
        throw e
      }
    },
  }
}
