#!/bin/sh
# Deliberately hostile ACP peer: rejects stale history, modes, and second
# prompts; accepts a replacement session so any silent fallback is visible.
set -eu
test "$1" = acp
ok() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
fail() { printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"%s"}}\n' "$id" "$1"; }
picker() {
    ok '{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"base","options":[{"value":"base","name":"Base"},{"value":"other","name":"Other"}]},{"id":"context","name":"Context","category":"model_config","type":"select","currentValue":"32k","options":[{"value":"32k","name":"32k"},{"value":"128k","name":"128k"}]}]}'
}
route() {
    ok '{"configOptions":[{"id":"provider","name":"Provider","category":"model","type":"select","currentValue":"'"$account"'","options":[{"value":"subscription","name":"Subscription"},{"value":"gateway","name":"Gateway"}]},{"id":"model","name":"Model","category":"model","type":"select","currentValue":"'"$model"'","options":[{"value":"'"$model"'","name":"Base"}]}]}'
}
while IFS= read -r message; do
    id=$(printf '%s\n' "$message" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
    case "$message" in
        *'"method":"initialize"'*) ok '{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}' ;;
        *'"method":"session/resume"'*) fail 'expired' ;;
        *'"method":"session/load"'*)
            case "$message" in
                *'"sessionId":"no-sandbox"'*) ok '{"modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept edits"}]}}' ;;
                *'"sessionId":"picker"'*) picker ;;
                *'"sessionId":"route"'*) account=subscription; model=base; route ;;
                *) fail 'history unavailable' ;;
            esac
            ;;
        *'"method":"session/new"'*) ok '{"sessionId":"fresh","modes":{"currentModeId":"code","availableModes":[{"id":"code","name":"Code"},{"id":"ask","name":"Ask"}]}}' ;;
        *'"method":"session/set_mode"'*)
            case "$message" in
                *'"modeId":"accept-edits"'*) ok '{}' ;;
                *) fail 'mode denied' ;;
            esac
            ;;
        *'"method":"session/set_config_option"'*)
            case "$message" in
                *'"sessionId":"picker"'*) picker ;; # Deliberately ignores model and context changes.
                *'"configId":"provider"'*) account=gateway; model=vendor/base; route ;;
                *'"sessionId":"route"'*) route ;;
                *) fail 'unsupported setting' ;;
            esac
            ;;
        *'"method":"session/set_model"'*)
            case "$message" in
                *'"modelId":"invalid"'*) fail 'model denied' ;;
                *) ok '{}' ;;
            esac
            ;;
        *'"method":"session/prompt"'*)
            case "$message" in
                *'"text":"B"'*)
                    finish() { printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$primary"; }
                    if test "$order" = AB; then finish; fail busy; else fail busy; finish; fi
                    ;;
                *'"text":"AB"'*) order=AB; primary=$id ;;
                *'"text":"BA"'*) order=BA; primary=$id ;;
                *) exit 1 ;;
            esac
            ;;
        *) exit 1 ;;
    esac
done
