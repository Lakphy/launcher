#!/bin/sh
# Bidirectional Claude stream-json peer for permission and model controls.
set -eu
case "$*" in *'--effort low'*) ;; *) exit 1 ;; esac
case "$*" in *'--permission-mode acceptEdits'*) ;; *) exit 1 ;; esac
while IFS= read -r message; do
    case "$message" in
        *'"subtype":"initialize"'*) ;;
        *'"subtype":"set_model"'*)
            id=$(printf '%s\n' "$message" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            case "$message" in *'"model":"invalid"'*) result=error ;; *) result=success ;; esac
            printf '{"type":"control_response","response":{"request_id":"%s","subtype":"%s"}}\n' "$id" "$result"
            ;;
        *'"text":"review"'*)
            printf '%s\n' '{"type":"control_request","request_id":"review","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo example"}}}'
            ;;
        *'"behavior":"deny"'*)
            printf '%s\n' '{"type":"result","is_error":false}'
            ;;
        *) exit 1 ;;
    esac
done
