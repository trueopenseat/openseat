defmodule Hello do
  @icon File.read!("deps/icons/optimized/a.svg")

  def answer("/"), do: {"200 OK", Greeting.hello()}
  def answer("/icon"), do: {"200 OK", @icon}
  def answer("/otp"), do: {"200 OK", :tiny_erl.otp()}
  def answer("/built-for"), do: {"200 OK", "#{Application.fetch_env!(:hello, :built_for)}"}

  def answer("/env/" <> name) do
    {"200 OK", if(System.get_env(name), do: "set", else: "not set")}
  end

  def answer(_path), do: {"404 Not Found", "nothing here"}
end
