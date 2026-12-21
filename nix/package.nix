{
  lib,
  stdenv,
  rustPlatform,
  installShellFiles,
  pkg-config,
  aws-lc,
  zstd,
  git,
}:

let
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
in
rustPlatform.buildRustPackage {
  pname = "butter";
  inherit (cargoToml.workspace.package) version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/crates")
      (root + "/packaging")
      (root + "/spec")
    ];
  };

  cargoLock.lockFile = root + "/Cargo.lock";

  # zstd-sys and aws-lc-sys link nixpkgs' zstd and AWS-LC through
  # pkg-config in Nix builds.
  nativeBuildInputs = [
    installShellFiles
    pkg-config
  ];
  buildInputs = [
    aws-lc
    zstd
  ];
  # The tests of `butter import git` and `butter export git` run Git.
  nativeCheckInputs = [ git ];

  # Completions for butter and its short name, btr, each in a file of its
  # own, as bash and zsh load them by name. And on Linux, the polkit action
  # that lets butter-review-signer run through pkexec, pinned to this
  # package's helper.
  postInstall =
    lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
      # btr is butter, so it's a link rather than a second copy.
      ln -sf butter $out/bin/btr
      for name in butter btr; do
        installShellCompletion --cmd $name \
          --bash <($out/bin/butter shell completions bash --name $name) \
          --zsh <($out/bin/butter shell completions zsh --name $name) \
          --fish <($out/bin/butter shell completions fish --name $name)
      done
    ''
    + lib.optionalString stdenv.hostPlatform.isLinux ''
      install -Dm444 packaging/polkit/dev.butter.review-sign.policy \
        $out/share/polkit-1/actions/dev.butter.review-sign.policy
      substituteInPlace $out/share/polkit-1/actions/dev.butter.review-sign.policy \
        --replace-fail @helper@ $out/bin/butter-review-signer
      install -Dm444 packaging/polkit/00-butter.rules \
        $out/share/polkit-1/rules.d/00-butter.rules
    '';

  meta = {
    description = "Version control for people and AI agents working together";
    homepage = cargoToml.workspace.package.repository;
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "butter";
  };
}
