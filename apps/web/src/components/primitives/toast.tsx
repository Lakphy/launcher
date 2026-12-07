import * as stylex from '@stylexjs/stylex'
import {
  Toast,
  ToastAction,
  ToastClose,
  ToastDescription,
  ToastRegion,
  ToastTitle,
} from '@ui-sdk/react/toast'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from '../launcher-icon'

const styles = stylex.create({
  region: {
    position: 'fixed',
    top: 44,
    left: '50%',
    transform: 'translateX(-50%)',
    zIndex: 100,
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: 6,
    pointerEvents: 'none',
    maxWidth: 'calc(100vw - 24px)',
  },
  toast: {
    pointerEvents: 'auto',
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    minWidth: 220,
    maxWidth: 560,
    paddingBlock: 8,
    paddingInline: 12,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    color: colors.text,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    userSelect: 'text',
  },
  iconError: {
    color: colors.danger,
  },
  iconSuccess: {
    color: colors.success,
  },
  body: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  title: {
    fontWeight: 500,
    color: colors.text,
    wordBreak: 'break-word',
  },
  description: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  action: {
    height: 24,
    paddingInline: 8,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
    },
    color: colors.text,
    fontSize: fonts.subhead,
    fontWeight: 500,
    cursor: 'pointer',
    transitionProperty: 'background-color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.97)',
    },
  },
  close: {
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    width: 20,
    height: 20,
    borderRadius: radii.xs,
    color: {
      default: colors.textTertiary,
      ':hover': colors.text,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    flexShrink: 0,
    transitionProperty: 'background-color, color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.92)',
    },
  },
})

export function LauncherToastRegion() {
  return (
    <ToastRegion {...stylex.props(styles.region)}>
      {(item) => (
        <Toast {...stylex.props(styles.toast)}>
          {item.type === 'error' ? (
            <LauncherIcon name="alert" size="sm" xstyle={styles.iconError} />
          ) : item.type === 'success' ? (
            <LauncherIcon name="check" size="sm" xstyle={styles.iconSuccess} />
          ) : item.type === 'loading' ? (
            <LauncherIcon name="loaderCircle" size="sm" spin />
          ) : null}
          <div {...stylex.props(styles.body)}>
            <ToastTitle {...stylex.props(styles.title)} />
            {item.description ? (
              <ToastDescription {...stylex.props(styles.description)} />
            ) : null}
          </div>
          {item.action ? <ToastAction {...stylex.props(styles.action)} /> : null}
          <ToastClose aria-label="Dismiss" {...stylex.props(styles.close)}>
            <LauncherIcon name="x" size="xs" />
          </ToastClose>
        </Toast>
      )}
    </ToastRegion>
  )
}
