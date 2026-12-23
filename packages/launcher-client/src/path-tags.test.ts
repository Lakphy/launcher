import { expect, test } from 'bun:test'
import { withoutPendingPaths, editPaths, editProjectedText, hasPendingPath, mapOffset, pendingPath, startsWithTaggedPath, inlineLegacyPaths, projectPaths, resolvePendingPath, type PathDocument } from './path-tags'
import type { MessageAttachment } from './generated'

function file(path: string): MessageAttachment {
  return { path, name: path.split('/').at(-1)!, mention: path, is_dir: false, is_image: false, blob_reference: 'launcher-attachment:sample' }
}

test('persisting an interrupted paste preserves typed markers and rebases completed UTF-16 tags', () => {
  const original = { text: '🙂\uFFFC', attachments: [] }
  const pending = editPaths(original, { start: 2, end: 2 }, '', [pendingPath('a'), pendingPath('b')])
  const partial = resolvePendingPath(pending, 'b', file('/B/你好.cpp'))
  const clean = withoutPendingPaths(partial)
  expect(clean.text).toBe('🙂 /B/你好.cpp\uFFFC')
  expect(projectPaths(clean).text).toBe('🙂 ⟦你好.cpp⟧\uFFFC')
  expect(withoutPendingPaths(clean)).toBe(clean)
  expect(hasPendingPath(partial.attachments)).toBe(true)
  expect(resolvePendingPath(partial, 'a', file('/A')).text).toBe('🙂/A /B/你好.cpp\uFFFC')
  expect(withoutPendingPaths({ text: '🙂\uFFFC', attachments: [pendingPath('invalid')] })).toEqual(original)
  expect(withoutPendingPaths(editPaths({ text: '', attachments: [] }, { start: 0, end: 0 }, '',
    [pendingPath('a'), pendingPath('b')]))).toEqual({ text: '', attachments: [] })
})

test('out-of-order uploads keep the selection and UTF-16 positions after emoji, IME input and newline', () => {
  const start: PathDocument = { text: '图🙂\n换掉结尾', attachments: [] }
  const pending = editPaths(start, { start: 4, end: 6 }, '', [pendingPath('a'), pendingPath('b')])
  const second = resolvePendingPath(pending, 'b', file('/B/你好.cpp'))
  expect(hasPendingPath(second.attachments)).toBe(true)
  const typed = editProjectedText(second, '中文' + projectPaths(second).text)
  const first = resolvePendingPath(typed, 'a', file('/A/🙂 a.png'))
  expect(first.text).toBe('中文图🙂\n/A/🙂 a.png /B/你好.cpp结尾')
  expect(projectPaths(first).text).toBe('中文图🙂\n⟦🙂 a.png⟧ ⟦你好.cpp⟧结尾')
  expect(hasPendingPath(first.attachments)).toBe(false)
  for (const item of first.attachments) {
    expect(first.text.slice(item.tag!.start, item.tag!.end)).toBe(item.path)
  }
  const view = projectPaths(first)
  expect(mapOffset(view, first, view.text.length)).toBe(first.text.length)
})

test('a removed or undone upload cannot reinsert itself, and plain paths remain text', () => {
  const doc = { text: '/me/script.sh @src/', attachments: [] }
  const pending = editPaths(doc, { start: 0, end: 0 }, '', [pendingPath('a')])
  const removed = editProjectedText(pending, '⟦…' + doc.text)
  expect(removed).toEqual(doc)
  expect(resolvePendingPath(removed, 'a', file('/daemon/new.png'))).toBe(removed)
  expect(resolvePendingPath(doc, 'a', file('/daemon/new.png'))).toBe(doc)
})

test('adjacent equal labels have distinct references and deleting one removes exactly that range', () => {
  const doc = editPaths({ text: '', attachments: [] }, { start: 0, end: 0 }, '', [file('/A/a'), file('/B/a')])
  const second = editPaths(doc, doc.attachments[0]!.tag!, '')
  expect(second.text).toBe('/B/a')
  expect(second.attachments[0]!.tag!.start).toBe(0)
})

test('deleting the first of two equal projected labels uses the recorded selection', () => {
  const doc = editPaths({ text: '', attachments: [] }, { start: 0, end: 0 }, '', [file('/A/a'), file('/B/a')])
  const remaining = editProjectedText(doc, '⟦a⟧', doc.attachments[0]!.tag!)
  expect(remaining.text).toBe('/B/a')
  expect(remaining.attachments[0]!.tag!.id).toBe(doc.attachments[1]!.tag!.id)
})

test('a pasted path cannot trigger a slash command, but a typed command with path arguments still can', () => {
  const doc = inlineLegacyPaths({ text: '', attachments: [file('/review')] }, () => 'native')
  expect(doc.attachments[0]!.tag!.id).toBe('native')
  expect(startsWithTaggedPath(doc.text, doc.attachments)).toBe(true)
  const typed = editPaths(doc, { start: 0, end: 0 }, '/review ')
  expect(startsWithTaggedPath(typed.text, typed.attachments)).toBe(false)
})
