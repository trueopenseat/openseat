# The frontend probe (FE-P0)

A small dashboard in Leptos that measures what the design of the new frontend
assumes: sizes, the policy in three engines, the imports of the glue, equal
builds on two machines, start-up. It is research: the Hub neither builds nor
serves it, and FE-P2 removes it when the code moves to `dashboard/`.

It is a Cargo workspace of its own, with its own lock. The versions of the
crates it shares with the Hub are those of the Hub's lock.

| Path | What it is |
| --- | --- |
| `app/` | The page: the shell, the session, the transport, the router and, by feature, the screens that are weighed |
| `reflect/` | A page that sets `innerHTML` through `Reflect` |
| `static/` | The page's HTML and the theme's script (site-theme, commit `5a0b5c1`); the style sheets are those of `dashboard/static/` |
| `tools.toml`, `build.sh` | The pinned tools, and the build |
| `serve.mjs` | The dashboard's origin with the design's policy, and a stub of the Hub |
| `checks/` | The checks in a browser, and the check of the glue |
| `measure.sh` | The sizes and the projection |
| `reproduce.sh` | What one machine adds to the comparison of builds |

## Run it

It needs Rust (the toolchain and the target are in `rust-toolchain.toml`),
`curl`, Node 22 and Playwright 1.63 on `NODE_PATH`. The target directory needs
about 3 GB: choose it with `CARGO_TARGET_DIR`. Downloaded tools are kept there
and are checked against `tools.toml` before they run.

```sh
export CARGO_TARGET_DIR=/a/directory/with/space
out=$CARGO_TARGET_DIR/out

./build.sh --out "$out"                      # the shell and the list of spaces
node checks/first.mjs --dir "$out"           # the page under the whole policy
node checks/journey.mjs --dir "$out"         # the exchange, the list, `fetch`
cargo test -p app --target "$(rustc -vV | sed -n 's/^host: //p')"
```
