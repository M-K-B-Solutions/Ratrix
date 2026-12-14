{
  description = "Ratrix — Pure-Rust Monochrome Matrix & MatrixRTC Desktop Client";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      inherit (pkgs) lib;

      runtimeLibs = with pkgs; [
        vulkan-loader
        libglvnd
        wayland
        libxkbcommon
        pipewire
        libva
      ];

      commonNativeBuildInputs = with pkgs; [
        pkg-config
        cmake
        clang
        makeWrapper
        autoPatchelfHook
      ];

      commonBuildInputs = with pkgs; [
        dbus
        pipewire
        alsa-lib
        openssl
        fontconfig
        freetype
        wayland
        libxkbcommon
        vulkan-loader
        libglvnd
        xorg.libX11
        xorg.libxcb
        xorg.libXcursor
        xorg.libXi
        xorg.libXrandr
        libva
        libdrm
        sqlite
        glib
      ];

      ratrixPkg = pkgs.rustPlatform.buildRustPackage {
        pname = "ratrix";
        version = "0.3.2";

        src = lib.cleanSource ./.;

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        cargoBuildFlags = [ "-p" "ratrix" ];
        doCheck = false;

        nativeBuildInputs = commonNativeBuildInputs;
        buildInputs = commonBuildInputs;

        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        PKG_CONFIG_PATH = lib.makeSearchPathOutput "dev" "lib/pkgconfig" commonBuildInputs;

        postInstall = ''
          install -Dm644 assets/linux/dev.ratrix.Ratrix.desktop \
            "$out/share/applications/dev.ratrix.Ratrix.desktop"
          install -Dm644 assets/icons/ratrix.svg \
            "$out/share/icons/hicolor/scalable/apps/ratrix.svg"
          for size in 16 24 32 48 64 128 256 512; do
            install -Dm644 "assets/icons/ratrix-''${size}.png" \
              "$out/share/icons/hicolor/''${size}x''${size}/apps/ratrix.png"
          done

          wrapProgram "$out/bin/ratrix" \
            --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath runtimeLibs}"
        '';

        meta = with lib; {
          description = "Pure-Rust, monochrome Matrix & MatrixRTC desktop client built with GPUI";
          homepage = "https://github.com/M-K-B-Solutions/Ratrix";
          license = with licenses; [ mit asl20 ];
          platforms = [ "x86_64-linux" ];
          mainProgram = "ratrix";
        };
      };
    in
    {
      packages.${system} = {
        default = ratrixPkg;
        ratrix = ratrixPkg;
      };

      apps.${system}.default = {
        type = "app";
        program = "${ratrixPkg}/bin/ratrix";
      };

      devShells.${system}.default = pkgs.mkShell {
        nativeBuildInputs = commonNativeBuildInputs ++ (with pkgs; [
          rustc
          cargo
          rustfmt
          clippy
        ]);
        buildInputs = commonBuildInputs;

        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        PKG_CONFIG_PATH = lib.makeSearchPathOutput "dev" "lib/pkgconfig" commonBuildInputs;
        LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
      };
    };
}
