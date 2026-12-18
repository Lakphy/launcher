import { Editor } from '@pierre/diffs/edit'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { assert, expect, onTestFinished, test, vi } from 'vitest'
import { CodeFileSurface, preloadCodeSurfaces } from './code-surfaces'

vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  props: () => ({}),
}))

test('file editor reports the full text on edits, undo and redo', async () => {
  await preloadCodeSurfaces()
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const host = document.body.appendChild(document.createElement('div'))
  const root = createRoot(host)
  // Observe the editor created by EditProvider while keeping its real undo stack.
  const edit = vi.spyOn(Editor.prototype, 'edit')
  onTestFinished(() => {
    act(() => root.unmount())
    edit.mockRestore()
    host.remove()
    vi.unstubAllGlobals()
  })

  const onChange = vi.fn()
  await act(async () => {
    root.render(<CodeFileSurface path="notes.txt" contents="first" onChange={onChange} />)
  })
  await vi.waitFor(() => expect(edit).toHaveBeenCalled())
  const editor = edit.mock.contexts[0]
  assert.instanceOf(editor, Editor)
  expect(editor.type).toBe('file')

  const end = { line: 0, character: 5 }
  act(() => editor.applyEdits([{ range: { start: end, end }, newText: ' line' }]))
  act(() => editor.undo())
  act(() => editor.redo())
  expect(onChange.mock.calls).toEqual([['first line'], ['first'], ['first line']])
})
