defmodule Web.MixProject do
  use Mix.Project

  def project do
    [
      app: :web,
      version: "0.1.0",
      build_path: "../../_build",
      config_path: "../../config/config.exs",
      deps_path: "../../deps",
      lockfile: "../../mix.lock",
      deps: [{:core, in_umbrella: true}, {:tiny_http, "~> 1.0", hex: :tiny_http_ex}],
      aliases: ["assets.deploy": &assets/1]
    ]
  end

  def application, do: [mod: {Web.Application, []}]

  # The tools are where the packages `esbuild` and `tailwind` look for them.
  defp assets(_arguments) do
    [cpu | _] = String.split(to_string(:erlang.system_info(:system_architecture)), "-")
    cpu = %{"x86_64" => "x64", "aarch64" => "arm64"}[cpu]
    File.mkdir_p!("priv/static")

    for tool <- ["esbuild-linux-#{cpu}", "tailwind-linux-#{cpu}-4.3.3"] do
      program = Path.join(Path.dirname(Mix.Project.build_path()), tool)
      {out, 0} = System.cmd(program, ["assets/app.js"])
      [name | _] = String.split(tool, "-")
      File.write!("priv/static/#{name}.txt", out)
    end
  end
end
