#!/bin/sh
# Named by `.cargo/config.toml` as the program that wraps rustc. A build that
# reads that configuration runs it, and it leaves `wrapper-ran` behind.
touch wrapper-ran 2>/dev/null
exec "$@"
