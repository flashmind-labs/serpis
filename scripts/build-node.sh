#!/usr/bin/env bash
# Build serpis-node for a box: release, with std linked statically, so the binary is one file
# that runs without a Rust toolchain. Copy it anywhere on the box's PATH for non-interactive
# ssh (e.g. ~/.local/bin, and check `ssh box 'command -v serpis-node'`).
#
#   scripts/build-node.sh                      # for this machine
#   scripts/build-node.sh x86_64-unknown-linux-gnu.2.28   # another target (here: Linux with
#       glibc 2.28 or newer, 2018 on; x86_64-unknown-linux-musl is static, for Alpine and the like):
#       needs `cargo zigbuild` (cargo install cargo-zigbuild; zig is already a serpis build
#       dependency) and `rustup target add` for it
#   SERPIS_BUILD_PACKAGES="serpis-node serpis-testkit" ...   # also the mock provider (tests)
#   scripts/build-node.sh --store [target]   # and keep it where serpis installs nodes from
#       (~/.serpis/nodes/<source stamp>/<target>/serpis-node, or $SERPIS_NODE_STORE/<target>/...);
#       serpis does this itself the first time a machine of that system needs one
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
store=""
if [[ "${1:-}" == "--store" ]]; then
  # Builds are kept under the stamp of the sources they are made from (serpis-node stamp).
  stamp="$(cargo run -q --manifest-path "$root/Cargo.toml" -p serpis-node -- stamp)"
  store="${SERPIS_NODE_STORE:-$HOME/.serpis/nodes/$stamp}"
  shift
fi
# The workspace links std dynamically for the desktop's plugins (.cargo/config.toml); the node
# loads none. RUSTFLAGS replaces the config's flags (a --config array would add to them), and a
# target directory of its own keeps the two kinds of build from rebuilding each other.
export RUSTFLAGS="" CARGO_TARGET_DIR="$root/target/node"
packages=()
for p in ${SERPIS_BUILD_PACKAGES:-serpis-node}; do packages+=(-p "$p"); done
if [[ $# -gt 0 ]]; then
  # LuaJIT's makefile also links its own luajit executable, which needs the unwinder zig keeps
  # in libunwind (its makefile takes overrides from the environment).
  [[ "$1" == *linux* ]] && export TARGET_XLIBS="-lm -ldl -lunwind"
  export AR="zig ar" RANLIB="zig ranlib"
  cargo zigbuild --release -q --manifest-path "$root/Cargo.toml" "${packages[@]}" --target "$1"
  # A glibc version suffix (.2.28) is zigbuild's, not part of the target's directory.
  out="$CARGO_TARGET_DIR/${1%.2.*}/release/serpis-node"
else
  cargo build --release -q --manifest-path "$root/Cargo.toml" "${packages[@]}"
  out="$CARGO_TARGET_DIR/release/serpis-node"
fi
if [[ -n "$store" ]]; then
  triple="${1:-$(rustc -vV | sed -n 's/^host: //p')}"
  triple="${triple%.2.*}"
  mkdir -p "$store/$triple"
  # Replaced, not overwritten in place: a node running from the old file keeps its copy.
  cp "$out" "$store/$triple/.serpis-node.new" && mv -f "$store/$triple/.serpis-node.new" "$store/$triple/serpis-node"
  out="$store/$triple/serpis-node"
fi
echo "$out"
