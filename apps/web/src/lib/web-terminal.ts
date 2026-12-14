import { TerminalSession, type TerminalStatus, type TerminalTarget } from '@launcher/client'
import { WTerm } from '@wterm/dom'
import type { GhosttyCore } from '@wterm/ghostty'

function encodeUtf8Base64(text: string): string {
  const bytes = new TextEncoder().encode(text)
  let binary = ''
  for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i])
  return btoa(binary)
}

function decodeBase64Bytes(base64: string): Uint8Array {
  const binary = atob(base64)
  const out = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i)
  return out
}

export class WebTerminal extends WTerm {
  readonly session: TerminalSession

  constructor(
    element: HTMLElement,
    core: GhosttyCore,
    target: TerminalTarget,
    onTitle: (title: string) => void,
    changed: (status: TerminalStatus) => void,
  ) {
    super(element, { core, autoResize: true, onTitle })
    this.session = new TerminalSession(target, {
      output: (data) => this.write(decodeBase64Bytes(data)),
      // Cancel an incomplete escape sequence, reset modes, clear scrollback.
      reset: () => this.write('\x18\x1bc\x1b[3J'),
      changed,
    })
    this.onData = (data) => this.session.write(encodeUtf8Base64(data))
    this.onResize = (cols, rows) => this.session.resize(cols, rows)
  }

  override resize(cols: number, rows: number) {
    // wterm maps a hidden container to 1×1. Even a transient resize to
    // that grid destroys Ghostty's alternate screen before onResize fires.
    if (cols < 2) return
    super.resize(cols, rows)
  }
}
