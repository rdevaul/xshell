#!/usr/bin/env bash
# Build xshell from this checkout and install it into ~/.cargo/bin.
#
#   ./scripts/install.sh
#
# It checks for Rust first, says how to get it if it is missing, and ends by
# confirming the install and saying whether ~/.cargo/bin is on your PATH.
#
# Over SSH a terminal's 24-bit colour is not announced (SSH does not pass
# COLORTERM on), so xshell falls back to 256 colours. When COLORTERM is not
# set, the script offers to add `export COLORTERM=truecolor` to the shell's
# start-up file; --truecolor adds it without asking.
#
#   ./scripts/install.sh --truecolor
set -euo pipefail

truecolor=ask
for argument in "$@"; do
    case "$argument" in
    --truecolor) truecolor=yes ;;
    --no-truecolor) truecolor=no ;;
    *)
        echo "unknown option: $argument (expected --truecolor or --no-truecolor)" >&2
        exit 2
        ;;
    esac
done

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

bin="${CARGO_HOME:-$HOME/.cargo}/bin"
if [ ! -x "$bin/xshell" ]; then
    echo "xshell was not installed to $bin/xshell" >&2
    exit 1
fi

echo
echo "✓ xshell $("$bin/xshell" --version | awk '{print $2}') installed to $bin/xshell"

case "${SHELL##*/}" in
zsh) rc="$HOME/.zshrc" ;;
bash) rc="$HOME/.bashrc" ;;
*) rc="" ;;
esac

# 24-bit colour for terminals that do not announce it over SSH.
colour_line='export COLORTERM=truecolor'
if [ -z "${COLORTERM:-}" ] && [ -n "$rc" ] && ! grep -qsF "$colour_line" "$rc"; then
    if [ "$truecolor" = ask ] && [ -r /dev/tty ]; then
        echo
        echo "  This terminal does not say it shows 24-bit colour (common over SSH)."
        printf "  Add '%s' to %s so xshell uses full colour? [y/N] " "$colour_line" "$rc"
        read -r answer </dev/tty || answer=""
        case "$answer" in y | Y | yes) truecolor=yes ;; *) truecolor=no ;; esac
    fi
    if [ "$truecolor" = yes ]; then
        printf '\n# 24-bit colour (added by the xshell installer)\n%s\n' "$colour_line" >>"$rc"
        echo "  ✓ Added to $rc (open a new terminal for it to apply)"
    fi
fi

case ":$PATH:" in
*":$bin:"*)
    echo "  Run: xshell"
    ;;
*)
    [ -n "$rc" ] || rc="your shell's start-up file"
    echo
    echo "  $bin is not on your PATH yet. Add it with:"
    echo
    echo "    echo 'export PATH=\"\$HOME/.cargo/bin:\$PATH\"' >> $rc"
    echo
    echo "  then open a new terminal and run: xshell"
    ;;
esac
