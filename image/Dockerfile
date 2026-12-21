# The image cibox jobs run in: nixos/nix, plus what a CI runner needs from a
# job container before the job's own dev shell exists. A job names its shell
# in CIBOX_SHELL and runs `cibox-env` once; see that script.
#
#     docker build -t cibox image/
FROM nixos/nix:latest

# Every CIBOX_SHELL is evaluated against the nixpkgs baked in here: whatever
# nixos-unstable was when the image was built. Rebuilding the image is what
# moves the toolchains forward.
RUN nix-channel --add https://channels.nixos.org/nixos-unstable nixpkgs \
 && nix-channel --update

COPY base.nix cibox-env /etc/cibox/

# nixos/nix has /bin/sh and /usr/bin/env and nothing else outside the store.
# - node and cibox-env get a directory of their own on PATH. Installing them
#   into the default profile with nix-env would rebuild that profile from
#   its manifest, which records curl by its library output: the profile
#   would come out with libcurl and without curl.
# - nix-ld goes where binaries not built by nix look for their loader.
# - act_runner starts the job container with `/bin/sleep`, by that path.
# - GitLab and CircleCI look for a job's bash at fixed paths such as
#   /bin/bash, and scripts in the projects under test name it in their
#   shebang.
RUN mkdir -p /usr/lib /var/lib/cibox \
 && nix-build /etc/cibox/base.nix -A tools -o /usr/lib/cibox-tools \
 && nix-build /etc/cibox/base.nix -A ld -o /usr/lib/cibox-ld \
 && loader="$(cat /usr/lib/cibox-ld/ldpath)" \
 && mkdir -p "$(dirname "$loader")" \
 && ln -s /usr/lib/cibox-ld/nix-ld "$loader" \
 && ln -s /nix/var/nix/profiles/default/bin/sleep /bin/sleep \
 && ln -s /nix/var/nix/profiles/default/bin/bash /bin/bash

# BASH_ENV names a file bash runs before every non-interactive script, which
# is how each step of a job ends up inside the dev shell: cibox-env writes
# the shell's environment there. Until it has, the file doesn't exist and
# bash carries on without it.
ENV PATH=/usr/lib/cibox-tools/bin:$PATH \
    CIBOX_ENV_FILE=/var/lib/cibox/env.sh \
    BASH_ENV=/var/lib/cibox/env.sh \
    NIX_LD=/usr/lib/cibox-ld/lib/ld.so \
    NIX_LD_LIBRARY_PATH=/usr/lib/cibox-ld/lib

# What a job leans on before its dev shell exists, or beside it. A build
# that loses one of these fails here, not in somebody's pipeline.
RUN for tool in node cibox-env nix git ssh curl tar gzip bash; do \
        command -v "$tool" > /dev/null || { echo "$tool is not on PATH" >&2; exit 1; }; \
    done \
 && /bin/sleep 0 \
 && /bin/bash -c true \
 && test -x "$(cat /usr/lib/cibox-ld/ldpath)"

# Every dev shell is built on stdenv (a C toolchain, coreutils, sed, grep,
# awk, tar, make, ...), so it is fetched now instead of by each job
RUN CIBOX_SHELL='mkShell { }' cibox-env \
 && rm "$CIBOX_ENV_FILE"

# A docker job starts a daemon of its own in this container. Its storage has
# to be a volume: overlayfs can't sit on the container's own overlayfs root.
VOLUME /var/lib/docker
