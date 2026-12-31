defmodule Hello do
  @icon File.read!("deps/icons/optimized/a.svg")

  def answer("/"), do: {"200 OK", Greeting.hello()}
  def answer("/icon"), do: {"200 OK", @icon}
  def answer("/otp"), do: {"200 OK", :tiny_erl.otp()}
  def answer("/built-for"), do: {"200 OK", "#{Application.fetch_env!(:hello, :built_for)}"}

  # The names of all variables, and the values of some that are no secrets.
  def answer("/env"), do: {"200 OK", System.get_env() |> Map.keys() |> Enum.join("\n")}

  @shown ~w(ERL_CRASH_DUMP_BYTES LANG OPENSEAT_SOCKET PHX_HOST PHX_SERVER
            RELEASE_DISTRIBUTION RELEASE_TMP)
  def answer("/value/" <> name) when name in @shown do
    {"200 OK", System.get_env(name, "not set")}
  end

  def answer("/env/" <> name) do
    {"200 OK", if(System.get_env(name), do: "set", else: "not set")}
  end

  def answer(_path), do: {"404 Not Found", "nothing here"}
end
