// Generated from launcher-protocol. Do not edit.
export const PROVIDER_CAPABILITIES = {
  "amp": {
    "accessModes": [
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "history",
    "mcp": true,
    "modelDiscovery": false,
    "serviceTier": true,
    "steer": true
  },
  "antigravity": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "history",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "claude": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": true,
    "fork": "native",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "codex": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": true,
    "contextWindow": false,
    "fork": "native",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": true,
    "steer": true
  },
  "cursor": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": true,
    "fork": "history",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": true,
    "steer": true
  },
  "deepSeek": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "native",
    "mcp": false,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "fx": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "unavailable",
    "mcp": false,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": false
  },
  "grok": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": true,
    "contextWindow": false,
    "fork": "copy",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "kimi": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "unavailable",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": false
  },
  "ohMyPi": {
    "accessModes": [
      "fullAccess"
    ],
    "computerUse": false,
    "contextWindow": false,
    "fork": "native",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "openCode": {
    "accessModes": [
      "ask",
      "autoAcceptEdits",
      "auto",
      "fullAccess"
    ],
    "computerUse": true,
    "contextWindow": false,
    "fork": "native",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  },
  "pi": {
    "accessModes": [
      "fullAccess"
    ],
    "computerUse": true,
    "contextWindow": false,
    "fork": "native",
    "mcp": true,
    "modelDiscovery": true,
    "serviceTier": false,
    "steer": true
  }
} as const;
export const PROTOCOL_VERSION = 9 as const;
export const MAX_WIRE_MESSAGE_BYTES = 50331648 as const;
