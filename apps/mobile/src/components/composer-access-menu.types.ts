import type { ProviderKind, RuntimeMode } from '@launcher/client';

export interface ComposerAccessMenuProps {
  provider: ProviderKind;
  mode: RuntimeMode;
  onApply: (mode: RuntimeMode) => void;
}
