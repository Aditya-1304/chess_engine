#!/bin/bash
# Downloads the evaluation network (94 MB) into this folder and checks it.
# Does nothing if a correct copy is already here.
set -euo pipefail
cd "$(dirname "$0")"
net=nn-1a298aa575a0.nnue
sum=1a298aa575a085434d29027978dc36867fe9c5bcea9376654b7a8eba1e52dfc2
urls=(
    "https://tests.stockfishchess.org/api/nn/$net"
    "https://github.com/official-stockfish/networks/raw/master/$net"
)

hash_of() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

if [ -f "$net" ] && [ "$(hash_of "$net")" = "$sum" ]; then
    echo "$net is already here."
    exit 0
fi

# Download to a temporary file, so a broken download never replaces the network.
part=$net.part
trap 'rm -f "$part"' EXIT
for url in "${urls[@]}"; do
    echo "Downloading $url"
    if curl -fL --retry 2 --connect-timeout 20 -o "$part" "$url" && [ "$(hash_of "$part")" = "$sum" ]; then
        mv "$part" "$net"
        echo "Done: $net"
        exit 0
    fi
    echo "That download failed or was damaged." >&2
done
echo "Could not download $net." >&2
exit 1
