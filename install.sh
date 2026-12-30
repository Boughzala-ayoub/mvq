#!/bin/sh
# Installs mvq for this user, in ~/.local/bin.
set -eu
none() { echo "Found no ready program for $(uname -s) $(uname -m) to download. Build it: cargo install --git https://github.com/Boughzala-ayoub/mvq mvq"; exit 1; }
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) name=mvq-linux-x64 ;;
  Darwin-arm64) name=mvq-macos-arm64 ;;
  Darwin-x86_64) name=mvq-macos-x64 ;;
  *) none ;;
esac
dir="$HOME/.local/bin"
base="https://github.com/Boughzala-ayoub/mvq/releases/latest/download/$name"
mkdir -p "$dir"
want=$(curl -fsSL "$base.sha256" | cut -d' ' -f1)
[ "$want" ] || none
curl -fsSL "$base" -o "$dir/mvq.new"
have=$( (sha256sum "$dir/mvq.new" 2>/dev/null || shasum -a 256 "$dir/mvq.new") | cut -d' ' -f1)
[ "$want" = "$have" ] || { rm -f "$dir/mvq.new"; echo "The download is damaged. Please run the command again."; exit 1; }
chmod +x "$dir/mvq.new"
mv "$dir/mvq.new" "$dir/mvq"
"$dir/mvq" :help
echo
echo "Installed. In a Maven project, run mvq where you would run mvn."
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "Your shell does not look in $dir yet. Add this line to your shell profile: export PATH=\"\$HOME/.local/bin:\$PATH\"" ;;
esac
