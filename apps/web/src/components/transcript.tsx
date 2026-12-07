import * as stylex from '@stylexjs/stylex'
import type {
  ActivityFileChange,
  ActivityItem,
  AgentSession,
  Checkpoint,
  Message,
  MessageAttachment,
  ReviewDiffSource,
} from '@launcher/client'
import { activitiesForBlock } from '@launcher/client/event-reducer'
import {
  activityDisclosureSections,
  activityDisplayTitle,
  activityFileChangeStats,
  activityHeaderTitle,
  activityRowDetail,
  assistantResponseFooters,
  fencedCode,
  formatDuration,
  formatMessageTime,
  formatWorkingElapsed,
  reasoningTitle,
  turnAnswerStart,
  userMessageRewindTurnCount,
} from '@launcher/client/transcript-presentation'
import { supportsConversationFork } from '@launcher/client/usage'
import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from 'react'
import { Virtuoso, type VirtuosoHandle } from 'react-virtuoso'
import { useCopyFeedback } from '@/hooks/use-copy-feedback'
import { useDaemon } from '@/lib/daemon-context'
import { backgroundStatusKey, useI18n } from '@/lib/i18n'
import {
  attachmentCacheKey,
  fetchCachedActivityImage,
  fetchCachedAttachmentImage,
  getCachedImageUrl,
} from '@/lib/image-cache'
import type { BackgroundWorkItem } from '@/lib/runtime-context'
import type { TranscriptLinkRoute } from '@/lib/transcript-links'
import { activeNavigationTurn } from '@/lib/transcript-navigation'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { ImagePreview } from './image-preview'
import { FileTypeIcon, LauncherIcon, type LauncherIconName } from './launcher-icon'
import { MarkdownView, TranscriptLinkContext } from './markdown-view'
import {
  Button,
  ContextMenuSurface,
  IconButton,
  PulseDot,
  TextArea,
  TextField,
  WorkingWaveDots,
  type ActionMenuSection,
} from './primitives'

const floatIn = stylex.keyframes({
  '0%': { opacity: 0, transform: 'translateX(-50%) translateY(6px) scale(0.95)' },
  '100%': { opacity: 1, transform: 'translateX(-50%) translateY(0) scale(1)' },
})

const barIn = stylex.keyframes({
  '0%': { opacity: 0, transform: 'translateY(-6px) scale(0.98)' },
  '100%': { opacity: 1, transform: 'translateY(0) scale(1)' },
})

const styles = stylex.create({
  root: {
    position: 'relative',
    flex: 1,
    minHeight: 0,
    width: '100%',
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  rowOuter: {
    width: '100%',
    display: 'flex',
    justifyContent: 'center',
  },
  rowInner: {
    width: '100%',
    maxWidth: 720,
    paddingInline: 20,
    paddingBlock: 8,
  },
  firstRow: {
    paddingTop: 22,
  },
  lastRow: {
    paddingBottom: 22,
  },
  followupGap: {
    paddingTop: 48,
  },
  userCol: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'flex-end',
    gap: 4,
  },
  attachmentRow: {
    display: 'flex',
    flexWrap: 'wrap',
    justifyContent: 'flex-end',
    gap: 6,
    maxWidth: 540,
  },
  attachmentTile: {
    width: 96,
    height: 80,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.inset,
    overflow: 'hidden',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 4,
    padding: 4,
    cursor: 'pointer',
    transitionProperty: 'border-color, transform',
    transitionDuration: '120ms',
  },
  attachmentImg: {
    width: '100%',
    height: '100%',
    objectFit: 'cover',
    borderRadius: 8,
  },
  attachmentName: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    maxWidth: '100%',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  userBubble: {
    maxWidth: 540,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.bubble,
    backgroundColor: colors.bubble,
    color: colors.text,
    paddingBlock: 9,
    paddingInline: 14,
    maxHeight: 400,
    overflowY: 'auto',
  },
  editBubble: {
    width: 'min(540px, 100%)',
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.inputBorderFocus,
    backgroundColor: colors.composer,
    padding: 10,
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
  },
  editActions: {
    display: 'flex',
    justifyContent: 'flex-end',
    gap: 6,
  },
  assistantCol: {
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
    paddingBlock: 4,
  },
  systemRow: {
    display: 'flex',
    justifyContent: 'center',
    paddingBlock: 4,
  },
  systemPill: {
    paddingBlock: 4,
    paddingInline: 12,
    borderRadius: radii.full,
    backgroundColor: colors.overlay,
    color: colors.textTertiary,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
  },
  footer: {
    height: 28,
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    opacity: {
      default: 0,
      ':hover': 1,
      ':focus-within': 1,
    },
    transitionProperty: 'opacity',
    transitionDuration: '120ms',
  },
  footerVisible: {
    opacity: 1,
  },
  footerRight: {
    justifyContent: 'flex-end',
  },
  timestamp: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    paddingInline: 4,
  },
  foldRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    height: 24,
    width: '100%',
    cursor: 'pointer',
    color: {
      default: colors.textTertiary,
      ':hover': colors.textSecondary,
    },
    transitionProperty: 'color',
    transitionDuration: '120ms',
  },
  foldLine: {
    flex: 1,
    height: 1,
    backgroundColor: colors.border,
  },
  foldLabel: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 4,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    fontWeight: 500,
    whiteSpace: 'nowrap',
  },
  activityWrap: {
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
  },
  activityClusterBtn: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    height: 26,
    paddingInline: 4,
    borderRadius: radii.sm,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    fontWeight: 500,
    color: {
      default: colors.textSecondary,
      ':hover': colors.text,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    alignSelf: 'flex-start',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
  },
  activityTree: {
    marginLeft: 6,
    paddingLeft: 12,
    borderLeftWidth: 1,
    borderLeftStyle: 'solid',
    borderLeftColor: colors.border,
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
  },
  activityCard: {
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    overflow: 'hidden',
  },
  activityCardHead: {
    width: '100%',
    minHeight: 28,
    paddingInline: 10,
    paddingBlock: 4,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textSecondary,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '120ms',
  },
  activityTitle: {
    fontWeight: 600,
    color: colors.text,
    flexShrink: 0,
  },
  activityDetail: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    color: colors.textTertiary,
    fontFamily: fonts.mono,
    fontSize: '11.5px',
  },
  activityBody: {
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    paddingBlock: 8,
    paddingInline: 12,
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
  },
  reasoningScroll: {
    maxHeight: 400,
    overflowY: 'auto',
    color: colors.textSecondary,
  },
  sectionLabelRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    marginBottom: 4,
  },
  sectionLabel: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    fontWeight: 600,
    color: colors.textTertiary,
    textTransform: 'uppercase',
    letterSpacing: '0.03em',
  },
  monoBox: {
    margin: 0,
    maxHeight: 400,
    overflow: 'auto',
    padding: 8,
    borderRadius: radii.sm,
    backgroundColor: colors.inset,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    fontFamily: fonts.mono,
    fontSize: fonts.code,
    lineHeight: 1.5,
    color: colors.textSecondary,
    whiteSpace: 'pre-wrap',
    wordBreak: 'break-word',
  },
  diffFileCard: {
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    overflow: 'hidden',
  },
  diffFileHead: {
    height: 24,
    paddingInline: 8,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    backgroundColor: colors.overlay,
    fontSize: fonts.caption,
    fontFamily: fonts.mono,
    color: colors.textSecondary,
  },
  diffBody: {
    maxHeight: 320,
    overflow: 'auto',
    fontFamily: fonts.mono,
    fontSize: fonts.code,
    lineHeight: 1.5,
  },
  diffLine: {
    paddingInline: 10,
    whiteSpace: 'pre',
    borderLeftWidth: 2,
    borderLeftStyle: 'solid',
    borderLeftColor: 'transparent',
  },
  diffAdd: {
    backgroundColor: colors.diffAddBg,
    borderLeftColor: colors.success,
    color: colors.text,
  },
  diffDel: {
    backgroundColor: colors.diffDelBg,
    borderLeftColor: colors.danger,
    color: colors.textSecondary,
  },
  diffMeta: {
    backgroundColor: colors.overlay,
    color: colors.textTertiary,
    fontSize: '11px',
  },
  statAdd: {
    color: colors.success,
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
  },
  statDel: {
    color: colors.danger,
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
  },
  changedCard: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    overflow: 'hidden',
  },
  changedHead: {
    minHeight: 56,
    paddingInline: 14,
    paddingBlock: 10,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
  },
  changedHeadLeft: {
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    minWidth: 0,
  },
  changedIconBox: {
    width: 32,
    height: 32,
    borderRadius: radii.sm,
    backgroundColor: colors.overlay,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    color: colors.textSecondary,
    flexShrink: 0,
  },
  changedTitle: {
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    fontWeight: 600,
    color: colors.text,
  },
  changedFileRow: {
    height: 34,
    paddingInline: 14,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    width: '100%',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '120ms',
  },
  changedFilePath: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontFamily: fonts.mono,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  changedToggle: {
    height: 36,
    width: '100%',
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 4,
    fontSize: fonts.subhead,
    color: {
      default: colors.textTertiary,
      ':hover': colors.text,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
  },
  workingRow: {
    height: 22,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  scrollBottomBtn: {
    position: 'absolute',
    bottom: 10,
    left: '50%',
    transform: {
      default: 'translateX(-50%) scale(1)',
      ':active': 'translateX(-50%) scale(0.94)',
    },
    width: 34,
    height: 34,
    borderRadius: radii.full,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: {
      default: colors.raised,
      ':hover': colors.overlayStrong,
    },
    color: colors.text,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    cursor: 'pointer',
    zIndex: 12,
    transitionProperty: 'background-color, transform',
    transitionDuration: '130ms',
    animationName: floatIn,
    animationDuration: '160ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  findBar: {
    position: 'absolute',
    top: 8,
    right: 12,
    width: 'min(360px, calc(100% - 24px))',
    padding: 6,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    zIndex: 20,
    animationName: barIn,
    animationDuration: '150ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  findCount: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
    whiteSpace: 'nowrap',
    paddingInline: 4,
    fontVariantNumeric: 'tabular-nums',
  },
  navRail: {
    position: 'absolute',
    left: 14,
    top: '50%',
    transform: 'translateY(-50%)',
    width: 40,
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
    zIndex: 10,
  },
  navTickBtn: {
    height: 10,
    display: 'flex',
    alignItems: 'center',
    cursor: 'pointer',
    padding: 0,
  },
  navTickBar: {
    height: 2,
    borderRadius: radii.full,
    backgroundColor: colors.textGhost,
    opacity: 0.45,
    transitionProperty: 'width, opacity, background-color',
    transitionDuration: '240ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
  },
  navTickActive: {
    backgroundColor: colors.text,
    opacity: 1,
  },
  navPreview: {
    position: 'absolute',
    left: 44,
    top: '50%',
    transform: 'translateY(-50%)',
    width: 300,
    maxHeight: 124,
    paddingBlock: 12,
    paddingInline: 14,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    overflow: 'hidden',
    pointerEvents: 'none',
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },
  navPreviewTitle: {
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    fontWeight: 600,
    color: colors.text,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  navPreviewBody: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
    display: '-webkit-box',
    WebkitLineClamp: 3,
    WebkitBoxOrient: 'vertical',
    overflow: 'hidden',
  },
  bgPill: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 4,
    height: 20,
    paddingInline: 6,
    borderRadius: radii.full,
    backgroundColor: colors.overlay,
    color: colors.textSecondary,
    fontSize: fonts.caption,
  },
})

type TranscriptItem =
  | {
      kind: 'message'
      key: string
      message: Message
      turnCount: number | null
      isFinalResponse: boolean
      footer: { content: string; timestamp: number } | null
    }
  | {
      kind: 'activities'
      key: string
      activities: ActivityItem[]
    }
  | {
      kind: 'turnFold'
      key: string
      turnId: string
      durationSeconds: number
      interrupted: boolean
      expanded: boolean
    }
  | {
      kind: 'changedFiles'
      key: string
      checkpoint: Checkpoint
      turnId: string
      turnCount: number
    }

interface NavTurn {
  turnNumber: number
  itemIndex: number
  promptPreview: string
  responsePreview: string
}

function buildTranscriptItems(
  session: AgentSession,
  expandedFolds: ReadonlySet<string>,
): TranscriptItem[] {
  const items: TranscriptItem[] = []
  const blocksByAfter = new Map<
    number,
    Array<{ turnId: string | null; activities: ActivityItem[] }>
  >()
  for (const block of session.transcript_blocks) {
    const list = blocksByAfter.get(block.after_message) ?? []
    list.push({ turnId: block.turn_id ?? null, activities: activitiesForBlock(block) })
    blocksByAfter.set(block.after_message, list)
  }

  const turnById = new Map(session.turns.map((turn) => [turn.id, turn]))
  const responseFooters = assistantResponseFooters(session)
  const lastAssistantByTurn = new Map<string, string>()
  const lastMessageIdxByTurn = new Map<string, number>()

  // Compute Desktop's `turnAnswerStart` boundary for each settled turn so
  // interim assistant messages preceding later tool calls fold together with
  // tool/reasoning blocks under the single "Worked for …" divider.
  const turnRows = new Map<string, Array<{ msgIndex: number | null }>>()
  for (let i = 0; i <= session.messages.length; i += 1) {
    for (const block of blocksByAfter.get(i) ?? []) {
      const tid = block.turnId ?? session.messages[i - 1]?.turn_id ?? null
      if (!tid) continue
      const list = turnRows.get(tid) ?? []
      list.push({ msgIndex: null })
      turnRows.set(tid, list)
    }
    const msg = session.messages[i]
    if (msg?.turn_id) {
      lastMessageIdxByTurn.set(msg.turn_id, i)
      if (msg.role === 'assistant') {
        lastAssistantByTurn.set(msg.turn_id, msg.id)
        const list = turnRows.get(msg.turn_id) ?? []
        list.push({ msgIndex: i })
        turnRows.set(msg.turn_id, list)
      }
    }
  }
  const foldedInterimMessageIndexes = new Set<number>()
  for (const [turnId, rows] of turnRows) {
    const turn = turnById.get(turnId)
    if (!turn || turn.status === 'running' || expandedFolds.has(turnId)) continue
    const answerStart = turnAnswerStart(
      rows,
      (row) => row.msgIndex !== null && Boolean(session.messages[row.msgIndex]?.content.trim()),
    )
    for (let i = 0; i < answerStart; i += 1) {
      const idx = rows[i]?.msgIndex
      if (idx !== null && idx !== undefined) {
        foldedInterimMessageIndexes.add(idx)
      }
    }
  }

  const foldedTurnsEmitted = new Set<string>()
  const changedFilesEmitted = new Set<string>()

  const emitChangedFiles = (turnId: string | null) => {
    if (!turnId || changedFilesEmitted.has(turnId)) return
    const turn = turnById.get(turnId)
    if (turn?.checkpoint?.status === 'ready' && turn.checkpoint.files.length > 0) {
      changedFilesEmitted.add(turnId)
      items.push({
        kind: 'changedFiles',
        key: `changed:${turn.id}`,
        checkpoint: turn.checkpoint,
        turnId: turn.id,
        turnCount: turn.turn_count,
      })
    }
  }

  const emitBlocksAt = (afterIndex: number) => {
    const groups = blocksByAfter.get(afterIndex)
    if (!groups) return
    groups.forEach(({ turnId: blockTurnId, activities }, gIdx) => {
      if (activities.length === 0) return
      const turnId = blockTurnId ?? session.messages[afterIndex - 1]?.turn_id ?? null
      const turn = turnId ? turnById.get(turnId) : undefined
      if (turn && turn.status !== 'running' && !expandedFolds.has(turn.id)) {
        if (!foldedTurnsEmitted.has(turn.id)) {
          foldedTurnsEmitted.add(turn.id)
          const duration = Math.max(1, (turn.completed_at ?? turn.started_at) - turn.started_at)
          items.push({
            kind: 'turnFold',
            key: `fold:${turn.id}`,
            turnId: turn.id,
            durationSeconds: duration,
            interrupted: turn.status === 'interrupted',
            expanded: false,
          })
        }
        return
      }
      if (turn && turn.status !== 'running' && !foldedTurnsEmitted.has(turn.id)) {
        foldedTurnsEmitted.add(turn.id)
        const duration = Math.max(1, (turn.completed_at ?? turn.started_at) - turn.started_at)
        items.push({
          kind: 'turnFold',
          key: `fold:${turn.id}`,
          turnId: turn.id,
          durationSeconds: duration,
          interrupted: turn.status === 'interrupted',
          expanded: true,
        })
      }
      items.push({
        kind: 'activities',
        key: `act:${afterIndex}:${gIdx}:${activities[0]!.id}`,
        activities,
      })
    })
  }

  emitBlocksAt(0)
  session.messages.forEach((msg, idx) => {
    const turn = msg.turn_id ? turnById.get(msg.turn_id) : undefined
    const isFinalResponse =
      msg.role === 'assistant' &&
      (!msg.turn_id || lastAssistantByTurn.get(msg.turn_id) === msg.id)

    if (foldedInterimMessageIndexes.has(idx) && turn) {
      if (!foldedTurnsEmitted.has(turn.id)) {
        foldedTurnsEmitted.add(turn.id)
        const duration = Math.max(1, (turn.completed_at ?? turn.started_at) - turn.started_at)
        items.push({
          kind: 'turnFold',
          key: `fold:${turn.id}`,
          turnId: turn.id,
          durationSeconds: duration,
          interrupted: turn.status === 'interrupted',
          expanded: false,
        })
      }
      emitBlocksAt(idx + 1)
      return
    }

    const footer = responseFooters.get(idx) ?? null
    items.push({
      kind: 'message',
      key: `msg:${msg.id}`,
      message: msg,
      turnCount: turn?.turn_count ?? null,
      isFinalResponse,
      footer,
    })

    emitBlocksAt(idx + 1)

    // Place ChangedFilesCard AFTER the final assistant response (or at the end of a tool-only turn).
    if (isFinalResponse && turn) {
      emitChangedFiles(turn.id)
    } else if (
      turn &&
      !lastAssistantByTurn.has(turn.id) &&
      lastMessageIdxByTurn.get(turn.id) === idx
    ) {
      emitChangedFiles(turn.id)
    }
  })

  return items
}

function transcriptNavigationTurns(items: readonly TranscriptItem[]): NavTurn[] {
  const turns: NavTurn[] = []
  items.forEach((item, index) => {
    if (item.kind === 'message' && item.message.role === 'user') {
      const prompt = (item.message.display_content ?? item.message.content).trim()
      turns.push({
        turnNumber: turns.length + 1,
        itemIndex: index,
        promptPreview: prompt.slice(0, 80) || 'Prompt',
        responsePreview: '',
      })
    } else if (
      item.kind === 'message' &&
      item.message.role === 'assistant' &&
      turns.length > 0
    ) {
      const latest = turns[turns.length - 1]!
      latest.responsePreview = item.message.content.trim().slice(0, 140)
    }
  })
  return turns
}

export interface TranscriptProps {
  session: AgentSession
  cwd: string | null
  turnRefs: number[]
  backgroundWork: BackgroundWorkItem[]
  findOpen: boolean
  onCloseFind: () => void
  onOpenLink: (target: TranscriptLinkRoute) => void
  onOpenDiff: (source: ReviewDiffSource) => void
  onOpenFile: (path: string) => void
  onOpenBackgroundWork: (item: BackgroundWorkItem) => void
  onCopyToComposer: (text: string) => void
  onRewindMessage: (turnCount: number, prompt: string, attachments?: MessageAttachment[]) => Promise<void>
  onForkFromResponse: (turnCount: number) => Promise<void>
}

export const Transcript = memo(function Transcript({
  session,
  cwd,
  turnRefs,
  backgroundWork,
  findOpen,
  onCloseFind,
  onOpenLink,
  onOpenDiff,
  onOpenFile,
  onOpenBackgroundWork,
  onCopyToComposer,
  onRewindMessage,
  onForkFromResponse,
}: TranscriptProps) {
  const { t } = useI18n()
  const virtuosoRef = useRef<VirtuosoHandle>(null)
  const findInputRef = useRef<HTMLInputElement>(null)
  const [expandedFolds, setExpandedFolds] = useState<Set<string>>(() => new Set())
  const [atBottom, setAtBottom] = useState(true)
  const [editingTurn, setEditingTurn] = useState<{ turnCount: number; text: string; attachments: MessageAttachment[] } | null>(null)
  const [previewImage, setPreviewImage] = useState<{ src: string; alt: string } | null>(null)
  const [findQuery, setFindQuery] = useState('')
  const [activeMatchIdx, setActiveMatchIdx] = useState(0)
  const [visibleRange, setVisibleRange] = useState({ startIndex: 0, endIndex: 0 })
  const [hoveredNavTurn, setHoveredNavTurn] = useState<number | null>(null)
  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1_000))

  const isWorking =
    session.status === 'connecting' ||
    session.status === 'working' ||
    session.status === 'waiting' ||
    session.status === 'background'

  useEffect(() => {
    if (!isWorking) return
    const timer = window.setInterval(() => setNowSeconds(Math.floor(Date.now() / 1_000)), 1_000)
    return () => window.clearInterval(timer)
  }, [isWorking])

  useEffect(() => {
    if (!findOpen) return
    const timer = window.setTimeout(() => findInputRef.current?.focus(), 0)
    return () => window.clearTimeout(timer)
  }, [findOpen])

  const effectiveFindQuery = findOpen ? findQuery : ''

  const items = useMemo(
    () => buildTranscriptItems(session, expandedFolds),
    [session, expandedFolds],
  )

  const navTurns = useMemo(() => transcriptNavigationTurns(items), [items])

  const matchingRowIndices = useMemo(() => {
    const q = effectiveFindQuery.trim().toLowerCase()
    if (!q) return []
    const hits: number[] = []
    items.forEach((item, index) => {
      if (item.kind === 'message') {
        const text = (item.message.display_content ?? item.message.content).toLowerCase()
        if (text.includes(q)) hits.push(index)
      }
    })
    return hits
  }, [items, effectiveFindQuery])

  const clampedMatchIdx =
    matchingRowIndices.length > 0 ? Math.min(activeMatchIdx, matchingRowIndices.length - 1) : 0

  const jumpToMatch = useCallback(
    (nextIndex: number) => {
      if (matchingRowIndices.length === 0) return
      const wrapped =
        ((nextIndex % matchingRowIndices.length) + matchingRowIndices.length) %
        matchingRowIndices.length
      setActiveMatchIdx(wrapped)
      virtuosoRef.current?.scrollToIndex({
        index: matchingRowIndices[wrapped],
        align: 'center',
        behavior: 'smooth',
      })
    },
    [matchingRowIndices],
  )

  const linkContextValue = useMemo(
    () => ({
      cwd,
      onOpenLink,
      onPreviewImage: (src: string, alt: string) => setPreviewImage({ src, alt }),
      searchQuery: findOpen ? findQuery : undefined,
    }),
    [cwd, onOpenLink, findOpen, findQuery],
  )

  const activeNavTurn = useMemo(
    () => activeNavigationTurn(navTurns, visibleRange.startIndex, atBottom) ?? 0,
    [navTurns, visibleRange.startIndex, atBottom],
  )

  const toggleFold = useCallback((turnId: string) => {
    setExpandedFolds((prev) => {
      const next = new Set(prev)
      if (next.has(turnId)) next.delete(turnId)
      else next.add(turnId)
      return next
    })
  }, [])

  const turnRefSet = useMemo(() => new Set(turnRefs), [turnRefs])
  const lastTurn = session.turns.at(-1)
  const workingElapsed =
    isWorking && lastTurn ? Math.max(0, nowSeconds - lastTurn.started_at) : 0

  return (
    <TranscriptLinkContext.Provider value={linkContextValue}>
      <div {...stylex.props(styles.root)}>
        {findOpen ? (
          <div {...stylex.props(styles.findBar)} role="search" aria-label={t('find.transcript')}>
            <TextField
              ref={findInputRef}
              size="compact"
              leadingIcon="search"
              value={findQuery}
              onChange={(e) => {
                setFindQuery(e.target.value)
                setActiveMatchIdx(0)
              }}
              placeholder={t('find.placeholder')}
              onKeyDown={(e) => {
                if (e.key === 'Escape') {
                  e.preventDefault()
                  setFindQuery('')
                  setActiveMatchIdx(0)
                  onCloseFind()
                } else if (e.key === 'Enter') {
                  e.preventDefault()
                  jumpToMatch(e.shiftKey ? clampedMatchIdx - 1 : clampedMatchIdx + 1)
                }
              }}
            />
            <span {...stylex.props(styles.findCount)}>
              {matchingRowIndices.length > 0
                ? `${clampedMatchIdx + 1}/${matchingRowIndices.length}`
                : effectiveFindQuery.trim()
                  ? '0/0'
                  : ''}
            </span>
            <IconButton
              icon="chevronUp"
              size="xs"
              aria-label={t('find.previous')}
              disabled={matchingRowIndices.length === 0}
              onClick={() => jumpToMatch(clampedMatchIdx - 1)}
            />
            <IconButton
              icon="chevronDown"
              size="xs"
              aria-label={t('find.next')}
              disabled={matchingRowIndices.length === 0}
              onClick={() => jumpToMatch(clampedMatchIdx + 1)}
            />
            <IconButton
              icon="x"
              size="xs"
              aria-label={t('actions.close')}
              onClick={() => {
                setFindQuery('')
                setActiveMatchIdx(0)
                onCloseFind()
              }}
            />
          </div>
        ) : null}

        <Virtuoso
          ref={virtuosoRef}
          style={{ flex: 1, minHeight: 0, width: '100%' }}
          data={items}
          followOutput={atBottom ? 'smooth' : false}
          atBottomStateChange={setAtBottom}
          atBottomThreshold={48}
          rangeChanged={setVisibleRange}
          computeItemKey={(_index, item) => item.key}
          components={{
            Footer: () =>
              isWorking ? (
                <div {...stylex.props(styles.rowOuter)}>
                  <div {...stylex.props(styles.rowInner, styles.lastRow)}>
                    <div {...stylex.props(styles.workingRow)}>
                      <WorkingWaveDots />
                      <span>
                        {session.status === 'background'
                          ? t('transcript.waiting_background')
                          : t('sidebar.working', {
                              elapsed: formatWorkingElapsed(workingElapsed, t),
                            })}
                      </span>
                    </div>
                  </div>
                </div>
              ) : (
                <div style={{ height: 18 }} />
              ),
          }}
          itemContent={(index, item) => {
            const isFirst = index === 0
            const isLast = index === items.length - 1 && !isWorking
            const isFollowupUser =
              index > 0 && item.kind === 'message' && item.message.role === 'user'

            return (
              <div {...stylex.props(styles.rowOuter)}>
                <div
                  {...stylex.props(
                    styles.rowInner,
                    isFirst && styles.firstRow,
                    isLast && styles.lastRow,
                    isFollowupUser && styles.followupGap,
                  )}
                >
                  <TranscriptRow
                    item={item}
                    session={session}
                    turnRefSet={turnRefSet}
                    backgroundWork={backgroundWork}
                    editingTurn={editingTurn}
                    onStartEdit={setEditingTurn}
                    onCancelEdit={() => setEditingTurn(null)}
                    onSubmitEdit={async (turnCount, text, attachments) => {
                      setEditingTurn(null)
                      await onRewindMessage(turnCount, text, attachments)
                    }}
                    onToggleFold={toggleFold}
                    onOpenDiff={onOpenDiff}
                    onOpenFile={onOpenFile}
                    onOpenBackgroundWork={onOpenBackgroundWork}
                    onPreviewImage={(src, alt) => setPreviewImage({ src, alt })}
                    onCopyToComposer={onCopyToComposer}
                    onForkFromResponse={onForkFromResponse}
                  />
                </div>
              </div>
            )
          }}
        />

        {navTurns.length >= 2 ? (
          <nav
            aria-label={t('transcript.conversation_turns')}
            {...stylex.props(styles.navRail)}
            onMouseLeave={() => setHoveredNavTurn(null)}
          >
            {navTurns.map((turn, idx) => {
              const focusIdx = hoveredNavTurn ?? activeNavTurn
              const distance = Math.abs(idx - focusIdx)
              const width =
                distance === 0 ? 28 : distance === 1 ? 20 : distance === 2 ? 13 : 8
              const active = idx === activeNavTurn || idx === hoveredNavTurn
              return (
                <button
                  key={turn.turnNumber}
                  type="button"
                  aria-label={`Jump to turn ${turn.turnNumber}`}
                  onMouseEnter={() => setHoveredNavTurn(idx)}
                  onFocus={() => setHoveredNavTurn(idx)}
                  onClick={() => {
                    virtuosoRef.current?.scrollToIndex({
                      index: turn.itemIndex,
                      align: 'start',
                      behavior: 'smooth',
                    })
                  }}
                  {...stylex.props(styles.navTickBtn)}
                >
                  <span
                    {...stylex.props(styles.navTickBar, active && styles.navTickActive)}
                    style={{ width }}
                  />
                </button>
              )
            })}
            {hoveredNavTurn !== null && navTurns[hoveredNavTurn] ? (
              <div {...stylex.props(styles.navPreview)}>
                <div {...stylex.props(styles.navPreviewTitle)}>
                  {navTurns[hoveredNavTurn].promptPreview}
                </div>
                {navTurns[hoveredNavTurn].responsePreview ? (
                  <div {...stylex.props(styles.navPreviewBody)}>
                    {navTurns[hoveredNavTurn].responsePreview}
                  </div>
                ) : null}
              </div>
            ) : null}
          </nav>
        ) : null}

        {!atBottom ? (
          <button
            type="button"
            aria-label={t('transcript.scroll_bottom')}
            onClick={() => {
              virtuosoRef.current?.scrollToIndex({
                index: Math.max(0, items.length - 1),
                align: 'end',
                behavior: 'smooth',
              })
            }}
            {...stylex.props(styles.scrollBottomBtn)}
          >
            <LauncherIcon name="arrowDown" size="md" />
          </button>
        ) : null}

        <ImagePreview image={previewImage} onClose={() => setPreviewImage(null)} />
      </div>
    </TranscriptLinkContext.Provider>
  )
})

const TranscriptRow = memo(function TranscriptRow({
  item,
  session,
  turnRefSet,
  backgroundWork,
  editingTurn,
  onStartEdit,
  onCancelEdit,
  onSubmitEdit,
  onToggleFold,
  onOpenDiff,
  onOpenFile,
  onOpenBackgroundWork,
  onPreviewImage,
  onCopyToComposer,
  onForkFromResponse,
}: {
  item: TranscriptItem
  session: AgentSession
  turnRefSet: Set<number>
  backgroundWork: BackgroundWorkItem[]
  editingTurn: { turnCount: number; text: string; attachments: MessageAttachment[] } | null
  onStartEdit: (edit: { turnCount: number; text: string; attachments: MessageAttachment[] }) => void
  onCancelEdit: () => void
  onSubmitEdit: (turnCount: number, text: string, attachments: MessageAttachment[]) => Promise<void>
  onToggleFold: (turnId: string) => void
  onOpenDiff: (source: ReviewDiffSource) => void
  onOpenFile: (path: string) => void
  onOpenBackgroundWork: (item: BackgroundWorkItem) => void
  onPreviewImage: (src: string, alt: string) => void
  onCopyToComposer: (text: string) => void
  onForkFromResponse: (turnCount: number) => Promise<void>
}) {
  const { t } = useI18n()

  if (item.kind === 'turnFold') {
    const label = t(
      item.interrupted ? 'transcript.you_stopped_after' : 'transcript.worked_for',
      { duration: formatDuration(item.durationSeconds, t) },
    )
    return (
      <button
        type="button"
        onClick={() => onToggleFold(item.turnId)}
        {...stylex.props(styles.foldRow)}
      >
        <span {...stylex.props(styles.foldLine)} />
        <span {...stylex.props(styles.foldLabel)}>
          <span>{label}</span>
          <LauncherIcon name={item.expanded ? 'chevronDown' : 'chevronRight'} size="xs" />
        </span>
        <span {...stylex.props(styles.foldLine)} />
      </button>
    )
  }

  if (item.kind === 'changedFiles') {
    return (
      <ChangedFilesCard
        checkpoint={item.checkpoint}
        sessionId={session.id}
        turnId={item.turnId}
        turnCount={item.turnCount}
        onOpenDiff={onOpenDiff}
        onOpenFile={onOpenFile}
      />
    )
  }

  if (item.kind === 'activities') {
    return (
      <ActivityGroup
        activities={item.activities}
        backgroundWork={backgroundWork}
        onOpenFile={onOpenFile}
        onOpenBackgroundWork={onOpenBackgroundWork}
        onPreviewImage={onPreviewImage}
      />
    )
  }

  if (item.kind === 'message') {
    const rewindTurn = userMessageRewindTurnCount(session, item.message, turnRefSet)
    const turn = item.message.turn_id
      ? session.turns.find((candidate) => candidate.id === item.message.turn_id)
      : undefined
    const canFork =
      item.message.role === 'assistant' &&
      item.isFinalResponse &&
      item.turnCount !== null &&
      turn?.provider_turn_started === true &&
      supportsConversationFork(session.provider) &&
      (session.status === 'idle' || session.status === 'failed') &&
      session.provider_cursor?.provider === session.provider
    return (
      <MessageRow
        message={item.message}
        sessionId={session.id}
        turnCount={item.turnCount}
        footer={item.footer ?? null}
        canRewind={rewindTurn !== null}
        canFork={canFork}
        editing={
          editingTurn !== null &&
          item.message.role === 'user' &&
          item.turnCount === editingTurn.turnCount
            ? editingTurn
            : null
        }
        onStartEdit={onStartEdit}
        onCancelEdit={onCancelEdit}
        onSubmitEdit={onSubmitEdit}
        onPreviewImage={onPreviewImage}
        onCopyToComposer={onCopyToComposer}
        onForkFromResponse={onForkFromResponse}
      />
    )
  }

  return null
})

const MessageRow = memo(function MessageRow({
  message,
  sessionId,
  turnCount,
  footer,
  canRewind,
  canFork,
  editing,
  onStartEdit,
  onCancelEdit,
  onSubmitEdit,
  onPreviewImage,
  onCopyToComposer,
  onForkFromResponse,
}: {
  message: Message
  sessionId: string
  turnCount: number | null
  footer: { content: string; timestamp: number } | null
  canRewind: boolean
  canFork: boolean
  editing: { turnCount: number; text: string; attachments: MessageAttachment[] } | null
  onStartEdit: (edit: { turnCount: number; text: string; attachments: MessageAttachment[] }) => void
  onCancelEdit: () => void
  onSubmitEdit: (turnCount: number, text: string, attachments: MessageAttachment[]) => Promise<void>
  onPreviewImage: (src: string, alt: string) => void
  onCopyToComposer: (text: string) => void
  onForkFromResponse: (turnCount: number) => Promise<void>
}) {
  const { t, locale } = useI18n()
  const { copied, copyText } = useCopyFeedback()
  const [hovered, setHovered] = useState(false)
  const [draftState, setDraftState] = useState<{ turnCount: number; text: string } | null>(null)
  const draft = editing
    ? draftState?.turnCount === editing.turnCount
      ? draftState.text
      : editing.text
    : ''
  const setDraft = (next: string) => {
    if (editing) setDraftState({ turnCount: editing.turnCount, text: next })
  }
  const text = message.display_content ?? message.content

  if (message.role === 'system') {
    return (
      <div {...stylex.props(styles.systemRow)}>
        <span {...stylex.props(styles.systemPill)}>{text}</span>
      </div>
    )
  }

  const [renderNow] = useState(() => new Date())
  const timeStr = formatMessageTime(
    footer?.timestamp ?? message.created_at,
    renderNow,
    locale,
  )
  const copyValue = footer?.content || text
  const extractedCode = message.role === 'assistant' ? fencedCode(copyValue) : null

  const contextSections: ActionMenuSection[] = [
    {
      items: [
        {
          id: 'copy-msg',
          label: t('actions.copy_message'),
          icon: 'copy',
          onSelect: () => void copyText(copyValue),
        },
        ...(extractedCode
          ? [
              {
                id: 'copy-code',
                label: t('common.copy_code'),
                icon: 'code' as LauncherIconName,
                onSelect: () => void copyText(extractedCode),
              },
            ]
          : []),
        ...(message.role === 'user' && !canRewind
          ? [
              {
                id: 'copy-composer',
                label: t('actions.copy_to_composer'),
                icon: 'compose' as LauncherIconName,
                onSelect: () => onCopyToComposer(text),
              },
            ]
          : []),
        ...(message.role === 'user' && turnCount !== null && canRewind
          ? [
              {
                id: 'rewind',
                label: t('transcript.rewind_here'),
                icon: 'rewind' as LauncherIconName,
                onSelect: () =>
                  onStartEdit({
                    turnCount,
                    text,
                    attachments: message.attachments ?? [],
                  }),
              },
            ]
          : []),
        ...(canFork && turnCount !== null
          ? [
              {
                id: 'fork',
                label: t('transcript.fork_task'),
                icon: 'fork' as LauncherIconName,
                onSelect: () => void onForkFromResponse(turnCount),
              },
            ]
          : []),
      ],
    },
  ]

  if (message.role === 'user') {
    if (editing) {
      const canSendEdit = Boolean(draft.trim() || editing.attachments.length > 0)
      const handleEditKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
        if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
          e.preventDefault()
          if (canSendEdit) void onSubmitEdit(editing.turnCount, draft, editing.attachments)
        } else if (e.key === 'Escape') {
          e.preventDefault()
          onCancelEdit()
        }
      }
      return (
        <div {...stylex.props(styles.userCol)}>
          <div {...stylex.props(styles.editBubble)}>
            <TextArea
              rows={3}
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={handleEditKey}
              autoFocus
            />
            <div {...stylex.props(styles.editActions)}>
              <Button variant="ghost" size="sm" onClick={onCancelEdit}>
                {t('actions.cancel')}
              </Button>
              <Button
                variant="primary"
                size="sm"
                disabled={!canSendEdit}
                onClick={() => void onSubmitEdit(editing.turnCount, draft, editing.attachments)}
              >
                {t('actions.send')}
              </Button>
            </div>
          </div>
        </div>
      )
    }

    return (
      <ContextMenuSurface sections={contextSections}>
        <div
          {...stylex.props(styles.userCol)}
          onMouseEnter={() => setHovered(true)}
          onMouseLeave={() => setHovered(false)}
        >
          {message.attachments?.length ? (
            <div {...stylex.props(styles.attachmentRow)}>
              {message.attachments.map((att, idx) => (
                <AttachmentThumb
                  key={`${att.path}-${idx}`}
                  attachment={att}
                  scopeKey={sessionId}
                  onPreview={onPreviewImage}
                />
              ))}
            </div>
          ) : null}
          {text ? (
            <div {...stylex.props(styles.userBubble)}>
              <MarkdownView content={text} variant="user" />
            </div>
          ) : null}
          <div
            {...stylex.props(styles.footer, styles.footerRight, hovered && styles.footerVisible)}
          >
            <span {...stylex.props(styles.timestamp)}>{timeStr}</span>
            <IconButton
              icon={copied ? 'check' : 'copy'}
              size="sm"
              aria-label={t('actions.copy')}
              onClick={() => void copyText(text)}
            />
            {turnCount !== null && canRewind ? (
              <IconButton
                icon="rewind"
                size="sm"
                aria-label={t('transcript.rewind_here')}
                onClick={() =>
                  onStartEdit({
                    turnCount,
                    text,
                    attachments: message.attachments ?? [],
                  })
                }
              />
            ) : null}
          </div>
        </div>
      </ContextMenuSurface>
    )
  }

  return (
    <ContextMenuSurface sections={contextSections}>
      <div
        {...stylex.props(styles.assistantCol)}
        onMouseEnter={() => setHovered(true)}
        onMouseLeave={() => setHovered(false)}
      >
        <MarkdownView content={text} streaming={message.streaming} variant="body" />
        {footer ? (
          <div {...stylex.props(styles.footer, hovered && styles.footerVisible)}>
            <IconButton
              icon={copied ? 'check' : 'copy'}
              size="sm"
              aria-label={t('actions.copy')}
              onClick={() => void copyText(copyValue)}
            />
            {canFork && turnCount !== null ? (
              <IconButton
                icon="fork"
                size="sm"
                aria-label={t('transcript.fork_task')}
                onClick={() => void onForkFromResponse(turnCount)}
              />
            ) : null}
            <span {...stylex.props(styles.timestamp)}>{timeStr}</span>
          </div>
        ) : null}
      </div>
    </ContextMenuSurface>
  )
})

function AttachmentThumb({
  attachment,
  scopeKey,
  onPreview,
}: {
  attachment: MessageAttachment
  scopeKey: string
  onPreview: (src: string, alt: string) => void
}) {
  const { client } = useDaemon()
  const isImage = attachment.is_image
  const cacheKey = attachmentCacheKey(scopeKey, attachment)
  const [src, setSrc] = useState<string | null>(() => getCachedImageUrl(cacheKey) ?? null)

  useEffect(() => {
    if (!isImage || !client || src) return
    let mounted = true
    void fetchCachedAttachmentImage(client, attachment, scopeKey).then((url) => {
      if (mounted && url) setSrc(url)
    })
    return () => {
      mounted = false
    }
  }, [isImage, client, attachment, scopeKey, src])

  if (isImage && src) {
    return (
      <button
        type="button"
        onClick={() => onPreview(src, attachment.name)}
        {...stylex.props(styles.attachmentTile)}
      >
        <img src={src} alt={attachment.name} {...stylex.props(styles.attachmentImg)} />
      </button>
    )
  }

  return (
    <div {...stylex.props(styles.attachmentTile)} title={attachment.path}>
      <FileTypeIcon path={attachment.name} size="lg" />
      <span {...stylex.props(styles.attachmentName)}>{attachment.name}</span>
    </div>
  )
}

const ActivityGroup = memo(function ActivityGroup({
  activities,
  backgroundWork,
  onOpenFile,
  onOpenBackgroundWork,
  onPreviewImage,
}: {
  activities: ActivityItem[]
  backgroundWork: BackgroundWorkItem[]
  onOpenFile: (path: string) => void
  onOpenBackgroundWork: (item: BackgroundWorkItem) => void
  onPreviewImage: (src: string, alt: string) => void
}) {
  const { t } = useI18n()
  const hasLive = activities.some((a) => !a.complete)
  const [userExpanded, setUserExpanded] = useState<boolean | null>(null)
  const expanded = userExpanded ?? hasLive

  const summary = useMemo(
    () => activityHeaderTitle(activities, hasLive, t),
    [activities, hasLive, t],
  )

  return (
    <div {...stylex.props(styles.activityWrap)}>
      <button
        type="button"
        onClick={() => setUserExpanded((prev) => !(prev ?? hasLive))}
        {...stylex.props(styles.activityClusterBtn)}
      >
        {hasLive ? <PulseDot /> : null}
        <span>{summary}</span>
        <LauncherIcon name={expanded ? 'chevronDown' : 'chevronRight'} size="xs" />
      </button>
      {expanded ? (
        <div {...stylex.props(styles.activityTree)}>
          {activities.map((activity) => {
            const bgItem =
              backgroundWork.find(
                (w) =>
                  (activity.source_id && w.originActivityId === activity.source_id) ||
                  w.originActivityId === activity.id,
              ) ?? null
            return (
              <ActivityRow
                key={activity.id}
                activity={activity}
                backgroundItem={bgItem}
                onOpenFile={onOpenFile}
                onOpenBackgroundWork={onOpenBackgroundWork}
                onPreviewImage={onPreviewImage}
              />
            )
          })}
        </div>
      ) : null}
    </div>
  )
})

const ActivityRow = memo(function ActivityRow({
  activity,
  backgroundItem,
  onOpenFile,
  onOpenBackgroundWork,
  onPreviewImage,
}: {
  activity: ActivityItem
  backgroundItem: BackgroundWorkItem | null
  onOpenFile: (path: string) => void
  onOpenBackgroundWork: (item: BackgroundWorkItem) => void
  onPreviewImage: (src: string, alt: string) => void
}) {
  const defaultOpen = !activity.complete && activity.kind === 'reasoning'
  const [userOpen, setUserOpen] = useState<boolean | null>(null)
  const open = userOpen ?? defaultOpen
  const { copyText } = useCopyFeedback()

  const { t } = useI18n()
  const icon: LauncherIconName =
    activity.kind === 'command'
      ? 'terminal'
      : activity.kind === 'fileChange'
        ? 'fileDiff'
        : activity.kind === 'fileRead'
          ? 'file'
          : activity.kind === 'fileSearch' || activity.kind === 'search'
            ? 'search'
            : activity.kind === 'fileList'
              ? 'folder'
              : activity.kind === 'reasoning'
                ? 'sparkle'
                : 'wrench'

  const disclosureSections = useMemo(
    () => activityDisclosureSections(activity, t),
    [activity, t],
  )
  const hideRawForSuccessfulDiff = Boolean(
    activity.kind === 'fileChange' && activity.file_changes?.length && !activity.failed,
  )
  const visibleSections = hideRawForSuccessfulDiff ? [] : disclosureSections

  const hasBody = Boolean(
    activity.reasoning?.content ||
      visibleSections.length > 0 ||
      activity.file_changes?.length ||
      activity.image_urls?.length,
  )

  const diffTotals = useMemo(() => activityFileChangeStats(activity), [activity])

  const title = activity.reasoning
    ? reasoningTitle(activity, t)
    : activityDisplayTitle(activity, t)
  const detail = activityRowDetail(activity, t)
  const showDetail = Boolean(detail && detail !== title)

  return (
    <div {...stylex.props(styles.activityCard)}>
      <div style={{ display: 'flex', alignItems: 'center', width: '100%' }}>
        <button
          type="button"
          disabled={!hasBody}
          onClick={() => hasBody && setUserOpen((prev) => !(prev ?? defaultOpen))}
          {...stylex.props(styles.activityCardHead)}
          style={{ flex: 1, minWidth: 0 }}
        >
          <LauncherIcon name={icon} size="xs" />
          <span {...stylex.props(styles.activityTitle)}>{title}</span>
          {showDetail ? <span {...stylex.props(styles.activityDetail)}>{detail}</span> : null}
          {diffTotals && diffTotals.additions > 0 ? (
            <span {...stylex.props(styles.statAdd)}>+{diffTotals.additions}</span>
          ) : null}
          {diffTotals && diffTotals.deletions > 0 ? (
            <span {...stylex.props(styles.statDel)}>-{diffTotals.deletions}</span>
          ) : null}
          {activity.failed ? (
            <LauncherIcon name="x" size="xs" />
          ) : !activity.complete ? (
            <PulseDot />
          ) : hasBody ? (
            <LauncherIcon name={open ? 'chevronDown' : 'chevronRight'} size="xs" />
          ) : null}
        </button>
        {backgroundItem ? (
          <button
            type="button"
            onClick={() => onOpenBackgroundWork(backgroundItem)}
            {...stylex.props(styles.bgPill)}
            style={{ marginRight: 8 }}
          >
            {t(backgroundStatusKey(backgroundItem.status))}
          </button>
        ) : null}
      </div>

      {open && hasBody ? (
        <div {...stylex.props(styles.activityBody)}>
          {activity.reasoning?.content ? (
            <div {...stylex.props(styles.reasoningScroll)}>
              <MarkdownView
                content={activity.reasoning.content}
                streaming={!activity.complete}
                variant="compact"
              />
            </div>
          ) : null}

          {activity.file_changes?.length ? (
            activity.file_changes.map((fc, idx) => (
              <InlineFileDiff key={`${fc.path}-${idx}`} change={fc} onOpenFile={onOpenFile} />
            ))
          ) : null}

          {visibleSections.map((section, idx) => (
            <div key={`${section.kind}-${idx}`}>
              {section.label ? (
                <div {...stylex.props(styles.sectionLabelRow)}>
                  <span {...stylex.props(styles.sectionLabel)}>{section.label}</span>
                  {section.content ? (
                    <IconButton
                      icon="copy"
                      size="xs"
                      aria-label={t('actions.copy')}
                      onClick={() => void copyText(section.content)}
                    />
                  ) : null}
                </div>
              ) : null}
              {section.content ? (
                <pre {...stylex.props(styles.monoBox)}>{section.content}</pre>
              ) : null}
            </div>
          ))}

          {activity.image_urls?.length ? (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
              {activity.image_urls.map((url, idx) => (
                <ActivityImage
                  key={idx}
                  url={url}
                  alt={`Tool output ${idx + 1}`}
                  onPreview={onPreviewImage}
                />
              ))}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  )
})

function ActivityImage({
  url,
  alt,
  onPreview,
}: {
  url: string
  alt: string
  onPreview: (src: string, alt: string) => void
}) {
  const { client } = useDaemon()
  const needsDaemon =
    url.startsWith('launcher-blob:') || url.startsWith('blob://') || url.startsWith('attachment://')
  const [src, setSrc] = useState<string | null>(() =>
    needsDaemon ? (getCachedImageUrl(`activity:${url}`) ?? null) : url,
  )

  useEffect(() => {
    if (!needsDaemon || !client || src) return
    let active = true
    void fetchCachedActivityImage(client, url).then((resolved) => {
      if (active && resolved) setSrc(resolved)
    })
    return () => {
      active = false
    }
  }, [needsDaemon, client, url, src])

  if (!src) return null
  return (
    <img
      src={src}
      alt={alt}
      style={{ maxWidth: 300, maxHeight: 200, borderRadius: 6, cursor: 'zoom-in' }}
      onClick={() => onPreview(src, alt)}
    />
  )
}

function InlineFileDiff({
  change,
  onOpenFile,
}: {
  change: ActivityFileChange
  onOpenFile: (path: string) => void
}) {
  const lines = useMemo(() => (change.diff ?? '').split('\n'), [change.diff])
  return (
    <div {...stylex.props(styles.diffFileCard)}>
      <div {...stylex.props(styles.diffFileHead)}>
        <button
          type="button"
          onClick={() => onOpenFile(change.path)}
          style={{
            display: 'inline-flex',
            alignItems: 'center',
            gap: 6,
            minWidth: 0,
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            cursor: 'pointer',
          }}
        >
          <FileTypeIcon path={change.path} size="xs" />
          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>{change.path}</span>
        </button>
        <span style={{ display: 'inline-flex', gap: 6, flexShrink: 0 }}>
          {(change.additions ?? 0) > 0 ? (
            <span {...stylex.props(styles.statAdd)}>+{change.additions}</span>
          ) : null}
          {(change.deletions ?? 0) > 0 ? (
            <span {...stylex.props(styles.statDel)}>-{change.deletions}</span>
          ) : null}
        </span>
      </div>
      {change.diff ? (
        <div {...stylex.props(styles.diffBody)}>
          {lines.map((line, idx) => {
            const isMeta = line.startsWith('@@') || line.startsWith('+++') || line.startsWith('---')
            const isAdd = !isMeta && line.startsWith('+')
            const isDel = !isMeta && line.startsWith('-')
            return (
              <div
                key={idx}
                {...stylex.props(
                  styles.diffLine,
                  isMeta && styles.diffMeta,
                  isAdd && styles.diffAdd,
                  isDel && styles.diffDel,
                )}
              >
                {line || ' '}
              </div>
            )
          })}
        </div>
      ) : null}
    </div>
  )
}

function ChangedFilesCard({
  checkpoint,
  sessionId,
  turnId,
  turnCount,
  onOpenDiff,
  onOpenFile,
}: {
  checkpoint: Checkpoint
  sessionId: string
  turnId: string
  turnCount: number
  onOpenDiff: (source: ReviewDiffSource) => void
  onOpenFile: (path: string) => void
}) {
  const { t } = useI18n()
  const [expanded, setExpanded] = useState(false)
  const rawFiles = checkpoint.files
  const files = rawFiles ?? []
  const visible = expanded ? files.slice(0, 12) : files.slice(0, 3)
  const totals = useMemo(() => {
    let added = 0
    let removed = 0
    for (const f of rawFiles ?? []) {
      added += f.additions
      removed += f.deletions
    }
    return { added, removed }
  }, [rawFiles])

  if (files.length === 0) return null

  return (
    <div {...stylex.props(styles.changedCard)}>
      <div {...stylex.props(styles.changedHead)}>
        <div {...stylex.props(styles.changedHeadLeft)}>
          <span {...stylex.props(styles.changedIconBox)}>
            <LauncherIcon name="fileDiff" size="md" />
          </span>
          <div>
            <div {...stylex.props(styles.changedTitle)}>
              {t('transcript.changed_files', { count: files.length })}
            </div>
            <div style={{ display: 'inline-flex', gap: 6 }}>
              {totals.added > 0 ? (
                <span {...stylex.props(styles.statAdd)}>+{totals.added}</span>
              ) : null}
              {totals.removed > 0 ? (
                <span {...stylex.props(styles.statDel)}>-{totals.removed}</span>
              ) : null}
            </div>
          </div>
        </div>
        <Button
          variant="secondary"
          size="sm"
          onClick={() =>
            onOpenDiff({
              lastTurn: {
                session_id: sessionId,
                turn_id: turnId,
                turn_count: turnCount,
              },
            })
          }
        >
          {t('transcript.review_changes')}
        </Button>
      </div>

      {visible.map((file) => (
        <button
          key={file.path}
          type="button"
          onClick={() => onOpenFile(file.path)}
          {...stylex.props(styles.changedFileRow)}
        >
          <FileTypeIcon path={file.path} size="xs" />
          <span {...stylex.props(styles.changedFilePath)}>{file.path}</span>
          {file.additions > 0 ? (
            <span {...stylex.props(styles.statAdd)}>+{file.additions}</span>
          ) : null}
          {file.deletions > 0 ? (
            <span {...stylex.props(styles.statDel)}>-{file.deletions}</span>
          ) : null}
        </button>
      ))}

      {files.length > 3 ? (
        <button
          type="button"
          onClick={() => setExpanded((prev) => !prev)}
          {...stylex.props(styles.changedToggle)}
        >
          <span>
            {expanded
              ? t('actions.show_less')
              : t('transcript.show_more_files', { count: files.length - 3 })}
          </span>
          <LauncherIcon name={expanded ? 'chevronUp' : 'chevronDown'} size="xs" />
        </button>
      ) : null}
    </div>
  )
}
