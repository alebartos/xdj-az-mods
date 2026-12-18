# build-env.sh — environment to build AZ Stem without Xcode (Command Line Tools are enough).
# Usage (zsh, from anywhere):  source stems-app/build-env.sh
#
# MLX v0.31.2 is compiled from source (C++ only). Its Metal kernels are NOT compiled:
# tools/metal-shim/xcrun stands in for the Metal compiler and copies the prebuilt
# mlx.metallib of Stemd.app 0.2.0 (same MLX version, Metal 3.1, no NAX).
# Get Stemd.app 0.2.0 from https://github.com/nsaintot/stemd/releases/tag/v0.2.0
# If you have full Xcode with the Metal toolchain, you can skip the shim (do not source this
# file's PATH line) and MLX builds its own kernels.

_HERE="${${(%):-%x}:A:h}"
export STEMS_APP="$_HERE"

export MLX_SHIM_METALLIB="${MLX_SHIM_METALLIB:-/Applications/Stemd.app/Contents/Resources/mlx.metallib}"
[[ -f "$MLX_SHIM_METALLIB" ]] || print -u2 "build-env: mlx.metallib not found at $MLX_SHIM_METALLIB (install Stemd.app 0.2.0 or set MLX_SHIM_METALLIB)"
export MLX_SHIM_METAL_VERSION=310
export PATH="$_HERE/tools/metal-shim:$PATH"

# bindgen (mlx-sys) uses the Command Line Tools' libclang
export LIBCLANG_PATH="/Library/Developer/CommandLineTools/usr/lib"

# Some Command Line Tools installs keep a stale usr/include/c++/v1 that hides the SDK's
# libc++ headers ('cstddef' file not found): point at the SDK headers explicitly.
_SDK="$(/usr/bin/xcrun --show-sdk-path)"
export CXXFLAGS="-nostdinc++ -isystem $_SDK/usr/include/c++/v1"
unset _SDK _HERE

# 8 GB Macs: fewer parallel cmake/cargo jobs
export CMAKE_BUILD_PARALLEL_LEVEL=${CMAKE_BUILD_PARALLEL_LEVEL:-4}
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}

# SQLCipher (rusqlite bundled-sqlcipher): without OPENSSL_DIR it uses macOS CommonCrypto
unset OPENSSL_DIR OPENSSL_LIB_DIR OPENSSL_INCLUDE_DIR
