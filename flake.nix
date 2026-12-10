{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, fenix, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        config.allowUnfree = true;
      };

      # Candle 0.11's cudarc dependency does not yet recognize CUDA 13.5.
      cudaPackages = pkgs.cudaPackages_12_9;
      candleCudaPackages = with cudaPackages; [
        cccl
        cuda_cudart
        cuda_nvcc
        cuda_nvrtc
        libcublas
        libcurand
      ];
      nonStaticOutputs = package:
        builtins.concatMap
          (output: pkgs.lib.optional (output != "static") package.${output})
          package.outputs;
      cudaToolkit = pkgs.symlinkJoin {
        name = "candle-cuda-toolkit-12.9";
        paths = builtins.concatMap nonStaticOutputs candleCudaPackages;
      };

      rustToolchain =
        fenix.packages.${system}.stable.withComponents [
          "cargo"
          "clippy"
          "rust-src"
          "rustc"
          "rustfmt"
        ];
    in {
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          rustToolchain
          pkgs.rust-analyzer
          pkgs.gcc
          pkgs.cmake
          pkgs.ninja
        ] ++ candleCudaPackages;

        CUDA_PATH = "${cudaToolkit}";
        shellHook = ''
          # This machine's RTX 5060 is SM 12.0; allow callers to override it.
          export CUDA_COMPUTE_CAP=''${CUDA_COMPUTE_CAP:-120}
          export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath [ cudaToolkit ]}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
        '';
      };
    };
}
