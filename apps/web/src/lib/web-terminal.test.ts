import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { GhosttyCore } from '@wterm/ghostty'
import { expect, test } from 'vitest'
import { WebTerminal } from './web-terminal'

test('hiding a tab preserves the Ghostty alternate screen and PTY grid', async () => {
  const wasm = createRequire(import.meta.url).resolve('@wterm/ghostty/ghostty-vt.wasm')
  const core = await GhosttyCore.load({
    wasmPath: 'data:application/wasm;base64,' + readFileSync(wasm).toString('base64'),
  })
  const terminal = new WebTerminal(
    document.createElement('div'), core, { terminalId: 'tab', runtimeId: 'shell', cwd: '/' },
    () => {}, () => {},
  )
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
