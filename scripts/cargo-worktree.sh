#!/usr/bin/env bash

# Keep build intermediates separate from previously shared target directories.
unset CARGO_BUILD_TARGET_DIR
export CARGO_TARGET_DIR="$ROOT_DIR/target"
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR/worktrees/{workspace-path-hash}"
