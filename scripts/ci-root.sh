#!/usr/bin/env bash
# Runs a command as root on a CI runner, for at most SECONDS, and up to three
# times: a package mirror that stops answering must not hold the job.
# Usage: scripts/ci-root.sh SECONDS COMMAND [ARGUMENT]...
set -u
seconds=$1
shift
for attempt in 1 2 3; do
  sudo env "PATH=$PATH" timeout -k 10 "$seconds" "$@" && exit
  echo "$1: attempt $attempt failed" >&2
  sudo timeout -k 10 "$seconds" dpkg --configure -a # what the limit cut
done
exit 1
