# The whole levelup workspace as a single package: two binaries (heimdall,
# gorm) out of one cargo invocation.
#
# One derivation rather than two was deliberate. The crates share a workspace,
# a lockfile and two internal libraries (levelup-core, levelup-tui), so
# separate derivations would each vendor and compile the same dependency graph.
#
# Kept callPackage-able rather than inlined in flake.nix so the overlay and any
# bare `pkgs.callPackage ./nix/package.nix { }` get the same derivation from
# the same file.
{
  lib,
  stdenv,
  rustPlatform,
  installShellFiles,
  pkg-config,
  dbus,
}:

rustPlatform.buildRustPackage {
  pname = "levelup";
  version = "0.1.0";

  # An explicit allow-list, not `../.`. target/ dwarfs the ~1 MB of source:
  # inside a flake git already hides it, but `pkgs.callPackage` against a plain
  # path -- which the overlay makes possible -- has no such protection.
  # Leaving flake.nix, README.org and justfile out also means editing them
  # never invalidates the Rust build.
  #
  # lib.fileset over lib.cleanSourceWith: an allow-list of paths cannot
  # silently start matching something new. lib.fileset.gitTracked was rejected
  # -- it needs a .git directory, absent once this flake is an input.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../levelup-core
      ../levelup-tui
      ../heimdall
      ../gorm
    ];
  };

  # The committed lockfile is the source of truth, so there is no cargoHash to
  # bump. No outputHashes either: every source in Cargo.lock is crates.io, and
  # that attribute exists only for git dependencies.
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    # libdbus-sys (gorm, via bluer) finds its C library through pkg-config.
    pkg-config
    installShellFiles
  ];

  buildInputs = [
    # gorm -> bluer(bluetoothd) -> dbus -> libdbus-sys. A real link-time dep:
    # libdbus-1.so ends up in the runtime closure.
    dbus
  ];

  # Deliberately absent:
  #   * git -- the two build.rs files shell out to it for GIT_COMMIT and fall
  #            back to "unknown" when it (or .git) is missing, which is always
  #            the case here. `--version` therefore prints "0.1.0 (unknown)";
  #            the store path is the real build identity.

  # No cargoBuildFlags: the root Cargo.toml is a virtual manifest with no
  # default-members, so a bare `cargo build` already builds every member.
  #
  # doCheck is left at its default true: the inline tests parse string
  # fixtures -- no network, no display, no tty.

  postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    # Completions come from running the binaries that were just built, which
    # only works when the build machine can execute them. That is always true
    # on x86_64-linux; the guard is one line and keeps a hypothetical cross
    # build from dying here instead of shipping without completions.
    #
    # The SHELL argument is optional in the CLI and falls back to $SHELL, which
    # is unset in the sandbox -- so it is always passed explicitly.
    for tool in heimdall gorm; do
      installShellCompletion --cmd "$tool" \
        --bash <("$out/bin/$tool" completions bash) \
        --fish <("$out/bin/$tool" completions fish) \
        --zsh <("$out/bin/$tool" completions zsh)
    done
  '';

  meta = {
    description = "Linux desktop device pickers: LAN (heimdall) and Bluetooth (gorm)";
    homepage = "https://github.com/ast/levelup";
    license = lib.licenses.mit;
    # BlueZ over D-Bus (gorm) and the /proc ARP cache (heimdall) are Linux-only.
    platforms = lib.platforms.linux;
    # Arbitrary between two binaries, but `nix run` and lib.getExe need one name.
    mainProgram = "heimdall";
  };
}
