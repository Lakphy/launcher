import { useEffect, useRef } from 'react';

import type { RenameDialogProps } from './rename-dialog.types';

// Metro picks the native dialogs on iOS and Android. Web must not import SwiftUI.
export function RenameDialog({ visible, initialValue, onDismiss, onSubmit }: RenameDialogProps) {
  const open = useRef(false);
  useEffect(() => {
    if (!visible) {
      open.current = false;
      return;
    }
    if (open.current) return;
    open.current = true;
    const title = window.prompt('Rename task', initialValue);
    if (title === null) {
      onDismiss();
      return;
    }
    void onSubmit(title)
      .catch((cause) => {
        window.alert(cause instanceof Error ? cause.message : String(cause));
      })
      .finally(onDismiss);
  }, [visible, initialValue, onDismiss, onSubmit]);
  return null;
}
