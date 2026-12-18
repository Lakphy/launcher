import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { GhosttyCore } from '@wterm/ghostty'
import { expect, test, vi } from 'vitest'
import { WebTerminal } from './web-terminal'

async function createTerminal() {
  const wasm = join(import.meta.dirname, 'ghostty-vt.wasm')
  const core = await GhosttyCore.load({
    wasmPath: 'data:application/wasm;base64,' + readFileSync(wasm).toString('base64'),
  })
  const terminal = new WebTerminal(
    document.createElement('div'), core, { terminalId: 'tab', runtimeId: 'shell', cwd: '/' },
    () => {}, () => {},
  )
  return { core, terminal }
}

test('hiding a tab preserves the Ghostty alternate screen and PTY grid', async () => {
  const { core, terminal } = await createTerminal()
  try {
    await terminal.init()
    terminal.write('\x1b[?1049h\x1b[Hstatus\r\nnext')
    terminal.resize(1, 1)
    expect([terminal.cols, terminal.rows]).toEqual([80, 24])
    terminal.resize(90, 30)
    expect(core.usingAltScreen()).toBe(true)
    expect(core.getCell(0, 3).char).toBe('t'.codePointAt(0))
    expect(core.getCell(1, 1).char).toBe('e'.codePointAt(0))
  } finally {
    terminal.destroy()
  }
})

test('split UTF-8 output, scrollback and non-ASCII input survive a screen switch', async () => {
  const { core, terminal } = await createTerminal()
  try {
    await terminal.init()
    terminal.write('line\r\n'.repeat(30))
    const history = core.getScrollbackCount()
    expect(history).toBeGreaterThan(0)
    const bytes = new TextEncoder().encode('中')
    terminal.write(bytes.subarray(0, 1))
    terminal.write(bytes.subarray(1))
    terminal.write('\x1b[?1049halternate\x1b[?1049l')
    expect(core.usingAltScreen()).toBe(false)
    expect(core.getScrollbackCount()).toBe(history)
    expect(core.getCell(terminal.rows - 1, 0).char).toBe('中'.codePointAt(0))

    const write = vi.spyOn(terminal.session, 'write')
    terminal.onData?.('中文\r')
    expect(write).toHaveBeenCalledWith(Buffer.from('中文\r').toString('base64'))
  } finally {
    terminal.destroy()
  }
})
