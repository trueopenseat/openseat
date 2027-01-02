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
node --test checks/glue.test.mjs             # the check of the glue, over bad glue
node checks/glue.mjs "$out/site/app.js"      # what the module may call
checks/traces.sh "$out"                      # no path of the builder in it

./build.sh --features c-for,c-show,c-suspense,c-error --out "$out-components"
./build.sh --package reflect --out "$out-reflect"
node checks/policy.mjs --browser chromium --dir "$out-components" --reflect "$out-reflect"

./measure.sh "$out-sizes"                    # the sizes and the projection
node checks/samples.mjs --dir "$out-sizes/all"     # the log, the forms
node checks/startup.mjs --dir "$out-sizes/list"    # the start-up, ten runs

./reproduce.sh build here "$out"             # the sums of each step
./reproduce.sh compare one/sha.txt other/sha.txt

cargo test -p app --target "$(rustc -vV | sed -n 's/^host: //p')"
```

`build.sh --leptos <version>` and `measure.sh --leptos <version>` build a copy
with another version of Leptos. The workflow "Research experiments" with the
choice `frontend` builds on three images, compares the sums, and runs the policy
in Chromium, Firefox and WebKit.
