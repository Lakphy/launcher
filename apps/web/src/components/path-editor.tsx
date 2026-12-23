import { editPaths, editProjectedText, mapOffset, pathLabel, projectPaths, type MessageAttachment, type PathDocument, type TextSelection } from '@launcher/client'
import { useLayoutEffect, useMemo, useRef, type ClipboardEvent, type KeyboardEvent, type RefObject } from 'react'
import { useI18n } from '@/lib/i18n'

/** Keep contenteditable ownership with the browser during composition. Tags
 * are DOM atoms. Only projected text and recorded ranges enter the draft. */
export function PathEditor({
  doc, progress, selection: selectionRef, onChange, onKeyDown, onFiles, onOpen, onCursor, className,
}: {
  doc: PathDocument
  progress: Record<string, number>
  selection: RefObject<TextSelection>
  onChange: (next: PathDocument) => void
  onKeyDown: (event: KeyboardEvent<HTMLDivElement>) => void
  onFiles: (data: DataTransfer) => boolean
  onOpen: (item: MessageAttachment) => void
  onCursor: (offset: number) => void
  className?: string
}) {
  const { t } = useI18n()
  const cancelUpload = t('composer.cancel_upload')
  const root = useRef<HTMLDivElement>(null)
  const composing = useRef(false)
  const view = useMemo(() => projectPaths(doc), [doc])
  const previous = useRef<PathDocument | null>(null)

  function record() {
    const el = root.current
    const current = window.getSelection()
    if (!el || !current?.rangeCount || !el.contains(current.anchorNode)) return
    const range = current.getRangeAt(0)
    const prefix = document.createRange()
    prefix.selectNodeContents(el)
    prefix.setEnd(range.startContainer, range.startOffset)
    const start = prefix.toString().length
    const end = start + range.toString().length
    selectionRef.current = {
      start: mapOffset(view, doc, start),
      end: mapOffset(view, doc, end, start !== end),
    }
    onCursor(selectionRef.current.end)
  }

  useLayoutEffect(() => {
    const el = root.current!
    if (composing.current || previous.current === doc) return
    const prior = previous.current
    previous.current = doc
    if (prior) {
      // A pending label can expand while typing continues on its right.
      for (const item of prior.attachments) {
        const old = item.tag
        if (old?.source !== 'pending') continue
        const next = doc.attachments.find((a) => a.tag?.id === old.id)?.tag
        if (!next || next.source === 'pending') continue
        const delta = next.end - next.start - (old.end - old.start)
        if (selectionRef.current.start >= old.end) selectionRef.current.start += delta
        if (selectionRef.current.end >= old.end) selectionRef.current.end += delta
      }
    }
    const nodes: Node[] = []
    let offset = 0
    for (const item of view.attachments) {
      const tag = item.tag!
      nodes.push(document.createTextNode(view.text.slice(offset, tag.start)))
      const chip = document.createElement('span')
      chip.contentEditable = 'false'
      chip.tabIndex = 0
      chip.role = 'button'
      if (tag.source === 'pending') {
        chip.dataset.upload = tag.id
      } else {
        chip.title = item.path
        chip.ariaLabel = item.path
      }
      chip.textContent = pathLabel(item)
      chip.style.cssText = 'background:color-mix(in srgb,currentColor 11%,transparent);border-radius:5px;padding:1px 3px;cursor:pointer;white-space:nowrap'
      chip.onclick = () => onOpen(item)
      chip.onkeydown = (event) => {
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault()
          event.stopPropagation()
          onOpen(item)
        }
      }
      nodes.push(chip)
      offset = tag.end
    }
    nodes.push(document.createTextNode(view.text.slice(offset)))
    const focused = !prior || document.activeElement === el
    el.replaceChildren(...nodes)
    if (!focused) return
    el.focus()
    const point = (at: number): [Node, number] => {
      let remaining = mapOffset(doc, view, at)
      for (const node of nodes) {
        const length = node.textContent?.length ?? 0
        if (node.nodeType === Node.TEXT_NODE && remaining <= length) return [node, Math.max(0, remaining)]
        remaining -= length
      }
      return [el, nodes.length]
    }
    window.getSelection()?.setBaseAndExtent(...point(selectionRef.current.start), ...point(selectionRef.current.end))
  })

  // Update progress after projecting the document so a new chip gets its
  // label immediately. Locale changes should not recreate the selection.
  useLayoutEffect(() => {
    if (!doc.attachments.some(item => item.tag?.source === 'pending')) return
    for (const chip of root.current?.querySelectorAll<HTMLElement>('[data-upload]') ?? []) {
      const value = progress[chip.dataset.upload!]
      chip.title = value === undefined ? cancelUpload : `${cancelUpload} · ${value}%`
      chip.ariaLabel = chip.title
      chip.style.backgroundImage = value === undefined ? '' :
        `linear-gradient(to right,rgba(70,135,240,.25) ${value}%,transparent ${value}%)`
    }
  }, [cancelUpload, doc, progress])

  function insert(text: string) {
    record()
    const next = editPaths(doc, selectionRef.current, text)
    const end = selectionRef.current.start + text.length
    selectionRef.current = { start: end, end }
    onChange(next)
    onCursor(end)
  }

  function input() {
    if (composing.current || !root.current) return
    const next = editProjectedText(doc, root.current.textContent ?? '', selectionRef.current)
    const el = root.current
    const range = window.getSelection()
    if (range?.focusNode && el.contains(range.focusNode)) {
      const prefix = document.createRange()
      prefix.selectNodeContents(el)
      prefix.setEnd(range.focusNode, range.focusOffset)
      const end = mapOffset(projectPaths(next), next, prefix.toString().length, true)
      selectionRef.current = { start: end, end }
      onCursor(end)
    }
    onChange(next)
  }

  function copy(event: ClipboardEvent<HTMLDivElement>, remove: boolean) {
    record()
    const { start, end } = selectionRef.current
    event.preventDefault()
    event.clipboardData.setData('text/plain', doc.text.slice(start, end))
    if (remove) insert('')
  }

  return <div
    ref={root} contentEditable role="textbox" aria-multiline aria-label={t('composer.message')}
    className={className} style={{ whiteSpace: 'pre-wrap', overflowY: 'auto', overflowWrap: 'anywhere' }}
    onInput={input}
    onCompositionStart={() => { composing.current = true }}
    onCompositionEnd={() => { composing.current = false; input() }}
    onMouseUp={record} onKeyUp={record} onBlur={record}
    onCopy={(event) => copy(event, false)} onCut={(event) => copy(event, true)}
    onPaste={(event) => {
      event.preventDefault()
      record()
      if (!onFiles(event.clipboardData)) insert(event.clipboardData.getData('text/plain'))
    }}
    onKeyDown={(event) => {
      if (event.nativeEvent.isComposing || composing.current) return
      record()
      const { start, end } = selectionRef.current
      if (event.key === 'Enter' && event.shiftKey) { event.preventDefault(); insert('\n'); return }
      if (start === end && (event.key === 'Backspace' || event.key === 'Delete')) {
        const tag = doc.attachments.find((a) => event.key === 'Backspace' ? a.tag?.end === start : a.tag?.start === start)?.tag
        if (tag) {
          event.preventDefault()
          selectionRef.current = { start: tag.start, end: tag.start }
          onChange(editPaths(doc, tag, ''))
          return
        }
      }
      onKeyDown(event)
    }}
  />
}
