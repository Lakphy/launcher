import * as stylex from '@stylexjs/stylex'
import type { ButtonHTMLAttributes, ReactNode, Ref } from 'react'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, type LauncherIconName, type IconSize } from '../launcher-icon'

const styles = stylex.create({
  base: {
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 6,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    cursor: 'pointer',
    userSelect: 'none',
    whiteSpace: 'nowrap',
    flexShrink: 0,
    outline: 'none',
    transitionProperty: 'background-color, border-color, color, opacity, transform',
    transitionDuration: '130ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.975)',
    },
    ':focus-visible': {
      borderColor: colors.accent,
    },
  },
  disabled: {
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  sizeSm: {
    height: 24,
    paddingInline: 8,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
  },
  sizeMd: {
    height: 28,
    paddingInline: 10,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
  },
  sizeLg: {
    height: 34,
    paddingInline: 14,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
  },
  pill: {
    borderRadius: radii.full,
  },
  primary: {
    backgroundColor: {
      default: colors.inverse,
      ':hover': colors.inverse,
    },
    color: colors.onInverse,
    fontWeight: 600,
    opacity: {
      default: 1,
      ':hover': 0.9,
      ':active': 0.8,
    },
  },
  secondary: {
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    borderColor: colors.borderStrong,
    color: colors.text,
    fontWeight: 500,
  },
  ghost: {
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    color: {
      default: colors.textSecondary,
      ':hover': colors.text,
    },
    fontWeight: 400,
  },
  destructive: {
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    borderColor: colors.borderStrong,
    color: {
      default: colors.textSecondary,
      ':hover': colors.danger,
    },
    fontWeight: 500,
  },
  primaryDisabled: {
    backgroundColor: colors.inverse,
    color: colors.onInverse,
    fontWeight: 600,
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  secondaryDisabled: {
    backgroundColor: colors.surface,
    borderColor: colors.borderStrong,
    color: colors.text,
    fontWeight: 500,
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  ghostDisabled: {
    backgroundColor: 'transparent',
    color: colors.textSecondary,
    fontWeight: 400,
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  destructiveDisabled: {
    backgroundColor: colors.surface,
    borderColor: colors.borderStrong,
    color: colors.textSecondary,
    fontWeight: 500,
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  iconBase: {
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    color: {
      default: colors.textTertiary,
      ':hover': colors.text,
    },
    cursor: 'pointer',
    userSelect: 'none',
    flexShrink: 0,
    outline: 'none',
    transitionProperty: 'background-color, border-color, color, opacity, transform',
    transitionDuration: '130ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.94)',
    },
    ':focus-visible': {
      borderColor: colors.accent,
    },
  },
  iconDisabled: {
    backgroundColor: 'transparent',
    color: colors.textTertiary,
    opacity: 0.4,
    cursor: 'not-allowed',
    transform: 'none',
  },
  iconXs: { width: 20, height: 20, borderRadius: radii.xs },
  iconSm: { width: 24, height: 24 },
  iconMd: { width: 28, height: 28, color: colors.textSecondary },
  iconOutlined: {
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    borderColor: colors.borderStrong,
    color: colors.text,
  },
  iconActive: {
    backgroundColor: colors.overlayStrong,
    color: colors.text,
  },
  chip: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    height: 28,
    paddingInline: 6,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    color: {
      default: colors.textSecondary,
      ':hover': colors.text,
    },
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    cursor: 'pointer',
    userSelect: 'none',
    whiteSpace: 'nowrap',
    maxWidth: '100%',
    minWidth: 0,
    outline: 'none',
    transitionProperty: 'background-color, border-color, color, opacity, transform',
    transitionDuration: '130ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.98)',
    },
    ':focus-visible': {
      borderColor: colors.accent,
    },
  },
  chipDisabled: {
    backgroundColor: 'transparent',
    color: colors.textSecondary,
    opacity: 0.45,
    cursor: 'not-allowed',
    transform: 'none',
  },
  chipOutlined: {
    paddingInline: 10,
    borderColor: colors.borderStrong,
    backgroundColor: {
      default: colors.raised,
      ':hover': colors.overlay,
      ':active': colors.overlayStrong,
    },
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    color: colors.text,
  },
  chipActive: {
    backgroundColor: colors.overlayStrong,
    color: colors.text,
  },
})

export type ButtonVariant = 'primary' | 'secondary' | 'ghost' | 'destructive'
export type ButtonSize = 'sm' | 'md' | 'lg'

export interface ButtonProps extends Omit<ButtonHTMLAttributes<HTMLButtonElement>, 'className' | 'style'> {
  variant?: ButtonVariant
  size?: ButtonSize
  pill?: boolean
  xstyle?: stylex.StyleXStyles
  ref?: Ref<HTMLButtonElement>
  children?: ReactNode
}

export function Button({
  variant = 'secondary',
  size = 'md',
  pill = false,
  type = 'button',
  xstyle,
  ref,
  children,
  ...rest
}: ButtonProps) {
  const sizeStyle =
    size === 'sm' ? styles.sizeSm : size === 'lg' ? styles.sizeLg : styles.sizeMd
  const disabledVariantStyle =
    variant === 'primary'
      ? styles.primaryDisabled
      : variant === 'ghost'
        ? styles.ghostDisabled
        : variant === 'destructive'
          ? styles.destructiveDisabled
          : styles.secondaryDisabled
  return (
    <button
      ref={ref}
      type={type}
      {...stylex.props(
        styles.base,
        sizeStyle,
        rest.disabled ? disabledVariantStyle : styles[variant],
        rest.disabled && styles.disabled,
        pill && styles.pill,
        xstyle,
      )}
      {...rest}
    >
      {children}
    </button>
  )
}

export interface IconButtonProps
  extends Omit<ButtonHTMLAttributes<HTMLButtonElement>, 'className' | 'style'> {
  icon: LauncherIconName
  size?: 'xs' | 'sm' | 'md'
  iconSize?: IconSize
  outlined?: boolean
  active?: boolean
  spin?: boolean
  xstyle?: stylex.StyleXStyles
  ref?: Ref<HTMLButtonElement>
}

export function IconButton({
  icon,
  size = 'md',
  iconSize,
  outlined = false,
  active = false,
  spin = false,
  type = 'button',
  xstyle,
  ref,
  ...rest
}: IconButtonProps) {
  const resolvedIconSize: IconSize =
    iconSize ?? (size === 'xs' ? 'xs' : size === 'sm' ? 'sm' : 'md')
  const sizeStyle =
    size === 'xs' ? styles.iconXs : size === 'sm' ? styles.iconSm : styles.iconMd
  return (
    <button
      ref={ref}
      type={type}
      {...stylex.props(
        styles.iconBase,
        sizeStyle,
        outlined && styles.iconOutlined,
        active && styles.iconActive,
        rest.disabled && styles.iconDisabled,
        xstyle,
      )}
      {...rest}
    >
      <LauncherIcon name={icon} size={resolvedIconSize} spin={spin} />
    </button>
  )
}

export interface MenuChipProps
  extends Omit<ButtonHTMLAttributes<HTMLButtonElement>, 'className' | 'style'> {
  outlined?: boolean
  active?: boolean
  xstyle?: stylex.StyleXStyles
  ref?: Ref<HTMLButtonElement>
  children?: ReactNode
}

export function MenuChip({
  outlined = false,
  active = false,
  type = 'button',
  xstyle,
  ref,
  children,
  ...rest
}: MenuChipProps) {
  return (
    <button
      ref={ref}
      type={type}
      {...stylex.props(
        styles.chip,
        outlined && styles.chipOutlined,
        active && styles.chipActive,
        rest.disabled && styles.chipDisabled,
        xstyle,
      )}
      {...rest}
    >
      {children}
    </button>
  )
}
