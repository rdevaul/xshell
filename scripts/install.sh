#!/usr/bin/env bash
# Build xshell from this checkout and install it into ~/.cargo/bin.
#
#   ./scripts/install.sh
#
# It checks for Rust first, says how to get it if it is missing, and ends by
# confirming the install and saying whether ~/.cargo/bin is on your PATH.
set -euo pipefail

cd "$(dirname "$0")/.."

if ! command -v cargo >/dev/null 2>&1; then
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
        export PATH="$HOME/.cargo/bin:$PATH"
    else
        echo "Rust is not installed. Install it first:" >&2
        case "$(uname -s)" in
        Darwin)
            echo "  xcode-select --install   # the compiler and linker, once" >&2
            ;;
        Linux)
            echo "  sudo apt update && sudo apt install -y build-essential curl git" >&2
            ;;
        esac
        echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
        echo "Then open a new terminal and run this script again." >&2
        exit 1
    fi
fi

cargo install --locked --path crates/xshell-cli
# The session service, for sessions that outlive the terminal.
cargo install --locked --path crates/xshell-session
# The audit service and its tools, for //audit on.
cargo install --locked --path crates/xshell-audit

bin="${CARGO_HOME:-$HOME/.cargo}/bin"
for program in xshell xshelld; do
    if [ ! -x "$bin/$program" ]; then
        echo "$program was not installed to $bin/$program" >&2
        exit 1
    fi
done

echo
echo "✓ xshell $("$bin/xshell" --version | awk '{print $2}') installed to $bin/xshell (and xshelld beside it)"

case ":$PATH:" in
*":$bin:"*)
    echo "  Run: xshell"
    ;;
*)
    case "${SHELL##*/}" in
    zsh) rc="$HOME/.zshrc" ;;
    bash) rc="$HOME/.bashrc" ;;
    *) rc="your shell's start-up file" ;;
    esac
    echo
    echo "  $bin is not on your PATH yet. Add it with:"
    echo
    echo "    echo 'export PATH=\"\$HOME/.cargo/bin:\$PATH\"' >> $rc"
    echo
    echo "  then open a new terminal and run: xshell"
    ;;
esac

echo
echo "  If upgrading, run: xshelld service restart"
