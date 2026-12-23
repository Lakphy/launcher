// Host paths must retain their original separators and parent components until
// the daemon resolves them relative to the originating workspace.
export { parseHostLink as transcriptLinkRoute, type HostLink as TranscriptLinkRoute } from '@launcher/client'
