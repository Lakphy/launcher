import * as stylex from '@stylexjs/stylex'
import {
  Dialog,
  DialogBackdrop,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from '@ui-sdk/react/dialog'
import type { ReactNode } from 'react'
import { colors, fonts, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  backdrop: {
    position: 'fixed',
    inset: 0,
    backgroundColor: colors.scrimModal,
  },
  backdropMedia: {
    backgroundColor: colors.scrimMedia,
  },
  content: {
    position: 'fixed',
    inset: 0,
    margin: 'auto',
    height: 'fit-content',
    maxHeight: 'calc(100dvh - 32px)',
    width: 'min(420px, calc(100vw - 24px))',
    display: 'flex',
    flexDirection: 'column',
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    color: colors.text,
    overflow: 'hidden',
    outline: 'none',
  },
  wide: {
    width: 'min(560px, calc(100vw - 24px))',
  },
  xl: {
    width: 'min(680px, calc(100vw - 24px))',
  },
  mediaContent: {
    position: 'fixed',
    inset: 0,
    margin: 'auto',
    width: '100vw',
    height: '100dvh',
    maxHeight: '100dvh',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    justifyContent: 'center',
    padding: 36,
    borderWidth: 0,
    borderRadius: 0,
    backgroundColor: 'transparent',
    outline: 'none',
  },
  title: {
    margin: 0,
    fontSize: fonts.title,
    lineHeight: fonts.titleLine,
    fontWeight: 600,
    color: colors.text,
  },
  description: {
    margin: 0,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
})

export function ModalDialog({
  open,
  onOpenChange,
  size = 'md',
  media = false,
  xstyle,
  children,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  size?: 'md' | 'wide' | 'xl'
  media?: boolean
  xstyle?: stylex.StyleXStyles
  children: ReactNode
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogBackdrop {...stylex.props(styles.backdrop, media && styles.backdropMedia)} />
      <DialogContent
        {...stylex.props(
          media ? styles.mediaContent : styles.content,
          !media && size === 'wide' && styles.wide,
          !media && size === 'xl' && styles.xl,
          xstyle,
        )}
      >
        {children}
      </DialogContent>
    </Dialog>
  )
}

export function ModalTitle({
  children,
  xstyle,
}: {
  children: ReactNode
  xstyle?: stylex.StyleXStyles
}) {
  return <DialogTitle {...stylex.props(styles.title, xstyle)}>{children}</DialogTitle>
}

export function ModalDescription({
  children,
  xstyle,
}: {
  children: ReactNode
  xstyle?: stylex.StyleXStyles
}) {
  return (
    <DialogDescription {...stylex.props(styles.description, xstyle)}>{children}</DialogDescription>
  )
}

export { DialogClose as ModalClose }
