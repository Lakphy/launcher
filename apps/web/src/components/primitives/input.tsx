import * as stylex from '@stylexjs/stylex'
import type { InputHTMLAttributes, ReactNode, Ref, TextareaHTMLAttributes } from 'react'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, type LauncherIconName } from '../launcher-icon'

const styles = stylex.create({
  wrapper: {
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    height: 28,
    paddingInline: 8,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.border,
      ':hover': colors.borderStrong,
      ':focus-within': colors.inputBorderFocus,
    },
    backgroundColor: colors.composer,
    transitionProperty: 'border-color',
    transitionDuration: '100ms',
    minWidth: 0,
  },
  compact: {
    height: 24,
    paddingInline: 6,
  },
  large: {
    height: 34,
    paddingInline: 10,
  },
  invalid: {
    borderColor: colors.danger,
  },
  icon: {
    color: colors.textTertiary,
    flexShrink: 0,
  },
  input: {
    flex: 1,
    minWidth: 0,
    width: '100%',
    height: '100%',
    borderWidth: 0,
    backgroundColor: 'transparent',
    color: colors.text,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    outline: 'none',
    '::placeholder': {
      color: colors.textGhost,
    },
  },
  mono: {
    fontFamily: fonts.mono,
    fontSize: fonts.subhead,
  },
  textarea: {
    width: '100%',
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.border,
      ':hover': colors.borderStrong,
      ':focus': colors.inputBorderFocus,
    },
    backgroundColor: colors.composer,
    color: colors.text,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    paddingBlock: 8,
    paddingInline: 10,
    resize: 'vertical',
    outline: 'none',
    transitionProperty: 'border-color',
    transitionDuration: '100ms',
    '::placeholder': {
      color: colors.textGhost,
    },
  },
})

export interface TextFieldProps
  extends Omit<InputHTMLAttributes<HTMLInputElement>, 'className' | 'style' | 'size'> {
  size?: 'compact' | 'md' | 'lg'
  leadingIcon?: LauncherIconName
  trailing?: ReactNode
  invalid?: boolean
  mono?: boolean
  xstyle?: stylex.StyleXStyles
  ref?: Ref<HTMLInputElement>
}

export function TextField({
  size = 'md',
  leadingIcon,
  trailing,
  invalid = false,
  mono = false,
  xstyle,
  ref,
  ...rest
}: TextFieldProps) {
  return (
    <div
      {...stylex.props(
        styles.wrapper,
        size === 'compact' && styles.compact,
        size === 'lg' && styles.large,
        invalid && styles.invalid,
        xstyle,
      )}
    >
      {leadingIcon ? <LauncherIcon name={leadingIcon} size="sm" xstyle={styles.icon} /> : null}
      <input
        ref={ref}
        {...stylex.props(styles.input, mono && styles.mono)}
        {...rest}
      />
      {trailing}
    </div>
  )
}

export interface TextAreaProps
  extends Omit<TextareaHTMLAttributes<HTMLTextAreaElement>, 'className' | 'style'> {
  mono?: boolean
  xstyle?: stylex.StyleXStyles
  ref?: Ref<HTMLTextAreaElement>
}

export function TextArea({ mono = false, xstyle, ref, ...rest }: TextAreaProps) {
  return (
    <textarea
      ref={ref}
      {...stylex.props(styles.textarea, mono && styles.mono, xstyle)}
      {...rest}
    />
  )
}
