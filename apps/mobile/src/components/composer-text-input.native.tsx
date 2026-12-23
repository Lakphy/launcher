import PasteInput from '@mattermost/react-native-paste-input';
import { Text, TextInput } from 'react-native';

import type { ComposerTextInputProps } from './composer-text-input.types';

export function ComposerTextInput({
  inputRef,
  pathTags,
  onOpenPath,
  onPasteError,
  onPasteFiles,
  ...props
}: ComposerTextInputProps) {
  // Native attributed ranges retain the system keyboard, marked text and
  // accessibility selection. Editing is mapped back to whole tags by the hook.
  if (pathTags?.length && props.value != null) {
    const text = props.value;
    const children = [];
    let cursor = 0;
    for (const item of pathTags) {
      if (!item.tag) continue;
      const { id, start, end } = item.tag;
      children.push(text.slice(cursor, start));
      children.push(
        <Text key={id} accessibilityRole="button" accessibilityLabel={item.path || 'Upload pending'}
          onPress={() => onOpenPath?.(item)}
          style={{ backgroundColor: 'rgba(91,135,220,0.2)', fontWeight: '600' }}>
          {text.slice(start, end)}
        </Text>,
      );
      cursor = end;
    }
    children.push(text.slice(cursor));
    props.value = undefined;
    props.children = <Text>{children}</Text>;
  }
  if (!onPasteFiles) return <TextInput ref={inputRef} {...props} />;

  return (
    <PasteInput
      ref={inputRef}
      {...props}
      disableCopyPaste={false}
      onPaste={(error, files) => {
        if (error) {
          onPasteError?.(error);
          return;
        }
        if (files.some((file) => !file.uri)) {
          onPasteError?.('Unable to read this paste. Images must be smaller than 32 MB.');
          return;
        }
        if (files.length) {
          onPasteFiles(files.map((file) => ({
            uri: file.uri,
            base64: file.uri.startsWith('data:') ? file.uri : undefined,
            name: file.fileName,
            mimeType: file.type,
            size: file.fileSize >= 0 ? file.fileSize : undefined,
          })));
        }
      }}
    />
  );
}
