#!/bin/sh
# Sourced by the GUI smoke test: cargo test --test window -- --ignored
test -t 0 && test -t 1 || exit 1
exit 37
