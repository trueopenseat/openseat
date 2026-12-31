defmodule House.MixProject do
  use Mix.Project

  # An umbrella: `mix.lock` and the release are here, the assets and the
  # server are in `apps/web`. Mix wants its release named.
  def project do
    [
      apps_path: "apps",
      version: "0.1.0",
      deps: [],
      releases: [house: [applications: [core: :permanent, web: :permanent]]]
    ]
  end
end
