defmodule Hello.MixProject do
  use Mix.Project

  # A web application as small as one of Plug: its packages are those of
  # `elixir-packages`. The test writes `mix.lock`.
  def project do
    [app: :hello, version: "0.1.0", elixir: "~> 1.15", deps: deps()]
  end

  def application, do: [mod: {Hello.Application, []}, extra_applications: [:logger]]

  defp deps do
    [
      {:greeting, "~> 1.0"},
      {:tiny_http, "~> 1.0", hex: :tiny_http_ex},
      {:tiny_erl, "~> 1.0"},
      # As Phoenix takes its icons.
      {:icons,
       git: "https://localhost/git/icons.git",
       tag: "v1",
       sparse: "optimized",
       app: false,
       compile: false,
       depth: 1}
    ]
  end
end
