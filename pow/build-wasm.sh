#!/bin/sh
# Builds the puzzle for browsers into static/pow.wasm. Run after changing
# pow/src. Needs: rustup target add wasm32-unknown-unknown
set -e
cd "$(dirname "$0")"
cargo build --release --target wasm32-unknown-unknown \
    --config profile.release.lto=true \
    --config profile.release.codegen-units=1 \
    --config 'profile.release.panic="abort"'
cp target/wasm32-unknown-unknown/release/pow.wasm ../static/pow.wasm
ls -l ../static/pow.wasm
