#!/usr/bin/env bash
# Installs apt packages on a CI runner without waiting for a slow mirror.
#
# The runner image already leaves a mirror that stops answering, but not one that keeps
# sending slowly: of 36 measured downloads, 29 took at most 28 s and 7 took from 79 s to
# 55 min. So the download has a time limit, and the second try skips the first mirror in
# the runner's list. apt keeps the files it finished and fetches only the rest.
set -euo pipefail

download() {
  # shellcheck disable=SC2016 # "$@" belongs to the inner shell
  sudo timeout --kill-after=10 "$1" sh -c \
    'apt-get update && apt-get install -y --no-install-recommends --download-only "$@"' \
    sh "${@:2}"
}

if ! download 40 "$@"; then
  echo "::warning::apt download failed or took over 40 s; trying the next mirror"
  sudo sed -i 1d /etc/apt/apt-mirrors.txt
  download 600 "$@"
fi
# The runner is thrown away after the job, so skip dpkg's flush to disk after each file.
sudo apt-get install -y --no-install-recommends -o Dpkg::Options::=--force-unsafe-io "$@"
