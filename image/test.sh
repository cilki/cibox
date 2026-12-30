#!/usr/bin/env bash
#
# Checks cibox-env against each platform's way of running a job's steps.
# Needs nix, and a <nixpkgs> to evaluate the shells against:
#
#     NIX_PATH=nixpkgs=channel:nixos-unstable image/test.sh
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
PATH="$here:$PATH"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
unset BASH_ENV CIBOX_ENV_FILE CIBOX_ENV_LOADED CIBOX_SHELL GITHUB_ENV RUNNER_TEMP

failed=0
check() {
    local name=$1 expected=$2 actual=$3
    if [ "$expected" = "$actual" ]; then
        echo "ok   $name"
    else
        echo "FAIL $name: expected '$expected', got '$actual'"
        failed=1
    fi
}

# How GitHub's runner and act_runner run a `shell: bash` step
step() {
    bash --noprofile --norc -e -o pipefail -c "$1"
}

shell='mkShell { packages = [ hello ]; GREETING = "a b"; shellHook = "false | true; false"; }'

# GitHub and Gitea outside the image: BASH_ENV reaches later steps through
# $GITHUB_ENV
: > github_env
GITHUB_ENV=$work/github_env RUNNER_TEMP=$work/runner CIBOX_SHELL=$shell cibox-env 2> /dev/null
check "GITHUB_ENV names the env file" "BASH_ENV=$work/runner/cibox-env.sh" "$(cat github_env)"
export BASH_ENV=$work/runner/cibox-env.sh
check "a step finds the shell's packages" "Hello, world!" "$(step hello)"
# shellcheck disable=SC2016
check "a step sees the shell's variables" "a b" "$(step 'echo "$GREETING"')"
# The hook above fails twice over, which must not cost the step its options
check "errexit and pipefail survive the load" "e on" \
    "$(step 'case $- in *e*) printf e ;; esac; shopt -qo pipefail && echo " on"')"
check "a failing command still fails the step" "1" "$(step 'false; echo unreachable' > /dev/null; echo $?)"
check "a nested bash doesn't load the shell again" "1" \
    "$(step "bash -c 'echo \"\$PATH\"' | tr : '\n' | grep -c -- -hello-")"
unset BASH_ENV

# The image: BASH_ENV already names the file, which doesn't exist until
# cibox-env has run
export CIBOX_ENV_FILE=$work/image/env.sh BASH_ENV=$work/image/env.sh
check "a step before cibox-env runs without the file" "early" "$(step 'echo early')"
CIBOX_SHELL=$shell step cibox-env 2> /dev/null
check "the image needs nothing but the file" "Hello, world!" "$(step hello)"

# GitLab: the whole script is one shell, which loads the file itself
check "a GitLab script loads the shell mid-way" "Hello, world! e" "$(
    CIBOX_SHELL=$shell bash 2> /dev/null << 'EOF'
set -eo pipefail
cibox-env
. "$BASH_ENV"
printf '%s ' "$(hello)"
case $- in *e*) echo e ;; esac
EOF
)"
unset BASH_ENV CIBOX_ENV_FILE

# CircleCI: the job has a BASH_ENV file of its own
: > circle_env
BASH_ENV=$work/circle_env CIBOX_ENV_FILE=$work/circle/env.sh CIBOX_SHELL=$shell cibox-env 2> /dev/null
check "CircleCI's BASH_ENV loads the env file" ". $work/circle/env.sh" "$(cat circle_env)"
check "a CircleCI step finds the shell's packages" "Hello, world!" \
    "$(BASH_ENV=$work/circle_env bash -eo pipefail -c hello)"

# A project's own shell.nix, with the job's tools layered on top
cat > shell.nix << 'EOF'
{ pkgs ? import <nixpkgs> { } }:
pkgs.mkShell { packages = [ pkgs.hello ]; GREETING = "a b"; shellHook = "export FROM_PROJECT=1"; }
EOF
project_shell='(let shell = lib.toFunction (import ./shell.nix) { }; in shell.default or shell).overrideAttrs (old: { nativeBuildInputs = [ jq ] ++ old.nativeBuildInputs or [ ]; })'
CIBOX_ENV_FILE=$work/project/env.sh CIBOX_SHELL=$project_shell cibox-env 2> /dev/null
# shellcheck disable=SC2016
check "a project shell.nix composes with the job's packages" "Hello, world! jq 1 a b" \
    "$(BASH_ENV=$work/project/env.sh step 'echo "$(hello) $(basename "$(command -v jq)") $FROM_PROJECT $GREETING"')"

# What flake-compat's `shellNix` looks like: the outputs of the flake, and its
# dev shell as `default`
cat > shell.nix << 'EOF'
with import <nixpkgs> { };
{ packages = { }; default = mkShell { packages = [ hello ]; }; }
EOF
CIBOX_ENV_FILE=$work/flake-compat/env.sh CIBOX_SHELL=$project_shell cibox-env 2> /dev/null || true
# shellcheck disable=SC2016
check "a shell.nix that wraps a flake gives the flake's shell" "Hello, world! jq" \
    "$(BASH_ENV=$work/flake-compat/env.sh step 'echo "$(hello) $(basename "$(command -v jq)")"' 2> /dev/null)"

# venvShellHook and its like install a shell hook of their own only while
# shellHook is empty, so the job's hook must not get in its way
cat > shell.nix << 'EOF'
with import <nixpkgs> { };
mkShell {
  packages = [
    (makeSetupHook { name = "brings-a-hook"; } (writeScript "hook.sh" ''
      if [ -z "''${shellHook-}" ]; then shellHook="export ORDER=package"; fi
    ''))
  ];
}
EOF
# shellcheck disable=SC2016
CIBOX_ENV_FILE=$work/setup-hook/env.sh \
    CIBOX_SHELL='(import ./shell.nix).overrideAttrs (old: { ciboxHook = "ORDER=\"$ORDER job\""; postHook = old.postHook or "" + "\nshellHook+=\"\n$ciboxHook\""; })' \
    cibox-env 2> /dev/null
# shellcheck disable=SC2016
check "the job's hook runs after one a package installs" "package job" \
    "$(BASH_ENV=$work/setup-hook/env.sh step 'echo "$ORDER"')"

# A shell that doesn't evaluate fails the step and leaves no file behind
status=0
CIBOX_ENV_FILE=$work/broken/env.sh CIBOX_SHELL='mkShell { packages = [ no-such-package ]; }' \
    cibox-env 2> /dev/null || status=$?
check "a broken shell fails cibox-env" "1" "$status"
check "a broken shell leaves no env file" "" "$(ls "$work/broken")"

# A hook that leaves the shell would end every step before its first command,
# successfully
for hook in 'exec true' 'exit 0'; do
    status=0
    CIBOX_ENV_FILE=$work/leaves/env.sh CIBOX_SHELL="mkShell { shellHook = \"$hook\"; }" \
        cibox-env 2> /dev/null || status=$?
    check "a hook with '$hook' fails cibox-env" "1" "$status"
    check "a hook with '$hook' leaves no env file" "" "$(ls "$work/leaves")"
done
# shellcheck disable=SC2016
CIBOX_ENV_FILE=$work/guarded/env.sh \
    CIBOX_SHELL='mkShell { packages = [ hello ]; shellHook = "case $- in *i*) exec true ;; esac"; }' \
    cibox-env 2> /dev/null
check "a hook that execs only interactively is fine" "Hello, world!" \
    "$(BASH_ENV=$work/guarded/env.sh step hello)"

status=0
cibox-env 2> /dev/null || status=$?
check "a missing CIBOX_SHELL fails cibox-env" "1" "$status"

exit "$failed"
