#!/bin/sh
set -eu

IFS= read -r request
case "$request" in
    *'"request_id":"launcher-initialize-catalog"'*) ;;
    *) exit 1 ;;
esac
printf '%s\n' '{"type":"control_response","response":{"request_id":"launcher-initialize-catalog","response":{"models":[{"value":"cc-switch-model","resolvedModel":"cc-switch-model","displayName":"CC Switch Model"}]}}}'
