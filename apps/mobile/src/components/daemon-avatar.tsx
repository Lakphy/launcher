import { StyleSheet, View } from 'react-native';

import { Radius } from '@/constants/theme';
import { AppSymbol } from '@/components/app-symbol';
import { useTheme } from '@/hooks/use-theme';

export function DaemonAvatar({ size = 42 }: { size?: number }) {
  const theme = useTheme();
  return (
    <View
      accessibilityElementsHidden
      style={[
        styles.avatar,
        {
          width: size,
          height: size,
          borderRadius: Math.min(Radius.medium, size / 3.5),
          backgroundColor: theme.accentSoft,
        },
      ]}>
      <AppSymbol
        name={{ ios: 'server.rack', android: 'dns', web: 'dns' }}
        size={Math.round(size * 0.5)}
        tintColor={theme.accent}
      />
    </View>
  );
}

const styles = StyleSheet.create({
  avatar: {
    alignItems: 'center',
    justifyContent: 'center',
  },
});
