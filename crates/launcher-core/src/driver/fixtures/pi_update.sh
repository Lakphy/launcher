#!/bin/sh
# Each test runs this fixture through its own symlink in a temporary directory.
set -eu
case "$*" in
  '--version') cat "$0.version" ;;
  'update --self')
    if [ -f "$0.wait" ]; then
      echo 'pi 1.2.3' > "$0.version"
      touch "$0.started"
      sleep 10
    elif [ -f "$0.version" ]; then
      echo 'pi 3.0.0' > "$0.version"
    else
      echo 'pi 2.0.0' > "$0.version"
      # Exit while a helper still holds the output pipes.
      sleep 6 &
    fi ;;
  *) exit 17 ;;
esac
