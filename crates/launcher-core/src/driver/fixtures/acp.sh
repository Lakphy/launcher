#!/bin/sh
# Local ACP V1 peer. Echo the SDK's JSON-RPC ids, including quoted string ids.
set -eu
test "$1" = acp
result() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}
chunk() {
    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved","update":{"sessionUpdate":"%s","content":{"type":"text","text":"%s"}}}}\n' "$1" "$2"
}

picker=false
resumed=false
cancelled=false
while IFS= read -r message; do
    id=$(printf '%s\n' "$message" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
    case "$message" in
        *'"method":"initialize"'*)
            case "$message" in *'"protocolVersion":1'*) ;; *) exit 1 ;; esac
            case "$message" in *'"parameterizedModelPicker":true'*) picker=true ;; esac
            result "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{},"resume":{}}}}'
            ;;
        *'"method":"cursor/list_available_models"'*)
            test "$picker" = true
            result "$id" '{"models":[{"value":"fixture","name":"Fixture Model"}]}'
            ;;
        *'"method":"session/list"'*)
            result "$id" '{"sessions":[{"sessionId":"saved","title":"Saved session","cwd":"/tmp"}]}'
            ;;
        *'"method":"session/resume"'*)
            resumed=true
            chunk agent_message_chunk "unsuccessful resume"
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"use session/load"}}\n' "$id"
            ;;
        *'"method":"session/load"'*)
            test "$picker" = "$resumed"
            chunk user_message_chunk "old question"
            chunk agent_thought_chunk "private"
            chunk agent_message_chunk "old answer"
            result "$id" '{}'
            ;;
        *'"method":"session/prompt"'*)
            test "$picker" = true
            prompt_id=$id
            chunk agent_thought_chunk "thinking"
            printf '%s\n' '{"jsonrpc":"2.0","id":"review","method":"session/request_permission","params":{"sessionId":"saved","toolCall":{"toolCallId":"cmd","title":"Run command","kind":"execute"},"options":[{"optionId":"deny","kind":"reject_once","name":"Deny"},{"optionId":"allow","kind":"allow_once","name":"Allow"}]}}'
            ;;
        *'"method":"session/cancel"'*) cancelled=true ;;
        *'"id":"review"'*'"optionId":"deny"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":27,"method":"cursor/ask_question","params":{"questions":[{"id":"next","prompt":"What next?","options":[{"label":"Stop"}]}]}}'
            ;;
        *'"id":27'*'"answers":{"next":"Stop"}'*)
            chunk agent_message_chunk "denied"
            result "$prompt_id" '{"stopReason":"end_turn"}'
            ;;
        *'"id":"review"'*'"outcome":"cancelled"'*)
            test "$cancelled" = true
            result "$prompt_id" '{"stopReason":"cancelled"}'
            ;;
        *) exit 1 ;;
    esac
done
