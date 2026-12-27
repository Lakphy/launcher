export {
  LauncherClient,
  LauncherConnectionError,
  LauncherRpcError,
  daemonUrl,
  type ConnectionStateListener,
  type EventListener,
  type RequestOptions,
  type LauncherClientOptions,
  type LauncherConnectionFailure,
  type LauncherConnectionState,
  type WebSocketLike,
} from "./client";
export * from "./generated";
import { PROVIDER_CAPABILITIES, type ProviderKind, type RuntimeMode } from "./generated";

export function supportsAccessMode(provider: ProviderKind, mode: RuntimeMode): boolean {
  return PROVIDER_CAPABILITIES[provider].accessModes.some((value) => value === mode);
}
export * from "./event-reducer";
export * from "./provider-turn";
export * from "./tool-output";
export * from "./background-work";
export * from "./subagent-history";
export * from "./transcript-presentation";
export * from "./composer-preferences";
export { ComposerDraftWriter } from "./composer-drafts";
export * from "./provider-probe-cache";
export * from "./quota";
export * from "./usage";
export * from "./service";
export * from "./terminal";

export * from "./host-files";

export * from "./path-tags";
export * from "./transfers";

export * from "./computer-use";
export * from "./host-preview";

export * from "./editor-drafts";
export * from "./unread";
export * from "./daemon-retry";
export * from "./daemon-link";
export * from "./daemon-profile";
export * from "./server-registry";
