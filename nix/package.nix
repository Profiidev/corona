{
  lib,
  rustPlatform,
  fetchCrate,
  applyPatches,
  pkg-config,
  fontconfig,
  libxkbcommon,
  libxcb,
  pipewire,
  alsa-lib,
  libgbm,
  linux-pam,
  wayland,
  vulkan-loader,
  installShellFiles,
  makeWrapper,
  git,
  dconf,
  aws-lc,
  zstd,
  sqlite,
}:

let
  vendorCrate =
    pname: version: hash:
    applyPatches {
      name = "${pname}-${version}-patched";
      src = fetchCrate {
        inherit pname version hash;
      };
      patches = lib.filesystem.listFilesRecursive (../patches + "/${pname}");
      patchFlags = [ "-p3" ];
    };

  gpui = vendorCrate "gpui" "0.3.0" "sha256-D0WTJH9mxE+GN34Y0VAJ7ToL3ddWBM9eoWWeR8WFb8A=";
  gpui_platform_linux = vendorCrate "gpui_platform_linux" "0.3.0" "sha256-cVkIK12VOV1ond2tSJHV6DEmXfDL5CiAdjPO5YwRVM0=";
  gpui_renderer_wgpu = vendorCrate "gpui_renderer_wgpu" "0.3.0" "sha256-9hUSUQNxoDpYrwnds7vNCp5/pTQz2HTqpsP7AF6BjBM=";
  gpui-pre-reqwest-client = vendorCrate "gpui-pre-reqwest-client" "0.3.16" "sha256-pm0pz+mrTAlXcNG961L3LqkRujr+GXygDYLyqRV14hg=";
in

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "corona";
  version = "0.1.9";

  __structuredAttrs = true;

  src = ./..;

  cargoHash = "sha256-D/RLDWa/WCDfeLlBBX4dUtWk1B4VyMA/3Dl4OJhLU3w=";

  cargoBuildFlags = [
    "--package"
    "corona"
    "--package"
    "corona_greeter"
    "--package"
    "corona_login"
  ];

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
    installShellFiles
    makeWrapper
  ];

  # tests run in tests.yml; the check phase only rebuilds corona for zero tests
  doCheck = false;

  buildInputs = [
    fontconfig
    libxkbcommon
    libxcb
    pipewire
    alsa-lib
    libgbm
    linux-pam
    aws-lc
    zstd
    sqlite
  ];

  postPatch = ''
    mkdir -p vendor
    cp -r --no-preserve=mode,ownership ${gpui} vendor/gpui
    cp -r --no-preserve=mode,ownership ${gpui_platform_linux} vendor/gpui_platform_linux
    cp -r --no-preserve=mode,ownership ${gpui_renderer_wgpu} vendor/gpui_renderer_wgpu
    cp -r --no-preserve=mode,ownership ${gpui-pre-reqwest-client} vendor/gpui-pre-reqwest-client
  '';

  postFixup = ''
    for bin in corona corona_greeter; do
      patchelf --add-rpath ${
        lib.makeLibraryPath [
          wayland
          vulkan-loader
        ]
      } $out/bin/$bin
    done
    wrapProgram $out/bin/corona --suffix PATH : ${
      lib.makeBinPath [
        git
        dconf
      ]
    }
  '';

  postInstall = ''
    installShellCompletion --cmd corona \
      --bash <(COMPLETE=bash $out/bin/corona) \
      --zsh  <(COMPLETE=zsh $out/bin/corona) \
      --fish <(COMPLETE=fish $out/bin/corona)
    # for editors: /run/current-system/sw/share/corona/schema with the NixOS module
    mkdir -p $out/share/corona/schema
    $out/bin/corona schema plugin --output $out/share/corona/schema/plugin.schema.json
    $out/bin/corona schema catalog --output $out/share/corona/schema/catalog.schema.json
    install -Dm644 assets/corona-settings.svg $out/share/icons/hicolor/scalable/apps/corona-settings.svg
    # pkexec is handed current_exe, the binary wrapProgram moves aside in postFixup
    install -Dm644 assets/corona-network.policy $out/share/polkit-1/actions/corona.network.policy
    substituteInPlace $out/share/polkit-1/actions/corona.network.policy \
      --replace-fail "@corona@" "$out/bin/.corona-wrapped"
    install -Dm644 assets/corona-settings.desktop $out/share/applications/corona-settings.desktop
    substituteInPlace $out/share/applications/corona-settings.desktop \
      --replace-fail "Exec=corona" "Exec=$out/bin/corona"
    install -Dm644 assets/corona-url-handler.desktop $out/share/applications/corona-url-handler.desktop
    substituteInPlace $out/share/applications/corona-url-handler.desktop \
      --replace-fail "Exec=corona" "Exec=$out/bin/corona"
  '';

  meta = with lib; {
    description = "A shell for Wayland";
    license = licenses.gpl2;
    maintainers = with maintainers; [ profidev ];
    platforms = platforms.linux;
    mainProgram = "corona";
  };
})
