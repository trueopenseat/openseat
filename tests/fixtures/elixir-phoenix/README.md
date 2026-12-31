# A Phoenix project, as its generator writes it

The fixture of `crates/openseat-hub/tests/e2e_browser_elixir.rs` and
`e2e_systemd_elixir.rs`: what a publisher has after `mix phx.new`, with real
packages from hex.pm and GitHub.

It was made with Elixir 1.18.4, Erlang/OTP 27 and `phx_new` 1.8.19:

```bash
mix phx.new hello --database sqlite3
cd hello
mix deps.get
mix phx.gen.release
mix ecto.gen.migration create_visits
```

Left out, because no build reads it: `AGENTS.md`, the generated `README.md`,
`test/`, `config/test.exs` and the scripts for Windows.

What was changed or added:

| File | What |
| --- | --- |
| `config/runtime.exs` | The lines at its end, which every project needs on the Hub. The database is in `OPENSEAT_DATA_DIR` when `DATABASE_PATH` is not set. |
| `config/dev.exs` | The generated `secret_key_base` is replaced by a readable test value. |
| `lib/hello_web/live/counter_live.ex` | A LiveView with a counter |
| `lib/hello_web/router.ex` | Its address, and a name for each visitor in the signed session |
| `lib/hello/visit.ex`, `priv/repo/migrations/` | One table |

`assets/vendor/topbar.js` is topbar 3.0.0, copyright (c) 2024 Buu Nguyen, under
the MIT licence. The other generated files come from Phoenix, copyright (c) 2014
Chris McCord, under the MIT licence. daisyUI and heroicons are not here: they are
Git dependencies, which a build fetches. The text of the licence is in
`LICENSE-MIT`.

The two `signing_salt` values and the `secret_key_base` of `config/dev.exs`
protect nothing: they are in public, for this fixture alone. On the Hub a
space gets a `SECRET_KEY_BASE` of its own.
