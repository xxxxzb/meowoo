#!/usr/bin/env bash
# Instrument workspace crates only so external code does not affect coverage.
exec "$@" -C instrument-coverage
