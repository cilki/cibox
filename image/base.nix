# What the cibox image adds to nixos/nix. Everything else a job runs comes
# from the dev shell it names in CIBOX_SHELL.
{ pkgs ? import <nixpkgs> { } }:

{
  # On PATH in every step, including the ones that run before cibox-env: the
  # image puts this environment's bin ahead of the nixos/nix profile.
  # Gitea's act_runner runs JavaScript actions (actions/checkout,
  # actions/cache, actions/upload-artifact) with the job container's own
  # node, so the checkout needs it before any dev shell exists. The slim
  # build has no npm or corepack, which a job gets from its own shell.
  tools = pkgs.buildEnv {
    name = "cibox-tools";
    paths = [
      pkgs.nodejs-slim
      (pkgs.writeScriptBin "cibox-env" (builtins.readFile ./cibox-env))
    ];
  };

  # A loader for binaries that weren't built by nix: the node GitHub's runner
  # mounts into a job container, the toolchains rustup downloads, wheels and
  # npm packages that ship executables, Gradle's aapt2. They name
  # /lib64/ld-linux-x86-64.so.2 as their interpreter, which nixos/nix doesn't
  # have. nix-ld stands in for it and hands over to the real loader (NIX_LD),
  # which finds these libraries (NIX_LD_LIBRARY_PATH). The set is the one
  # NixOS gives `programs.nix-ld`, less systemd.
  ld = pkgs.buildEnv {
    name = "cibox-ld";
    paths = map pkgs.lib.getLib (with pkgs; [
      stdenv.cc.cc
      zlib
      zstd
      curl
      openssl
      attr
      libssh
      bzip2
      libxml2
      acl
      libsodium
      util-linux
      xz
    ]);
    pathsToLink = [ "/lib" ];
    ignoreCollisions = true;
    postBuild = ''
      ln -s ${pkgs.stdenv.cc.bintools.dynamicLinker} $out/lib/ld.so
      ln -s ${pkgs.nix-ld}/libexec/nix-ld $out/nix-ld
      # Where this architecture's binaries expect their interpreter
      cp ${pkgs.nix-ld}/nix-support/ldpath $out/ldpath
    '';
  };
}
