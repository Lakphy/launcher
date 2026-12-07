import * as stylex from '@stylexjs/stylex'
import { Checkbox, CheckboxIndicator } from '@ui-sdk/react/checkbox'
import { colors, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from '../launcher-icon'

const styles = stylex.create({
  box: {
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    width: 16,
    height: 16,
    borderRadius: radii.xs,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.borderStrong,
      ':hover': colors.accent,
    },
    backgroundColor: colors.composer,
    color: colors.onInverse,
    flexShrink: 0,
    cursor: 'pointer',
    outline: 'none',
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '140ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.92)',
    },
    ':focus-visible': {
      borderColor: colors.accent,
      boxShadow: `0 0 0 2px ${colors.overlayStrong}`,
    },
    ':disabled': {
      opacity: 0.45,
      cursor: 'not-allowed',
      transform: 'none',
    },
  },
  checked: {
    borderColor: colors.accent,
    backgroundColor: colors.accent,
  },
})

export function CheckBox({
  checked,
  onCheckedChange,
  disabled,
  'aria-label': ariaLabel,
}: {
  checked: boolean
  onCheckedChange: (checked: boolean) => void
  disabled?: boolean
  'aria-label'?: string
}) {
  return (
    <Checkbox
      checked={checked}
      onCheckedChange={(next) => onCheckedChange(next === true)}
      disabled={disabled}
      aria-label={ariaLabel}
      {...stylex.props(styles.box, checked && styles.checked)}
    >
      <CheckboxIndicator>
        <LauncherIcon name="check" size="xs" />
      </CheckboxIndicator>
    </Checkbox>
  )
}
