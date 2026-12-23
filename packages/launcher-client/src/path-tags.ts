import type { MessageAttachment } from './generated'

export type PathDocument = { text: string; attachments: MessageAttachment[] }
export type TextSelection = { start: number; end: number }

export function pathLabel(item: MessageAttachment) {
  return item.tag?.source === 'pending' ? '⟦…⟧' : `⟦${item.name}⟧`
}

export function pendingPath(id: string): MessageAttachment {
  return {
    path: '', name: '', mention: '', is_dir: false, is_image: false,
    tag: { id, start: 0, end: 1, source: 'pending' },
  }
}

function literal(item: MessageAttachment) {
  return item.tag?.source === 'pending' ? '\uFFFC' : item.path
}

export function hasPendingPath(items: MessageAttachment[]) {
  return items.some((item) => item.tag?.source === 'pending')
}

/** Only the live editor owns unfinished transfers. Persist neither their
 * placeholders nor the empty attachment records. A corrupt interval must
 * never delete user text, even if it contains a literal U+FFFC elsewhere. */
export function withoutPendingPaths(doc: PathDocument): PathDocument {
  if (!hasPendingPath(doc.attachments)) return doc
  const attachments: MessageAttachment[] = []
  let text = ''
  let cursor = 0
  let removed = 0
  for (const item of doc.attachments) {
    const tag = item.tag
    if (tag?.source !== 'pending') {
      attachments.push(tag && removed ? { ...item, tag: {
        ...tag, start: Math.max(0, tag.start - removed), end: Math.max(0, tag.end - removed),
      } } : item)
    } else if (Number.isSafeInteger(tag.start) && tag.start >= cursor && tag.end === tag.start + 1 &&
        doc.text[tag.start] === '\uFFFC') {
      text += doc.text.slice(cursor, tag.start)
      cursor = tag.end
      removed++
    }
  }
  text += doc.text.slice(cursor)
  if (!attachments.length && removed > 1 && text.length === removed - 1 &&
      doc.text.split(' ').every((part) => part === '\uFFFC')) text = ''
  return { text, attachments }
}

export function shiftTags(items: MessageAttachment[], offset: number) {
  return items.map((item) => item.tag ? {
    ...item, tag: { ...item.tag, start: item.tag.start + offset, end: item.tag.end + offset },
  } : item)
}

/** Canonical text contains absolute daemon paths. This is the only conversion
 * to short labels. An invalid or legacy interval never hides arbitrary text. */
export function projectPaths(document: PathDocument): PathDocument {
  const { text, attachments } = document
  let result = ''
  let cursor = 0
  const visible: MessageAttachment[] = []
  for (const item of attachments) {
    const tag = item.tag
    if (!tag || tag.start < cursor || text.slice(tag.start, tag.end) !== literal(item)) continue
    result += text.slice(cursor, tag.start)
    const start = result.length
    result += pathLabel(item)
    visible.push({ ...item, tag: { ...tag, start, end: result.length } })
    cursor = tag.end
  }
  return { text: result + text.slice(cursor), attachments: visible }
}

export function mapOffset(from: PathDocument, to: PathDocument, offset: number, right = false) {
  let adjustment = 0
  for (const item of from.attachments) {
    const tag = item.tag
    if (!tag || offset <= tag.start) break
    const target = to.attachments.find((other) => other.tag?.id === tag.id)?.tag
    if (!target) continue
    if (offset < tag.end) return right ? target.end : target.start
    adjustment = target.end - tag.end
  }
  return offset + adjustment
}

/** Apply one editor operation. Expanding the selection before making the edit
 * also handles native IME replacement and backspace at either chip boundary. */
export function editPaths(doc: PathDocument, selection: TextSelection, replacement: string, insert: MessageAttachment[] = []): PathDocument {
  let start = Math.max(0, Math.min(selection.start, doc.text.length))
  let end = Math.max(start, Math.min(selection.end, doc.text.length))
  const before: MessageAttachment[] = []
  const after: MessageAttachment[] = []
  for (const item of doc.attachments) {
    const tag = item.tag
    if (!tag || tag.end <= start) before.push(item)
    else if (tag.start >= end) after.push(item)
    else {
      start = Math.min(start, tag.start)
      end = Math.max(end, tag.end)
    }
  }
  let text = doc.text.slice(0, start) + replacement
  // A multi-file paste must not collapse into one plausible but nonexistent
  // absolute path. Only add separators on insertion, never on resolution.
  for (const item of insert) {
    if (item.tag?.source === 'pending' && before.at(-1)?.tag?.end === text.length) text += ' '
    const at = text.length
    text += literal(item)
    before.push({
      ...item,
      tag: {
        id: item.tag?.id ?? crypto.randomUUID(),
        start: at, end: text.length,
        source: item.tag?.source === 'pending' ? 'pending' : item.blob_reference ? 'managed' : 'original',
      },
    })
  }
  if (insert.at(-1)?.tag?.source === 'pending' && after[0]?.tag?.start === end) text += ' '
  return { text: text + doc.text.slice(end), attachments: [...before, ...shiftTags(after, text.length - end)] }
}

export function resolvePendingPath(doc: PathDocument, id: string, item?: MessageAttachment): PathDocument {
  const tag = doc.attachments.find((a) => a.tag?.id === id && a.tag.source === 'pending')?.tag
  if (!tag) return doc
  return editPaths(doc, tag, '', item ? [{ ...item, tag: { ...tag, source: item.blob_reference ? 'managed' : 'original' } }] : [])
}

/** Convert a native text replacement from the displayed string back to
 * canonical coordinates. Only recorded intervals are interpreted as paths. */
export function editProjectedText(doc: PathDocument, value: string, selection?: TextSelection): PathDocument {
  const view = projectPaths(doc)
  if (value === view.text) return doc
  // Equal labels can refer to different host objects. A longest-prefix diff
  // alone always removes the last copy, regardless of the selected tag.
  if (selection) {
    const a = mapOffset(doc, view, selection.start)
    const b = mapOffset(doc, view, selection.end, true)
    const delta = value.length - view.text.length
    const candidates = a === b && delta < 0
      ? [{ from: a + delta, to: a }, { from: a, to: a - delta }]
      : [{ from: a, to: b }]
    for (const { from, to } of candidates) {
      if (from < 0 || to > view.text.length || to + delta < from) continue
      if (view.text.slice(0, from) !== value.slice(0, from) ||
          view.text.slice(to) !== value.slice(to + delta)) continue
      return editPaths(doc, {
        start: mapOffset(view, doc, from),
        end: mapOffset(view, doc, to, to !== from),
      }, value.slice(from, to + delta))
    }
  }
  let start = 0
  let end = view.text.length
  let next = value.length
  while (start < end && start < next && view.text[start] === value[start]) start++
  while (end > start && next > start && view.text[end - 1] === value[next - 1]) { end--; next-- }
  const a = mapOffset(view, doc, start)
  const b = mapOffset(view, doc, end, end > start)
  return editPaths(doc, { start: a, end: b }, value.slice(start, next))
}

/** Old persisted attachment-only drafts are still editable and sendable.
 * Never infer an attachment from arbitrary text. */
export function inlineLegacyPaths(doc: PathDocument, newId: () => string = () => crypto.randomUUID()): PathDocument {
  const legacy = doc.attachments.filter((item) => !item.tag)
  if (!legacy.length) return doc
  const result = { text: doc.text, attachments: doc.attachments.filter((item) => item.tag) }
  for (const item of legacy) {
    const start = result.text.length
    Object.assign(result, editPaths(result, { start, end: start }, start ? ' ' : '', [{
      ...item, tag: { id: newId(), start, end: start, source: item.blob_reference ? 'managed' : 'original' },
    }]))
  }
  return result
}

/** An absolute path such as /review can match a real slash command. Only a
 * command token the author actually typed can activate a command or template. */
export function startsWithTaggedPath(text: string, attachments: MessageAttachment[]) {
  const first = attachments[0]?.tag
  return Boolean(first && !text.slice(0, first.start).trim())
}
