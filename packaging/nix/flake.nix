{
  description = "DarwinKit (ios-linux/darwinkit): Build, test, sign, package, notarize, and run iOS & macOS apps on Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-24.11";
  };

  outputs = { self, nixpkgs }:
    let
      version = "1.2.6";
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      src = pkgs.fetchurl {
        url = "https://github.com/ios-linux/darwinkit/releases/download/v${version}/darwinkit-${version}-x86_64.AppImage";
        sha256 = "51436637dd8a847eedb2cfaa566b9da6fa26f3648dd79321f8affd10b47c3523";
      };
      darwinkit = pkgs.appimageTools.wrapType2 {
        pname = "darwinkit";
        inherit version src;
        extraPkgs = p: [
          p.vulkan-loader
          p.zlib
          p.openssl
        ];
        meta = with pkgs.lib; {
          description = "Build, test, sign, package, notarize, and run iOS & macOS apps on Linux without macOS hardware";
          homepage = "https://github.com/ios-linux/darwinkit";
          license = licenses.gpl3Plus;
          platforms = [ "x86_64-linux" ];
          mainProgram = "darwinkit";
        };
      };
    in
    {
      packages.${system} = {
        inherit darwinkit;
        default = darwinkit;
      };

      apps.${system}.default = {
        type = "app";
        program = "${darwinkit}/bin/darwinkit";
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [
          darwinkit
          pkgs.python3
          pkgs.zstd
        ];
      };
    };
}
