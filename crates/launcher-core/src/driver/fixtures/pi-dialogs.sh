#!/bin/sh
# Exercise both Pi and Oh My Pi without extensions, credentials, or the network.
set -eu
case "$3" in --approve) settled=agent_settled ;; --yolo) settled=agent_end ;; *) exit 1 ;; esac
send() { printf '%s\n' "$1"; }
level=off
while IFS= read -r message; do
    id=$(printf '%s\n' "$message" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
    case "$message" in
        *'"type":"prompt"'*)
            send '{"type":"agent_start"}'
            ;;
        *'"type":"steer"'*)
            steer_id=$id
            send '{"type":"extension_ui_request","method":"confirm","id":"one","title":"Continue?","message":"Review"}'
            ;;
        *'"type":"extension_ui_response"'*)
            case "$id" in
                one)
                    case "$message" in *'"confirmed":false'*) ;; *) exit 1 ;; esac
                    printf '{"type":"response","id":"%s","command":"steer","success":true}\n' "$steer_id"
                    send '{"type":"extension_ui_request","method":"select","id":"two","options":["A","B"],"optionDetails":[{},{"description":"Plan B"}]}'
                    ;;
                two)
                    case "$message" in *'"value":"B"'*) ;; *) exit 1 ;; esac
                    send '{"type":"extension_ui_request","method":"input","id":"three","title":"Name","placeholder":"Hint"}'
                    ;;
                three)
                    case "$message" in *'"value":"Ada"'*) ;; *) exit 1 ;; esac
                    send '{"type":"extension_ui_request","method":"editor","id":"four","title":"Edit","prefill":"Original"}'
                    ;;
                four)
                    case "$message" in *'"value":"Updated"'*) ;; *) exit 1 ;; esac
                    send '{"type":"extension_ui_request","method":"select","id":"timeout","options":["OK"],"timeout":25}'
                    ;;
                timeout)
                    case "$message" in *'"cancelled":true'*) ;; *) exit 1 ;; esac
                    send '{"type":"extension_ui_request","method":"input","id":"withdrawn","title":"Enter"}'
                    send '{"type":"extension_ui_request","method":"cancel","id":"cancel-1","targetId":"withdrawn"}'
                    printf '{"type":"%s","isTerminal":true}\n' "$settled"
                    ;;
                *) exit 1 ;;
            esac
            ;;
        *'"type":"get_state"'*)
            printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"fixture","thinkingLevel":"%s"}}\n' "$id" "$level"
            ;;
        *'"type":"set_thinking_level"'*)
            case "$message" in
                *'"level":"high"'*) level=high ;;
                *'"level":"low"'*|*'"level":"xhigh"'*) level=low ;;
                *)
                    printf '{"type":"response","id":"%s","success":false,"error":"invalid level"}\n' "$id"
                    continue
                    ;;
            esac
            printf '{"type":"response","id":"%s","success":true}\n' "$id"
            ;;
        *)
            printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"fixture"}}\n' "$id"
            ;;
    esac
done
