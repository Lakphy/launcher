import * as stylex from '@stylexjs/stylex'
import { useRef, useState, type KeyboardEvent, type PointerEvent } from 'react'
import { colors, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  strip: {
    position: 'relative',
    width: 6,
    flexShrink: 0,
    cursor: 'col-resize',
    userSelect: 'none',
    touchAction: 'none',
    display: 'flex',
    alignItems: 'stretch',
    justifyContent: 'center',
    outline: {
      default: 'none',
      ':focus-visible': `2px solid ${colors.inputBorderFocus}`,
    },
    outlineOffset: -2,
    zIndex: 10,
  },
  floatingStrip: {
    marginTop: 36,
    marginBottom: 4,
    marginInline: -1,
  },
  indicator: {
    width: 2,
    borderRadius: radii.full,
    backgroundColor: 'transparent',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  floatingIndicator: {
    marginBlock: 14,
  },
  active: {
    backgroundColor: colors.resizeHandle,
  },
})

export function PanelResizeHandle({
  side,
  value,
  min,
  max,
  floating = true,
  label,
  onChange,
}: {
  side: 'left' | 'right'
  value: number
  min: number
  max: number
  floating?: boolean
  label: string
  onChange: (next: number) => void
}) {
  const [dragging, setDragging] = useState(false)
  const [hovered, setHovered] = useState(false)
  const originRef = useRef<{ x: number; startWidth: number } | null>(null)

  function clamp(next: number) {
    return Math.round(Math.max(min, Math.min(max, next)))
  }

  function onPointerDown(event: PointerEvent<HTMLDivElement>) {
    if (event.button !== 0) return
    event.preventDefault()
    event.currentTarget.setPointerCapture(event.pointerId)
    originRef.current = { x: event.clientX, startWidth: value }
    setDragging(true)
  }

  function onPointerMove(event: PointerEvent<HTMLDivElement>) {
    if (!originRef.current) return
    const delta = event.clientX - originRef.current.x
    const signed = side === 'left' ? delta : -delta
    onChange(clamp(originRef.current.startWidth + signed))
  }

  function endDrag(event: PointerEvent<HTMLDivElement>) {
    if (!originRef.current) return
    originRef.current = null
    setDragging(false)
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const step = event.shiftKey ? 32 : 12
    const sign = side === 'left' ? 1 : -1
    if (event.key === 'ArrowRight') {
      event.preventDefault()
      onChange(clamp(value + step * sign))
    } else if (event.key === 'ArrowLeft') {
      event.preventDefault()
      onChange(clamp(value - step * sign))
    } else if (event.key === 'Home') {
      event.preventDefault()
      onChange(min)
    } else if (event.key === 'End') {
      event.preventDefault()
      onChange(max)
    }
  }

  return (
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={Math.round(value)}
      tabIndex={0}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
      onPointerEnter={() => setHovered(true)}
      onPointerLeave={() => setHovered(false)}
      onKeyDown={onKeyDown}
      {...stylex.props(styles.strip, floating && styles.floatingStrip)}
    >
      <div
        {...stylex.props(
          styles.indicator,
          floating && styles.floatingIndicator,
          (dragging || hovered) && styles.active,
        )}
      />
    </div>
  )
}
