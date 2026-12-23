import { hostReadScope, parseHostLink, publicImageUrl, resolveHostFile } from '@launcher/client';
import { useQuery } from '@tanstack/react-query';
import { createContext, useContext } from 'react';
import { Image, Text, type ImageProps } from 'react-native';

import { useDaemon } from '@/lib/daemon-context';

export type LinkInput = string | { path: string };
export const HostLinkContext = createContext<{ root?: string; open: (url: LinkInput, base?: string) => void }>({
  open: () => {},
});

export function HostImage({ url, hostPath, ...props }: Omit<ImageProps, 'source'> & { url: string; hostPath?: boolean }) {
  const { root } = useContext(HostLinkContext);
  const { client, activeProfile, phase } = useDaemon();
  const direct = hostPath ? null : /^data:image\/(png|jpe?g|gif|webp);base64,/i.test(url) ? url : publicImageUrl(url);
  const target = hostPath ? { kind: 'file' as const, path: url } : direct ? null : parseHostLink(url);
  const resource = useQuery({
    queryKey: ['daemon', activeProfile?.id, 'host-image', ...hostReadScope(client), root, hostPath, direct ? null : url],
    queryFn: async () => {
      if (!client || !root || target?.kind !== 'file') throw new Error('No image preview available');
      return (await resolveHostFile(client, root, target, true)).image_data_url;
    },
    enabled: Boolean(client && root && phase === 'connected' && target?.kind === 'file'),
    retry: false,
    staleTime: 60_000,
    gcTime: 0,
  });
  const uri = direct ?? (phase === 'connected' ? resource.data : null);
  if (!uri) return <Text>{resource.isFetching ? 'Loading image…' :
    resource.error?.message ?? 'Image unavailable in this workspace.'}</Text>;
  return <Image {...props} source={{ uri }} />;
}
